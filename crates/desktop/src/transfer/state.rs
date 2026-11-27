use crate::models::file_info::FileInfo;
use crate::models::transfer::{ConnectionType, TransferStatus, TransferStatusResponse};
use crate::transfer::integrity::ExpectedTransfer;
use crate::transfer::persist::{PersistedChunk, PersistedFile, PersistedTransfer, STATE_VERSION};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Mutex, MutexGuard,
    },
    time::Instant,
};

/// Identifies one chunk of one file. The unit the completed set is kept in.
pub type ChunkKey = (String, u64);

/// Takes a lock, recovering the value if a previous holder panicked.
///
/// Only for locks whose critical section is a single fully-formed write: a
/// value replaced wholesale (`status`, `credentials`, `expected`) or one
/// collection mutated by one standard-library operation (`completed`,
/// `plan_stamps`, the transfer registry). No user code runs under those
/// guards, so a panic can only have interrupted between operations — the
/// value behind a poisoned lock is structurally sound and safe to keep using.
///
/// The panic that poisoned the lock has already been reported; the first
/// recovery logs once and later ones at debug, so a poisoned hot path cannot
/// flood the log.
pub(crate) fn lock_or_recover<'a, T>(lock: &'a Mutex<T>, name: &'static str) -> MutexGuard<'a, T> {
    match lock.lock() {
        Ok(guard) => guard,

        Err(poisoned) => {
            warn_poison(name);

            poisoned.into_inner()
        }
    }
}

fn warn_poison(name: &'static str) {
    static REPORTED: AtomicBool = AtomicBool::new(false);

    if REPORTED.swap(true, Ordering::Relaxed) {
        tracing::debug!(target: "transfer", mutex = name, "recovered a poisoned lock");
    } else {
        tracing::warn!(
            target: "transfer",
            mutex = name,
            "recovered a poisoned lock; the protected value was last written by a panicking thread"
        );
    }
}

/// The two secrets a live transfer needs.
///
/// Behind a lock rather than held as plain fields because a resume can replace
/// both: the receiver derives a fresh chunk key when it re-establishes a
/// session after its own restart, and a transfer restored from disk has neither
/// until they are read back out of the keychain.
#[derive(Clone, Default)]
pub struct TransferCredentials {
    /// The AES-256 key every chunk is encrypted with.
    pub transfer_key: [u8; 32],
    /// The bearer token the receiver authenticates this transfer with.
    pub auth_token: String,
}

pub struct UploadState {
    pub transfer_id: String,
    /// The key this transfer currently encrypts with, and the token it
    /// authenticates with.
    pub credentials: std::sync::Mutex<TransferCredentials>,
    pub endpoint: String,
    pub network_type: ConnectionType,
    /// The files this transfer was planned from, so its jobs can be rebuilt
    /// after a restart rather than re-scanned from paths that may have moved.
    pub files: Vec<FileInfo>,
    /// How those files were split.
    pub chunk_size: usize,
    pub concurrency: usize,
    pub total_bytes: u64,
    pub uploaded_bytes: AtomicU64,
    pub total_chunks: u64,
    pub uploaded_chunks: AtomicU64,
    pub paused: AtomicBool,
    pub cancelled: AtomicBool,
    pub retry_count: AtomicU32,
    pub max_retries: u32,
    pub status: std::sync::Mutex<TransferStatus>,
    pub started_at: Instant,
    /// When the request that started this transfer arrived.
    ///
    /// The origin every startup timing log is measured from, so the sender's
    /// scan, handshake, scheduling and first chunk can be put on one timeline
    /// instead of four.
    pub startup_started: Instant,
    /// Which chunks the receiver has acknowledged.
    ///
    /// The counters above say how much has gone; this says *which*, which is
    /// what a resume needs — a count cannot tell you what is still missing.
    pub completed: std::sync::Mutex<HashSet<ChunkKey>>,
    /// Whether scheduler workers are alive for this transfer.
    ///
    /// Distinguishes a transfer that is merely paused — whose workers are parked
    /// and will pick the queue back up when the flag clears — from one that has
    /// no workers at all, which is what a restart leaves behind and what a
    /// resume has to start.
    pub running: AtomicBool,
    /// Serialises what a resume decides to do.
    ///
    /// Two resumes arriving together — a double-click, or a retry racing the
    /// user's own — must not both find that nothing is running and each start a
    /// scheduler: two worker sets on one queue would send every missing chunk
    /// twice. Whoever holds this gate decides; the other waits, and then finds
    /// the workers already running, or the transfer already finished.
    pub resume_lock: tokio::sync::Mutex<()>,
    /// What this transfer's files are supposed to hash to.
    ///
    /// Worked out from the source files, and handed to the receiver with the
    /// session so that it can check the file it assembles against something it
    /// did not write itself. Absent until it is needed, and absent for good on a
    /// transfer nobody has asked to describe — a receiver that is told nothing
    /// checks nothing, which is what an old one expects.
    pub expected: std::sync::Mutex<Option<ExpectedTransfer>>,
    /// The device-auth JWT the backend minted for this transfer.
    ///
    /// Presented on the direct handshake and overwritten, never appended, when a
    /// resume arrives with a fresh one. Kept out of the state file: it is a
    /// short-lived credential, like [`TransferCredentials::auth_token`].
    pub sender_auth_token: std::sync::Mutex<Option<String>>,
    /// The modification stamps a freshly computed digest plan was made against.
    ///
    /// [`Self::files`] carries the stamps the initial scan recorded. When a
    /// resume finds a file changed and re-plans it, those stamps no longer
    /// describe the plan, so the refreshed ones are kept here and override the
    /// scan's when the state is next written or validated. Empty until a
    /// re-plan happens.
    pub plan_stamps: std::sync::Mutex<std::collections::HashMap<String, Option<u64>>>,
    /// The performance report this transfer accumulates, written when it ends.
    pub report: std::sync::Arc<crate::transfer::report::Telemetry>,
    /// Phase timings the manager measured for the report.
    pub phases: std::sync::Mutex<crate::transfer::report::PhaseTimings>,
    /// The paths `START_TRANSFER` advertised, kept current while the transfer
    /// runs and written to `<id>.network.json`.
    pub network_report: std::sync::Mutex<crate::transfer::network_report::NetworkReport>,
}
impl UploadState {
    /// How many bytes one chunk of this transfer holds, or `None` when the plan
    /// has no such chunk.
    ///
    /// This is the arithmetic [`crate::transfer::chunker::jobs`] uses, applied to
    /// the file the chunk belongs to, and it is what makes a chunk *valid*: an
    /// entry naming a file that is not in the transfer, or an index past the end
    /// of its file, has no length — so it can never be counted as progress,
    /// whatever recorded it.
    pub fn chunk_length(&self, file_id: &str, chunk_index: u64) -> Option<u64> {
        let file = self.files.iter().find(|file| file.id == file_id)?;
        let chunk_size = self.chunk_size as u64;

        if chunk_size == 0 {
            return None;
        }

        // `chunker::jobs` gives even an empty file one chunk, so a file has at
        // least one chunk however small it is.
        if chunk_index >= file.size.div_ceil(chunk_size).max(1) {
            return None;
        }

        Some((file.size - chunk_index * chunk_size).min(chunk_size))
    }

    /// The transfer's size, as the files it was planned from add up to.
    ///
    /// Derived rather than stored so that the total progress is measured against
    /// cannot disagree with the file list it is measured over.
    pub fn planned_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }

    /// How many chunks the plan has.
    pub fn planned_chunks(&self) -> u64 {
        let chunk_size = self.chunk_size as u64;

        if chunk_size == 0 {
            return 0;
        }

        self.files
            .iter()
            .map(|file| file.size.div_ceil(chunk_size).max(1))
            .sum()
    }

    /// Record a chunk as acknowledged by the receiver.
    ///
    /// Returns whether this chunk was newly recorded. A chunk the plan does not
    /// have is refused rather than recorded — nothing could have been sent for
    /// it, so counting it would inflate progress — and one already recorded is
    /// not counted twice. The byte and chunk counters are maintained here, each
    /// at the plan's own length for its chunk, so they cannot drift from the set
    /// they describe.
    pub fn mark_completed(&self, file_id: &str, chunk_index: u64) -> bool {
        let Some(length) = self.chunk_length(file_id, chunk_index) else {
            tracing::warn!(
                file_id,
                chunk_index,
                "ignoring an acknowledged chunk that is not part of the transfer"
            );

            return false;
        };

        let inserted = lock_or_recover(&self.completed, "completed").insert((
            file_id.to_string(),
            chunk_index,
        ));

        if inserted {
            self.uploaded_bytes.fetch_add(length, Ordering::Relaxed);
            self.uploaded_chunks.fetch_add(1, Ordering::Relaxed);
        }

        inserted
    }

    /// Replace the acknowledged set wholesale, and recompute progress from it.
    ///
    /// Used by a resume: the receiver is the authority on what it holds, so its
    /// report replaces what the sender believed rather than adding to it. Only
    /// the chunks the plan can account for are kept, so a resumed transfer
    /// starts from validated bytes — the ones it is about to skip — and never
    /// from a claim it cannot match to a real chunk.
    ///
    /// Returns how many bytes and how many chunks were kept.
    pub fn set_completed(&self, chunks: HashSet<ChunkKey>) -> (u64, u64) {
        let mut validated = HashSet::with_capacity(chunks.len());
        let mut bytes = 0u64;
        let mut count = 0u64;

        for (file_id, chunk_index) in chunks {
            let Some(length) = self.chunk_length(&file_id, chunk_index) else {
                tracing::warn!(
                    file_id,
                    chunk_index,
                    "discarding a completed chunk that is not part of the transfer"
                );

                continue;
            };

            if validated.insert((file_id, chunk_index)) {
                bytes += length;
                count += 1;
            }
        }

        *lock_or_recover(&self.completed, "completed") = validated;

        self.uploaded_bytes.store(bytes, Ordering::Relaxed);
        self.uploaded_chunks.store(count, Ordering::Relaxed);

        (bytes, count)
    }

    /// Whether every chunk the plan expects has been acknowledged.
    ///
    /// A drained queue is not completion by itself: the queue is built from the
    /// chunks that were still missing, so a plan the files disagree with would
    /// otherwise let a transfer call itself finished with chunks never sent.
    pub fn is_complete(&self) -> bool {
        self.uploaded_chunks.load(Ordering::Relaxed) == self.planned_chunks()
            && self.uploaded_bytes.load(Ordering::Relaxed) == self.planned_bytes()
    }

    /// The key this transfer is currently encrypting with.
    pub fn transfer_key(&self) -> [u8; 32] {
        self.credentials
            .lock()
            .expect("credentials lock poisoned")
            .transfer_key
    }

    /// The token this transfer is currently authenticating with.
    pub fn auth_token(&self) -> String {
        self.credentials
            .lock()
            .expect("credentials lock poisoned")
            .auth_token
            .clone()
    }

    /// Replace both secrets, as a re-established session does.
    pub fn set_credentials(&self, credentials: TransferCredentials) {
        *self.credentials.lock().expect("credentials lock poisoned") = credentials;
    }

    /// The device-auth token presented on the direct handshake, if one was
    /// issued for this transfer.
    pub fn sender_auth_token(&self) -> Option<String> {
        self.sender_auth_token
            .lock()
            .expect("sender auth token lock poisoned")
            .clone()
    }

    /// Replace the device-auth token, as a resume with a fresh one does.
    ///
    /// Returns whether a token was already present, so the caller can log the
    /// replacement. Never appends: a transfer presents exactly one token.
    pub fn set_sender_auth_token(&self, token: Option<String>) -> bool {
        let mut held = self
            .sender_auth_token
            .lock()
            .expect("sender auth token lock poisoned");

        let had = held.is_some();
        *held = token;

        had
    }

    /// What this transfer's files are supposed to hash to, if it has been worked
    /// out yet.
    pub fn expected(&self) -> Option<ExpectedTransfer> {
        self.expected
            .lock()
            .expect("expected lock poisoned")
            .clone()
    }

    /// Record what this transfer's files are supposed to hash to.
    pub fn set_expected(&self, expected: ExpectedTransfer) {
        *self.expected.lock().expect("expected lock poisoned") = Some(expected);
    }

    /// The stamp the current digest plan was made against for `file`.
    ///
    /// The refreshed stamp wins over the one the original scan recorded, so a
    /// plan recomputed after an edit is valid on the *next* resume too instead
    /// of being re-hashed on every attempt.
    pub fn planned_stamp(&self, file: &FileInfo) -> Option<u64> {
        self.plan_stamps
            .lock()
            .expect("plan stamps lock poisoned")
            .get(&file.id)
            .copied()
            .unwrap_or(file.modified_nanos)
    }

    /// Record the stamps a freshly computed digest plan was made against.
    pub fn set_plan_stamps(&self, stamps: Vec<(String, Option<u64>)>) {
        *self.plan_stamps.lock().expect("plan stamps lock poisoned") = stamps.into_iter().collect();
    }

    /// The planned files with the stamps the current plan was made against.
    ///
    /// A copy rather than a guard so callers can hold it across the awaits of
    /// plan validation without holding a `std::sync::Mutex` across an await.
    pub fn files_with_stamps(&self) -> Vec<FileInfo> {
        self.files
            .iter()
            .map(|file| FileInfo {
                id: file.id.clone(),
                path: file.path.clone(),
                relative_path: file.relative_path.clone(),
                size: file.size,
                modified_nanos: self.planned_stamp(file),
            })
            .collect()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::Relaxed);
    }

    /// The acknowledged chunks, as the state file keeps them.
    ///
    /// Every entry is checked against the plan here as well as on the way in:
    /// if a panic interrupted a write to the set, the record that reaches disk
    /// must still describe only chunks the transfer can actually send, or a
    /// resume would report bytes it could never produce.
    pub fn completed_chunks(&self) -> Vec<PersistedChunk> {
        let mut chunks: Vec<PersistedChunk> = lock_or_recover(&self.completed, "completed")
            .iter()
            .filter(|(file_id, chunk_index)| {
                let known = self.chunk_length(file_id, *chunk_index).is_some();

                if !known {
                    tracing::warn!(
                        file_id,
                        chunk_index,
                        "dropping an acknowledged chunk that is not part of the transfer"
                    );
                }

                known
            })
            .map(|(file_id, chunk_index)| PersistedChunk {
                file_id: file_id.clone(),
                chunk_index: *chunk_index,
            })
            .collect();

        // Sorted so that two snapshots of the same state are byte-identical,
        // which makes a state file diffable and a test assertion stable.
        chunks.sort_by(|left, right| {
            left.file_id
                .cmp(&right.file_id)
                .then(left.chunk_index.cmp(&right.chunk_index))
        });

        chunks
    }

    /// The durable record of this transfer, without its secrets.
    ///
    /// The transfer key and auth token are deliberately absent — they belong in
    /// the keychain, not in a state file. See `transfer::persist`.
    pub fn to_persisted(&self) -> PersistedTransfer {
        PersistedTransfer {
            version: STATE_VERSION,
            transfer_id: self.transfer_id.clone(),
            endpoint: self.endpoint.clone(),
            network_type: self.network_type.clone(),
            chunk_size: self.chunk_size,
            concurrency: self.concurrency,
            max_retries: self.max_retries,
            files: self
                .files
                .iter()
                .map(|file| PersistedFile {
                    id: file.id.clone(),
                    path: file.path.to_string_lossy().into_owned(),
                    relative_path: file.relative_path.clone(),
                    size: file.size,
                    modified_nanos: self.planned_stamp(file),
                })
                .collect(),
            total_bytes: self.total_bytes,
            total_chunks: self.total_chunks,
            completed_chunks: self.completed_chunks(),
            status: lock_or_recover(&self.status, "status").clone(),
            /*
             * The live telemetry, so a report written after a restart carries
             * the measurements of the run rather than starting from zero. It is
             * a snapshot, not the source of truth: only the report reads it.
             */
            report: Some(
                self.report
                    .snapshot(&self.phases.lock().expect("phases lock poisoned")),
            ),
        }
    }

    pub fn snapshot(&self) -> TransferStatusResponse {
        TransferStatusResponse {
            transfer_id: self.transfer_id.clone(),
            receiver_endpoint: self.endpoint.clone(),
            network_type: self.network_type.clone(),
            total_bytes: self.total_bytes,
            uploaded_bytes: self.uploaded_bytes.load(Ordering::Relaxed),
            total_chunks: self.total_chunks,
            uploaded_chunks: self.uploaded_chunks.load(Ordering::Relaxed),
            retry_count: self.retry_count.load(Ordering::Relaxed),
            status: lock_or_recover(&self.status, "status").clone(),
        }
    }
}

pub struct DownloadState {
    pub transfer_id: String,

    pub total_bytes: u64,
    pub received_bytes: AtomicU64,

    pub received_chunks: AtomicU64,

    pub paused: AtomicBool,
    pub cancelled: AtomicBool,

    /// Set when an assembly of this transfer was refused and no session has
    /// been opened since. Chunk requests are answered `409` while it is set.
    ///
    /// Per transfer, so the chunk path reads an atomic instead of locking the
    /// process-wide refused set on every chunk.
    pub refused: AtomicBool,

    /// Files of this transfer whose parts directory has already been created.
    ///
    /// `create_dir_all` is idempotent, so a racing first chunk creating it twice
    /// is harmless; this only spares the syscall on every later chunk.
    pub dirs_created: Mutex<HashSet<String>>,

    pub started_at: Instant,

    /// When a chunk last arrived. Silence longer than the stall timeout is how
    /// the receiver tells a slow transfer from a sender that went away.
    pub last_activity: Mutex<Instant>,

    pub status: Mutex<TransferStatus>,

    /// The performance report this transfer accumulates, written when it ends.
    pub report: std::sync::Arc<crate::transfer::report::Telemetry>,

    /// Phase timings the receiver measured for the report.
    pub phases: Mutex<crate::transfer::report::PhaseTimings>,

    /// The paths this receiver advertised, kept current while it receives.
    pub network_report: Mutex<crate::transfer::network_report::NetworkReport>,
    /// When the network report was last written, so chunk traffic does not
    /// rewrite it for every chunk.
    pub network_written: Mutex<std::time::Instant>,
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::models::file_info::FileInfo;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// A one-file, four-chunk upload with nothing acknowledged.
    fn uploading() -> Arc<UploadState> {
        Arc::new(UploadState {
            transfer_id: "t-1".into(),
            credentials: Mutex::new(TransferCredentials::default()),
            sender_auth_token: Mutex::new(None),
            endpoint: "https://receiver.example".into(),
            network_type: ConnectionType::Lan,
            files: vec![FileInfo {
                id: "f-1".into(),
                path: PathBuf::from("a.bin"),
                relative_path: "a.bin".into(),
                size: 4096,
                modified_nanos: None,
            }],
            chunk_size: 1024,
            concurrency: 2,
            total_bytes: 0,
            uploaded_bytes: AtomicU64::new(0),
            total_chunks: 0,
            uploaded_chunks: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            retry_count: AtomicU32::new(0),
            max_retries: 3,
            status: Mutex::new(TransferStatus::Uploading),
            started_at: Instant::now(),
            startup_started: Instant::now(),
            completed: Mutex::new(HashSet::new()),
            running: AtomicBool::new(false),
            resume_lock: tokio::sync::Mutex::new(()),
            expected: Mutex::new(None),
            plan_stamps: Mutex::new(std::collections::HashMap::new()),
            report: crate::transfer::report::Telemetry::new(crate::transfer::report::Role::Sender),
            phases: Mutex::new(crate::transfer::report::PhaseTimings::default()),
            network_report: Mutex::new(crate::transfer::network_report::NetworkReport::new(
                crate::transfer::report::Role::Sender,
                "t-1",
                Vec::new(),
                None,
            )),
        })
    }

    /// Panics while holding `lock`, leaving it poisoned.
    fn poison<T>(lock: &Mutex<T>) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.lock().expect("a fresh lock");

            panic!("poisoning on purpose");
        }));

        assert!(result.is_err(), "the poisoning thread must have panicked");
    }

    #[test]
    fn a_poisoned_status_lock_is_recovered_with_the_last_status() {
        let state = uploading();

        *state.status.lock().expect("a fresh lock") = TransferStatus::Paused;

        poison(&state.status);

        assert_eq!(state.snapshot().status, TransferStatus::Paused);
        assert_eq!(state.to_persisted().status, TransferStatus::Paused);
    }

    #[test]
    fn a_poisoned_completed_lock_keeps_the_counters_accurate() {
        let state = uploading();

        poison(&state.completed);

        assert!(state.mark_completed("f-1", 0));
        assert!(state.mark_completed("f-1", 1));
        assert!(
            !state.mark_completed("f-1", 1),
            "a chunk acknowledged twice is still counted once"
        );

        assert_eq!(state.uploaded_chunks.load(Ordering::Relaxed), 2);
        assert_eq!(state.uploaded_bytes.load(Ordering::Relaxed), 2048);
        assert!(!state.is_complete());
    }

    #[test]
    fn a_poisoned_completed_set_cannot_persist_a_chunk_outside_the_plan() {
        let state = uploading();

        // What an interrupted insert could leave behind: an entry the plan
        // cannot account for, so no chunk could ever have produced those bytes.
        lock_or_recover(&state.completed, "completed").insert(("f-1".into(), 99));

        poison(&state.completed);

        assert!(state.mark_completed("f-1", 0));

        let persisted = state.to_persisted();

        assert_eq!(persisted.completed_chunks.len(), 1);
        assert_eq!(persisted.completed_chunks[0].chunk_index, 0);
    }
}
