use crate::transfer::integrity::ExpectedTransfer;
use crate::transfer::persist::{PersistedChunk, TransferSecrets, TransferStore};
use crate::transfer::report_store::ReportStore;
use crate::transfer::state::{lock_or_recover, UploadState};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long the manager waits between checkpoints while a transfer runs.
///
/// A checkpoint writes the whole state file, so one per acknowledged chunk would
/// make a transfer's persistence cost grow with the square of its size. Nothing
/// is lost between checkpoints: the in-memory set is authoritative while the
/// process lives, and only a crash can shorten the record — by at most this
/// much, and the chunks it misses are simply sent again.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);

/// Every write of a transfer's durable state goes through here.
///
/// [`save`](Self::save), [`save_plan`](Self::save_plan) and
/// [`erase`](Self::erase) are the only paths to disk, so the rules that keep
/// them ordered — the write lock and the tombstone that stops a late checkpoint
/// from recreating a forgotten transfer — live in one place.
#[derive(Clone)]
pub(crate) struct StatePersister {
    store: Arc<TransferStore>,
    /// Serialises state-file writes, so that two checkpoints racing cannot land
    /// out of order and leave an older snapshot on disk.
    persist_lock: Arc<tokio::sync::Mutex<()>>,
    /// When the last checkpoint was taken, for [`CHECKPOINT_INTERVAL`].
    last_checkpoint: Arc<Mutex<Instant>>,
    /// Transfers whose on-disk state was removed because they finished.
    ///
    /// A checkpoint spawned by the last chunk can still be waiting for
    /// [`Self::persist_lock`] when the transfer ends. Without this, it writes
    /// the record back after [`Self::erase`] removed it — a restored
    /// transfer whose keychain secret is gone, which no resume can use. A
    /// reused transfer id is cleared when it next starts.
    finished: Arc<Mutex<HashSet<String>>>,
    /// Serialises appends to the sent-chunk journal, one writer per line.
    sent_lock: Arc<tokio::sync::Mutex<()>>,
}

impl StatePersister {
    pub(crate) fn new(store: Arc<TransferStore>) -> Self {
        Self {
            store,
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            // Far enough in the past that the first chunk checkpoints at once.
            last_checkpoint: Arc::new(Mutex::new(
                Instant::now()
                    .checked_sub(CHECKPOINT_INTERVAL)
                    .unwrap_or_else(Instant::now),
            )),
            finished: Arc::new(Mutex::new(HashSet::new())),
            sent_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Whether a transfer has finished and had its state removed.
    fn is_finished(&self, transfer_id: &str) -> bool {
        lock_or_recover(&self.finished, "finished").contains(transfer_id)
    }

    /// Allow checkpoints for a transfer id that is being started again.
    pub(crate) fn clear_finished(&self, transfer_id: &str) {
        lock_or_recover(&self.finished, "finished").remove(transfer_id);
    }

    /// Record an acknowledged chunk in the transfer's sent journal.
    ///
    /// Called from the scheduler's success callback, which is synchronous, so
    /// the append is spawned. It is one line per chunk and serialised, which is
    /// what lets a restore know the exact progress even when the last checkpoint
    /// predates the crash.
    pub(crate) fn journal(&self, transfer_id: &str, file_id: &str, chunk_index: u64) {
        let persister = self.clone();
        let transfer_id = transfer_id.to_string();

        let chunk = PersistedChunk {
            file_id: file_id.to_string(),
            chunk_index,
        };

        tokio::spawn(async move {
            let _guard = persister.sent_lock.lock().await;

            if let Err(error) = persister.store.append_sent(&transfer_id, &chunk).await {
                tracing::warn!(transfer_id = %transfer_id, %error, "could not record a sent chunk");
            }
        });
    }

    /// Record a chunk as acknowledged and checkpoint, at most every
    /// [`CHECKPOINT_INTERVAL`].
    ///
    /// Called from the scheduler's success callback, which is synchronous and
    /// runs on a runtime thread, so the write is spawned rather than awaited.
    /// The snapshot is taken inside [`Self::save`]'s lock, not here, which is
    /// what keeps a slow write from landing after a newer one and rolling the
    /// record backwards.
    pub(crate) fn checkpoint(&self, state: &Arc<UploadState>, reports: &ReportStore) {
        let due = {
            let mut last = self
                .last_checkpoint
                .lock()
                .expect("checkpoint lock poisoned");

            if last.elapsed() < CHECKPOINT_INTERVAL {
                false
            } else {
                *last = Instant::now();
                true
            }
        };

        if !due {
            return;
        }

        let persister = self.clone();
        let reports = reports.clone();
        let state = Arc::clone(state);

        tokio::spawn(async move {
            persister.save(&state).await;
            reports.write_network_report(&state).await;
        });
    }

    /// Write a transfer's clear record.
    pub(crate) async fn save(&self, state: &Arc<UploadState>) {
        let _guard = self.persist_lock.lock().await;

        // A checkpoint that lost the race with the transfer's end must not
        // recreate the record the cleanup just removed.
        if self.is_finished(&state.transfer_id) {
            return;
        }

        let record = state.to_persisted();

        let started = Instant::now();

        let saved = self.store.save(&record).await;

        state.report.add_persistence(started.elapsed());

        if let Err(error) = saved {
            tracing::warn!(
                transfer_id = %state.transfer_id,
                %error,
                "could not persist transfer state"
            );
        }
    }

    /// Write the digest plan beside the transfer's state.
    ///
    /// Best-effort, like every other persistence step: a plan that cannot be
    /// written costs a resume the work of hashing the files again, and nothing
    /// else.
    pub(crate) async fn save_plan(&self, transfer_id: &str, expected: &ExpectedTransfer) {
        // The background digest pass can outlive the transfer; see `save`.
        if self.is_finished(transfer_id) {
            return;
        }

        if let Err(error) = self.store.save_plan(transfer_id, expected).await {
            tracing::warn!(
                transfer_id,
                %error,
                "could not persist the digest plan; a resume will work it out again"
            );
        }
    }

    /// Forget everything a finished transfer left on disk.
    ///
    /// The record of acknowledged chunks, the digest plan and the keychain
    /// secrets go together — a completed or failed transfer will never be
    /// resumed. Best-effort: a leftover file costs disk, not correctness.
    ///
    /// The transfer is tombstoned before the removal and the persist lock is
    /// taken first, so a checkpoint already spawned by the last chunk either
    /// lands before the removal or skips itself after it.
    pub(crate) async fn erase(&self, transfer_id: &str) {
        lock_or_recover(&self.finished, "finished").insert(transfer_id.to_string());

        let _guard = self.persist_lock.lock().await;

        if let Err(error) = self.store.remove(transfer_id).await {
            tracing::warn!(transfer_id, %error, "could not remove a finished transfer's state");
        }
    }

    /// Store a transfer's key and token in the keychain.
    ///
    /// A failure is logged, not fatal: the transfer can still run, it just
    /// cannot be continued after a restart.
    pub(crate) fn save_secrets(&self, state: &Arc<UploadState>) {
        let secrets = TransferSecrets {
            transfer_key: state.transfer_key(),
            auth_token: state.auth_token(),
        };

        if let Err(error) = self.store.save_secrets(&state.transfer_id, &secrets) {
            tracing::warn!(
                transfer_id = %state.transfer_id,
                %error,
                "could not store transfer secrets; this transfer will not survive a restart"
            );
        }
    }
}
