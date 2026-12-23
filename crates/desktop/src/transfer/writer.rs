use crate::{
    models::{progress, transfer::TransferStatus},
    transfer::{
        auth, chunk_sink, cleanup,
        compression::{self, ChunkEncoding},
        constants::{MAX_CHUNK_BYTES_HEADER, MAX_CHUNK_SIZE},
        crypto,
        errors::{Result as TransferResult, TransferError},
        http_client::StartTransferRequest,
        integrity::ExpectedTransfer,
        manifest, merger, network_report,
        state::DownloadState,
    },
};
use vilsend_core::{DomainEvent, EventSink};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequestParts, State},
    http::{request::Parts, HeaderMap, HeaderName, HeaderValue, StatusCode},
    Json,
};
use tauri::Manager as _;
use tauri_plugin_store::StoreExt;

use crate::transfer::auth::PublicKeyStore as _;

use crate::services::keyring_service::KeyringService;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64},
        Arc, Mutex,
    },
    time::{Duration, SystemTime},
};
use sysinfo::Disks;

use std::sync::atomic::Ordering;
use tokio::fs;

#[derive(Serialize, Deserialize)]
pub struct PublicKeyResponse {
    pub public_key: String,
}

/// What the receiver answers when a sender asks what it already holds.
///
/// Carries no chunk data. It identifies chunks — file, index, length, digest —
/// so the sender can decide which of its own chunks not to send; the ones still
/// missing travel through `/transfer/chunk` exactly as they always have.
#[derive(Debug, Serialize, Deserialize)]
pub struct TransferResumeResponse {
    /// The transfer this report is about.
    pub transfer_id: String,
    /// Completed chunks, grouped by file. A file with nothing completed is
    /// absent rather than present and empty, which reads as "send all of it".
    pub files: Vec<FileResumeState>,
}

/// One file's completed chunks.
#[derive(Debug, Serialize, Deserialize)]
pub struct FileResumeState {
    /// The file these chunks belong to.
    pub file_id: String,
    /// Its completed chunks, in index order.
    pub chunks: Vec<ChunkResumeState>,
}

/// One completed chunk. The same four facts the manifest records, so a sender
/// can match a chunk it holds against the one the receiver has.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChunkResumeState {
    /// The chunk's index within its file.
    pub chunk_index: u64,
    /// How many bytes the receiver holds for it.
    pub chunk_length: u64,
    /// Hex SHA-256 of the plaintext the receiver holds.
    pub chunk_hash: String,
}

/// What the receiver needs from the machine it runs on.
///
/// Three things, and they are the only parts of the receiver that touch the
/// shell: where a finished file goes, how much room is left there, and this
/// device's long-term key. They are a port rather than the `AppHandle` itself so
/// that a receiver can be run — and driven end to end, over a real socket, by
/// the real sender — without a Tauri application behind it. See
/// `transfer::resumability_tests`.
///
/// The production implementation is [`TauriReceiverHost`]: the settings store
/// for the download directory, the disk for the space check, and the keychain
/// for the key.
pub trait ReceiverHost: Send + Sync + 'static {
    /// The directory a completed transfer's files are written into.
    fn downloads_root(&self) -> Result<PathBuf, String>;

    /// How many bytes are free on the filesystem holding `path`.
    ///
    /// Used to refuse a transfer the receiver cannot store before a byte of it
    /// crosses the wire.
    fn available_space(&self, path: &Path) -> Result<u64, String>;

    /// This device's long-term private key, as the keychain holds it.
    fn device_private_key(&self) -> Result<String, String>;

    /// This device's long-term public key, base64, as a sender fetches it.
    fn device_public_key(&self) -> Result<String, String>;
}

/// The receiver's host, backed by the running application.
pub struct TauriReceiverHost {
    app: tauri::AppHandle,
}

impl TauriReceiverHost {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl ReceiverHost for TauriReceiverHost {
    fn downloads_root(&self) -> Result<PathBuf, String> {
        resolve_download_root(&self.app)
    }

    fn available_space(&self, path: &Path) -> Result<u64, String> {
        check_receiver_storage(path)
    }

    fn device_private_key(&self) -> Result<String, String> {
        KeyringService::get_device_private_key(&self.app)
    }

    fn device_public_key(&self) -> Result<String, String> {
        KeyringService::get_device_public_key(&self.app)
    }
}

/// What the receiver must verify about the sender on the next direct handshake.
#[derive(Debug, Clone)]
pub struct AuthExpectations {
    /// The sender's device id, as the backend named it.
    pub expected_sender_device_id: uuid::Uuid,
    /// This receiver's own device id, from the same response.
    pub receiver_device_id: uuid::Uuid,
    /// Which of the backend's signing keys minted the token.
    pub server_key_id: String,
    /// The backend's issuer, read from the app's `server_issuer` config.
    pub expected_issuer: String,
}

#[derive(Clone)]
pub struct ReceiverState {
    /// The machine the receiver is running on: where files go, whether there is
    /// room for them, and the key they are decrypted with.
    pub host: Arc<dyn ReceiverHost>,
    /// The shell's [`EventSink`]. Emitting progress goes here rather than
    /// through the application handle.
    pub events: Arc<dyn EventSink>,
    pub root: PathBuf,
    /// Where partial transfers are staged.
    ///
    /// Inside the download folder, on the same volume as the finished file, so
    /// publishing is a rename rather than a second full copy. Falls back to
    /// `root` when the download location cannot be resolved at startup.
    pub staging_root: PathBuf,
    /// One lock per transfer, for that transfer's own manifest read-modify-write.
    ///
    /// **Replaces a single process-wide guard.** The guard was held across the
    /// whole chunk write — directory creation, the manifest read, the part
    /// write, the merge — so every chunk of every transfer on the device
    /// serialised through it, and a transfer whose socket stalled held it for as
    /// long as it stalled.
    ///
    /// Per *transfer* rather than per file because one `manifest.json` holds
    /// every file's entries, so two files of one transfer genuinely contend on
    /// one document. Finer would mean restructuring the on-disk format, which is
    /// frozen.
    ///
    /// The outer map is held only long enough to clone the inner `Arc`. Nothing
    /// here is ever held across a network await — see
    /// `crate::transfer::chunk_sink`, which is the only thing that takes it.
    pub writers: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub keys: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, [u8; 32]>>>,
    /// What the backend said to hold this transfer's sender to, keyed by
    /// transfer id.
    ///
    /// Written when the webview reports the ACCEPT/RESUME response, read at the
    /// direct handshake. An id with no entry predates device auth (or was
    /// accepted by an old backend), which is why the handshake proceeds without
    /// it rather than refusing an installed peer.
    pub auth_expectations: Arc<std::sync::Mutex<HashMap<String, AuthExpectations>>>,
    /// The backend's signing keys, by `serverKeyId`. Populated alongside the
    /// expectations; a key id that is never registered fails the transfer.
    pub server_keys: Arc<auth::MemoryPublicKeyStore>,

    pub downloads: Arc<tokio::sync::RwLock<HashMap<String, Arc<DownloadState>>>>,
    /// Which chunks each transfer has actually completed, keyed by transfer id.
    ///
    /// Backed by `manifest.json` and `chunks.journal` in the transfer's
    /// directory. The map is a cache in front of those files — they are what
    /// survives a restart, and are loaded the first time a transfer is touched
    /// after one. See [`crate::transfer::manifest`].
    ///
    /// The outer map is held only long enough to clone the inner `Arc`. A
    /// transfer's own record is locked separately, so disk work — fsyncs, the
    /// journal append, the merge — never holds up another transfer. Same shape
    /// as [`ReceiverState::writers`], for the same reason.
    pub manifests:
        Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<manifest::Manifest>>>>>,
    /// One journal batcher per transfer. Created on the first chunk and stopped
    /// when the transfer is forgotten; it batches journal fsyncs across chunks.
    pub journals: Arc<tokio::sync::Mutex<HashMap<String, Arc<manifest::JournalWriter>>>>,
    /// Chunk writes in progress, so a duplicate of the same chunk waits for the
    /// one already writing it instead of writing it twice.
    ///
    /// Keyed by (transfer, file, index); the value is the waiters a completed
    /// attempt resolves, `Ok` for durable and `Err` for "you may try again".
    pub in_flight: Arc<tokio::sync::Mutex<InFlightMap>>,
    /// Requests currently inside `receive`, and manifest compactions done, per
    /// transfer. Reported on the chunk `200` for the sender's timeseries.
    recv_inflight: Arc<std::sync::Mutex<HashMap<String, Arc<AtomicU32>>>>,
    compactions: Arc<std::sync::Mutex<HashMap<String, Arc<CompactionStats>>>>,
    /// How long this transfer's manifest lookups/inserts took, for the headers.
    manifest_stats: Arc<std::sync::Mutex<HashMap<String, Arc<ManifestStats>>>>,
    /// Transfers this receiver stopped because the sender went silent, and
    /// that have not been resumed since.
    ///
    /// The control plane keeps a receiver's transfer at `ACCEPTED`, so a list
    /// refetch (or a restart) would otherwise lose the interruption this device
    /// saw. Persisted next to the staged parts and read by the webview, which
    /// merges it over the fetched list.
    interrupted: Arc<tokio::sync::Mutex<HashSet<String>>>,
}

/// Where [`ReceiverState::interrupted`] is persisted, under the receiver root.
const INTERRUPTED_STATE_FILE: &str = "interrupted.json";

/// The interrupted set a previous run left behind.
///
/// A missing or unreadable file means "nothing known interrupted": the transfer
/// itself is untouched, and the worst case is the pre-persistence behaviour.
fn load_interrupted(root: &Path) -> HashSet<String> {
    std::fs::read_to_string(root.join(INTERRUPTED_STATE_FILE))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

/// Per-transfer manifest lookup timings.
pub(crate) struct ManifestStats {
    pub lookups: std::sync::Mutex<crate::transfer::report::LatencyHistogram>,
}

/// What one transfer spent writing its manifest, for the report and headers.
#[derive(Default)]
pub(crate) struct CompactionStats {
    pub count: AtomicU64,
    /// Wall time in `manifest::store`, nanoseconds.
    pub total_ns: AtomicU64,
    /// The part of `total_ns` spent while the transfer lock was held.
    pub under_lock_ns: AtomicU64,
}

/// Decrements a transfer's in-flight request count when a request ends.
struct InflightGuard(Arc<AtomicU32>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One chunk's identity within a receiver: transfer, file, index.
pub(crate) type ChunkKey = (String, String, u64);

type ChunkWaiters = Vec<tokio::sync::oneshot::Sender<Result<(), String>>>;

type InFlightMap = HashMap<ChunkKey, ChunkWaiters>;

impl ReceiverState {
    pub fn new(host: Arc<dyn ReceiverHost>, events: Arc<dyn EventSink>, root: PathBuf) -> Self {
        let staging_root = host
            .downloads_root()
            .ok()
            .map(|downloads| downloads.join(".vilsend"))
            .unwrap_or_else(|| root.clone());

        let interrupted = load_interrupted(&root);

        Self {
            host,
            events,
            root,
            staging_root,
            writers: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            keys: std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            auth_expectations: Arc::new(std::sync::Mutex::new(HashMap::new())),
            server_keys: Arc::new(auth::MemoryPublicKeyStore::new()),
            downloads: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            manifests: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            journals: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            in_flight: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            recv_inflight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            compactions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            manifest_stats: Arc::new(std::sync::Mutex::new(HashMap::new())),
            interrupted: Arc::new(tokio::sync::Mutex::new(interrupted)),
        }
    }

    /// Remember that this receiver stopped a transfer, and persist it.
    ///
    /// Called by the stall watchdog. The control plane keeps showing the
    /// transfer as accepted, so this is what keeps the interruption visible
    /// after a refetch or a restart.
    async fn mark_interrupted(&self, transfer_id: &str) {
        let mut interrupted = self.interrupted.lock().await;

        if interrupted.insert(transfer_id.to_owned()) {
            Self::persist_interrupted(&self.root, &interrupted).await;
        }
    }

    /// Forget a transfer's interruption: it was resumed, cancelled or swept.
    async fn clear_interrupted(&self, transfer_id: &str) {
        let mut interrupted = self.interrupted.lock().await;

        if interrupted.remove(transfer_id) {
            Self::persist_interrupted(&self.root, &interrupted).await;
        }
    }

    /// Transfers this receiver interrupted and has not seen resumed.
    ///
    /// The webview merges this over the fetched list, because the control
    /// plane's status does not carry the interruption.
    pub async fn interrupted_transfers(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.interrupted.lock().await.iter().cloned().collect();

        ids.sort();

        ids
    }

    /// Write the interrupted set, best effort: a failure costs the overlay for
    /// this run, never the transfer's staged parts.
    async fn persist_interrupted(root: &Path, ids: &HashSet<String>) {
        let mut sorted: Vec<&String> = ids.iter().collect();
        sorted.sort();

        let Ok(bytes) = serde_json::to_vec(&sorted) else {
            return;
        };

        if let Err(error) = tokio::fs::create_dir_all(root).await {
            tracing::warn!(%error, "could not create the receiver root for interrupted state");
            return;
        }

        if let Err(error) =
            crate::transfer::atomic_file::write_atomic(&root.join(INTERRUPTED_STATE_FILE), &bytes)
                .await
        {
            tracing::warn!(%error, "could not record interrupted transfers");
        }
    }

    /// Record what the backend expects of this transfer's sender, and register
    /// the key that must have signed the sender's token.
    ///
    /// Called when the webview reports the ACCEPT/RESUME response. The PEM is
    /// the key source injected at runtime; nothing is compiled in. A transfer
    /// whose key id is never registered fails its handshake rather than falling
    /// back to unauthenticated.
    pub fn set_auth_expectations(
        &self,
        transfer_id: String,
        expected_sender_device_id: uuid::Uuid,
        receiver_device_id: uuid::Uuid,
        server_key_id: String,
        expected_issuer: String,
        server_public_key_pem: &str,
    ) -> Result<(), String> {
        let public_key =
            auth::PublicKey::from_pem(server_public_key_pem).map_err(|error| error.to_string())?;

        self.server_keys.insert(server_key_id.clone(), public_key);
        self.auth_expectations
            .lock()
            .expect("receiver auth expectations map poisoned")
            .insert(
                transfer_id,
                AuthExpectations {
                    expected_sender_device_id,
                    receiver_device_id,
                    server_key_id,
                    expected_issuer,
                },
            );

        Ok(())
    }

    /// The expectations recorded for `transfer_id`, if the backend provided any.
    pub fn auth_expectations_for(&self, transfer_id: &str) -> Option<AuthExpectations> {
        self.auth_expectations
            .lock()
            .expect("receiver auth expectations map poisoned")
            .get(transfer_id)
            .cloned()
    }

    /// The counter of requests currently inside `receive` for this transfer.
    pub(crate) fn chunk_inflight_counter(&self, transfer_id: &str) -> Arc<AtomicU32> {
        let mut counters = self
            .recv_inflight
            .lock()
            .expect("receiver in-flight map poisoned");

        Arc::clone(
            counters
                .entry(transfer_id.to_owned())
                .or_insert_with(|| Arc::new(AtomicU32::new(0))),
        )
    }

    /// This transfer's per-lookup timings.
    pub(crate) fn manifest_stats(&self, transfer_id: &str) -> Arc<ManifestStats> {
        let mut counters = self
            .manifest_stats
            .lock()
            .expect("receiver manifest-stats map poisoned");

        Arc::clone(
            counters.entry(transfer_id.to_owned()).or_insert_with(|| {
                Arc::new(ManifestStats {
                    lookups: std::sync::Mutex::new(
                        crate::transfer::report::LatencyHistogram::default(),
                    ),
                })
            }),
        )
    }

    /// Time one manifest lookup or insert. The histogram is per transfer.
    pub(crate) fn record_manifest_lookup(&self, transfer_id: &str, elapsed: std::time::Duration) {
        self.manifest_stats(transfer_id)
            .lookups
            .lock()
            .expect("manifest lookup histogram poisoned")
            .record(elapsed.as_nanos().min(u64::MAX as u128) as u64);
    }

    pub(crate) fn manifest_lookup_summary(
        &self,
        transfer_id: &str,
    ) -> crate::transfer::report::LatencySummary {
        self.manifest_stats(transfer_id)
            .lookups
            .lock()
            .expect("manifest lookup histogram poisoned")
            .summary()
    }

    /// This transfer's cumulative manifest-write counters.
    pub(crate) fn compaction_stats(&self, transfer_id: &str) -> Arc<CompactionStats> {
        let mut counters = self
            .compactions
            .lock()
            .expect("receiver compaction map poisoned");

        Arc::clone(
            counters
                .entry(transfer_id.to_owned())
                .or_insert_with(|| Arc::new(CompactionStats::default())),
        )
    }

    /// Write the manifest, attributing its cost to this transfer.
    ///
    /// `under_transfer_lock` is the caller's statement about the lock it holds;
    /// the figures are what `recv_compaction_under_lock_ms` reports.
    pub(crate) async fn store_manifest(
        &self,
        transfer_id: &str,
        transfer_dir: &Path,
        manifest: &manifest::Manifest,
        under_transfer_lock: bool,
    ) -> std::io::Result<()> {
        let stats = self.compaction_stats(transfer_id);
        let started = std::time::Instant::now();

        let result = manifest::store(transfer_dir, manifest).await;

        let nanos = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;

        stats.count.fetch_add(1, Ordering::Relaxed);
        stats.total_ns.fetch_add(nanos, Ordering::Relaxed);

        if under_transfer_lock {
            stats.under_lock_ns.fetch_add(nanos, Ordering::Relaxed);
        }

        result
    }

    /// How many journal entries are buffered for this transfer. Cheap: one
    /// lock read, no disk.
    pub(crate) async fn journal_pending(&self, transfer_id: &str) -> u32 {
        let journal = { self.journals.lock().await.get(transfer_id).map(Arc::clone) };

        match journal {
            Some(journal) => journal.pending_len().await,
            None => 0,
        }
    }

    /// This transfer's journal batcher, started on first use.
    pub(crate) async fn journal_for(
        &self,
        transfer_id: &str,
        report: Arc<crate::transfer::report::Telemetry>,
    ) -> Arc<manifest::JournalWriter> {
        let mut journals = self.journals.lock().await;

        if let Some(writer) = journals.get(transfer_id) {
            return Arc::clone(writer);
        }

        let writer = manifest::JournalWriter::start(self.transfer_dir(transfer_id), report);

        journals.insert(transfer_id.to_owned(), Arc::clone(&writer));

        writer
    }

    /// Claim the right to write one chunk, or subscribe to the attempt already
    /// writing it. `None` means the caller owns the chunk; `Some` means another
    /// attempt is in progress and will wake this one when it finishes.
    pub(crate) async fn reserve_chunk(
        &self,
        key: &ChunkKey,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<(), String>>> {
        let mut in_flight = self.in_flight.lock().await;

        if let Some(waiters) = in_flight.get_mut(key) {
            let (tx, rx) = tokio::sync::oneshot::channel();

            waiters.push(tx);

            return Some(rx);
        }

        in_flight.insert(key.clone(), Vec::new());

        None
    }

    /// Finish one chunk's write and wake every waiter with the outcome.
    pub(crate) async fn release_chunk(&self, key: &ChunkKey, outcome: Result<(), String>) {
        let waiters = self.in_flight.lock().await.remove(key);

        if let Some(waiters) = waiters {
            for waiter in waiters {
                let _ = waiter.send(outcome.clone());
            }
        }
    }

    /// The lock that serialises one transfer's chunk writes.
    ///
    /// The outer map is held only for the clone. A transfer's lock is created on
    /// first use and lives until [`ReceiverState::forget_transfer`], so a long
    /// process does not accumulate one per transfer id it has ever seen.
    pub(crate) async fn transfer_lock(&self, transfer_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut writers = self.writers.lock().await;

        writers
            .entry(transfer_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// This transfer's chunk record, loaded from disk the first time it is
    /// touched after a restart.
    ///
    /// The map lock is taken only to get or insert the handle; the record's own
    /// lock is what a caller holds across a read-modify-write. The disk read is
    /// inside the map lock deliberately: two chunks arriving together on a
    /// fresh transfer must not both load and then race to insert.
    pub(crate) async fn manifest_handle(
        &self,
        transfer_id: &str,
    ) -> Arc<tokio::sync::Mutex<manifest::Manifest>> {
        let mut manifests = self.manifests.lock().await;

        if let Some(handle) = manifests.get(transfer_id) {
            return Arc::clone(handle);
        }

        let recovered =
            manifest::load_or_default(&self.transfer_dir(transfer_id), transfer_id).await;

        tracing::info!(
            transfer_id,
            completed_chunks = recovered.chunks.len(),
            "loaded transfer manifest"
        );

        let handle = Arc::new(tokio::sync::Mutex::new(recovered));

        manifests.insert(transfer_id.to_owned(), Arc::clone(&handle));

        handle
    }

    /// Drop the cached record for a transfer whose directory is gone.
    pub(crate) async fn forget_manifest(&self, transfer_id: &str) {
        self.manifests.lock().await.remove(transfer_id);
    }

    /// Drop a finished or cancelled transfer's lock.
    ///
    /// Called wherever a transfer is removed from `downloads`, so the map tracks
    /// the transfers that are live rather than every id ever seen. A lock still
    /// held by an in-flight chunk is not *removed* from under it — the holder
    /// owns an `Arc` — so forgetting one is safe: the next chunk for that id
    /// simply gets a fresh lock, and a transfer that is finished has no next
    /// chunk.
    pub(crate) async fn forget_transfer(&self, transfer_id: &str) {
        self.writers.lock().await.remove(transfer_id);

        // Flush anything still buffered and stop the batcher. A delivered
        // transfer folded those entries into its manifest; a cancelled one has
        // its staging directory removed, so a lost record costs nothing.
        let journal = { self.journals.lock().await.remove(transfer_id) };

        if let Some(journal) = journal {
            journal.shutdown().await;
        }

        self.recv_inflight
            .lock()
            .expect("receiver in-flight map poisoned")
            .remove(transfer_id);
        self.compactions
            .lock()
            .expect("receiver compaction map poisoned")
            .remove(transfer_id);
        self.manifest_stats
            .lock()
            .expect("receiver manifest-stats map poisoned")
            .remove(transfer_id);
        self.auth_expectations
            .lock()
            .expect("receiver auth expectations map poisoned")
            .remove(transfer_id);
    }

    /// The directory a transfer's parts and manifest live in.
    ///
    /// Under [`Self::staging_root`], not `root`: the chunks are written where
    /// the finished file will land, so the final publish is a same-volume
    /// rename instead of a copy out of app-data.
    pub(crate) fn transfer_dir(&self, transfer_id: &str) -> PathBuf {
        self.staging_root.join("incoming").join(transfer_id)
    }

    /// How many chunks of a transfer this device already holds.
    ///
    /// Derived from the persisted manifest, checked against the parts on disk,
    /// so it is the same number the sender's resume asks for — an interrupted
    /// transfer keeps its manifest after the watchdog drops its live state.
    /// Zero when the transfer is unknown or nothing survived.
    pub async fn received_chunk_count(&self, transfer_id: &str) -> u64 {
        let transfer_dir = self.transfer_dir(transfer_id);
        let record = manifest::load_or_default(&transfer_dir, transfer_id).await;

        recovered_progress(&record, &transfer_dir).await.1
    }

    /// Stop receiving a transfer and remove everything held for it.
    ///
    /// Shared by the sender's cancellation notice over the wire and the
    /// receiver's own UI: both mean the same thing, and only the reason
    /// recorded in the report differs. Returns whether the receiver knew of
    /// the transfer or found anything on disk to remove.
    pub(crate) async fn cancel_download(
        &self,
        transfer_id: &str,
        reason: &str,
    ) -> std::io::Result<bool> {
        let was_known = {
            let cached = self.manifests.lock().await.contains_key(transfer_id);

            cached || self.downloads.read().await.contains_key(transfer_id)
        };

        /*
         * The abort comes before the removal. A chunk being written holds its own
         * handle to the download rather than looking it up, so taking the entry out
         * of the map does not stop it — the flag does, at its next check. Removing
         * the directory underneath a writer that is already committed to a write
         * would only half-cancel the transfer; this way the write is refused and the
         * transfer is gone.
         */
        if let Some(download) = self.downloads.write().await.remove(transfer_id) {
            download.cancelled.store(true, Ordering::Relaxed);
            *download.status.lock().unwrap() = TransferStatus::Cancelled;

            self.events.emit(DomainEvent::TransferCancelled {
                progress: progress::make_download(&download),
            });

            chunk_sink::finalize_download(
                self,
                &download,
                TransferStatus::Cancelled,
                None,
                None,
                Some(reason.to_owned()),
            )
            .await;
        }

        self.keys.write().await.remove(transfer_id);

        // The transfer is gone, so its write lock is not worth keeping. Nothing is
        // removed from under a holder: an in-flight chunk owns an `Arc` to it and
        // finishes on the lock it already has.
        self.forget_transfer(transfer_id).await;
        self.forget_manifest(transfer_id).await;

        // A cancelled transfer is not a resumable interruption any more.
        self.clear_interrupted(transfer_id).await;

        let removed = cleanup::remove_transfer(&self.staging_root, transfer_id).await?;

        tracing::info!(
            transfer_id,
            removed_from_disk = removed,
            "cancelled a transfer"
        );

        Ok(was_known || removed)
    }

    /// Mark downloads that have gone silent for `timeout` as interrupted.
    ///
    /// Returns the transfers it interrupted, so the caller can tell the
    /// backend. Nothing on disk is removed: the chunks are still valid and a
    /// resume sends only the missing ones. The TTL sweep removes them if
    /// nobody comes back.
    pub(crate) async fn interrupt_stalled(&self, timeout: std::time::Duration) -> Vec<String> {
        let idle: Vec<Arc<DownloadState>> = {
            let downloads = self.downloads.read().await;

            downloads
                .values()
                .filter(|download| {
                    !download.paused.load(Ordering::Relaxed)
                        && !download.cancelled.load(Ordering::Relaxed)
                        && !matches!(
                            *download.status.lock().expect("download status poisoned"),
                            TransferStatus::Completed | TransferStatus::Interrupted
                        )
                        && download
                            .last_activity
                            .lock()
                            .expect("activity lock poisoned")
                            .elapsed()
                            >= timeout
                })
                .cloned()
                .collect()
        };

        let mut interrupted = Vec::new();

        for download in idle {
            // A completion that raced the scan settles the transfer; taking the
            // entry out is what claims it for the watchdog.
            if self
                .downloads
                .write()
                .await
                .remove(&download.transfer_id)
                .is_none()
            {
                continue;
            }

            if matches!(
                *download.status.lock().expect("download status poisoned"),
                TransferStatus::Completed
            ) {
                continue;
            }

            *download.status.lock().expect("download status poisoned") =
                TransferStatus::Interrupted;

            self.mark_interrupted(&download.transfer_id).await;

            self.events.emit(DomainEvent::TransferInterrupted {
                progress: progress::make_download(&download),
            });

            chunk_sink::finalize_download(
                self,
                &download,
                TransferStatus::Interrupted,
                Some("stall"),
                Some(format!("no chunk received for {}s", timeout.as_secs())),
                None,
            )
            .await;

            // A resume opens a fresh session, which derives a fresh key.
            self.keys.write().await.remove(&download.transfer_id);
            self.forget_transfer(&download.transfer_id).await;
            self.forget_manifest(&download.transfer_id).await;

            tracing::warn!(
                transfer_id = %download.transfer_id,
                timeout_secs = timeout.as_secs(),
                "receiver interrupted a stalled transfer"
            );

            interrupted.push(download.transfer_id.clone());
        }

        interrupted
    }
}

/// Every route the receiver serves, in one place.
///
/// The shell binds this to the receiver port, and the end-to-end tests run the
/// same router over an ephemeral one — so a handler that works in a test is a
/// handler the application serves, and the two cannot drift apart.
pub fn router(state: ReceiverState) -> axum::Router {
    axum::Router::new()
        .route("/transfer/public-key", axum::routing::get(get_public_key))
        .route("/transfer/start", axum::routing::post(start_transfer))
        .route("/transfer/chunk", axum::routing::post(receive))
        .route("/transfer/status", axum::routing::get(transfer_status))
        .route(
            "/transfer/resume",
            axum::routing::post(resume_with_manifest),
        )
        .route("/transfer/cancel", axum::routing::post(cancel_transfer))
        /*
         * A chunk body is at most `MAX_CHUNK_SIZE`, plus the AEAD tag and the
         * request-independent fixed overhead. Compression only ever shrinks a
         * body, so this bound covers compressed and identity chunks alike.
         * `/transfer/start` descriptions share the limit and are far smaller.
         */
        .layer(DefaultBodyLimit::max(
            crate::transfer::constants::MAX_CHUNK_SIZE + 1024 * 1024,
        ))
        .with_state(state)
}

fn header(headers: &HeaderMap, name: &str) -> TransferResult<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| TransferError::Invalid(format!("missing {name}")))
}

/// A receiver request that passed the bearer check.
///
/// The one place the receiver's `Authorization` rule lives: handlers take this
/// extractor instead of reading the header themselves, so the v2 endpoints
/// inherit the same rule and changing what counts as authorised is one edit.
/// `Transfer-Id` is parsed alongside it for the endpoints that address one
/// transfer.
pub struct AuthorizedTransfer {
    /// The bearer token presented on `Authorization`, when it carried one.
    pub token: Option<String>,
    transfer_id: Option<String>,
}

impl AuthorizedTransfer {
    /// The transfer this request is for; `400` when `Transfer-Id` is absent.
    pub fn transfer_id(&self) -> TransferResult<String> {
        self.transfer_id.clone().ok_or_else(|| {
            tracing::warn!("missing Transfer-Id");
            TransferError::Invalid("missing Transfer-Id".into())
        })
    }
}

#[async_trait::async_trait]
impl<S: Send + Sync> FromRequestParts<S> for AuthorizedTransfer {
    type Rejection = TransferError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let Some(authorization) = parts.headers.get("Authorization") else {
            tracing::warn!("request without authorization");
            return Err(TransferError::Unauthorized("missing authorization".into()));
        };

        /*
         * shortcut: presence-only. The control plane sends no transfer token on
         * START_TRANSFER, so the sender's header is `Bearer ` with an empty
         * token; requiring a matching token here would reject every current
         * transfer. Tighten here once the backend issues one to both sides.
         */
        let token = authorization
            .to_str()
            .ok()
            .and_then(auth::presented_bearer)
            .map(str::to_owned);

        let authorized = Self {
            token,
            transfer_id: header(&parts.headers, "Transfer-Id").ok(),
        };

        tracing::debug!(
            transfer_id = ?authorized.transfer_id,
            has_bearer = authorized.token.is_some(),
            "request authorized"
        );

        Ok(authorized)
    }
}

fn resolve_download_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let store = app
        .store("settings.json")
        .map_err(|error| format!("failed to open settings store: {error}"))?;

    if let Some(value) = store.get("default_download_location") {
        if let Some(path) = value.as_str() {
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    app.path()
        .download_dir()
        .map_err(|error| format!("failed to resolve Downloads folder: {error}"))
}

fn check_receiver_storage(path: &Path) -> Result<u64, String> {
    let path = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    };

    let disks = Disks::new_with_refreshed_list();

    for disk in disks.list() {
        if path.starts_with(disk.mount_point()) {
            return Ok(disk.available_space());
        }
    }

    Err("unable to determine receiver storage availability".into())
}

/// Take in a description the sender worked out after its session was opened.
///
/// Returns whether it described something this receiver did not already hold —
/// which is what a streaming sender's second handshake looks like, as opposed to
/// a duplicate start from a sender that crashed and came back.
async fn absorb_expected(
    state: &ReceiverState,
    transfer_id: &str,
    described: Option<ExpectedTransfer>,
) -> bool {
    let Some(described) = described.filter(|described| described.transfer_id == transfer_id) else {
        return false;
    };

    let handle = state.manifest_handle(transfer_id).await;
    let mut known = handle.lock().await;

    if known.expected.as_ref() == Some(&described) {
        return false;
    }

    known.expected = Some(described);

    /*
     * Stored under the record's own lock: `store` empties the journal, so it
     * must not interleave with an append from an arriving chunk.
     */
    if let Err(error) = state
        .store_manifest(transfer_id, &state.transfer_dir(transfer_id), &known, false)
        .await
    {
        tracing::warn!(
            transfer_id,
            %error,
            "could not record the sender's digests; this transfer cannot be checked if this \
             process ends"
        );
    }

    true
}

pub async fn start_transfer(
    State(state): State<ReceiverState>,
    _auth: AuthorizedTransfer,
    headers: HeaderMap,
    Json(request): Json<StartTransferRequest>,
) -> TransferResult<StatusCode> {
    let initialization_started = std::time::Instant::now();

    tracing::info!(
        transfer_id = %request.transfer_id,
        sender_public_key_len = request.sender_ephemeral_public_key.len(),
        "received start transfer request"
    );

    /*
     * Device auth. The sender must prove, offline, that the backend minted this
     * transfer's token for it. With no recorded expectations — an old backend,
     * or a transfer accepted before this feature — the session proceeds as
     * before. With expectations, a bad or absent token ends the session before
     * a single file byte is read.
     */
    match state.auth_expectations_for(&request.transfer_id) {
        None => tracing::warn!(
            transfer_id = %request.transfer_id,
            "server did not provide auth expectations; proceeding without device auth"
        ),

        Some(expected) => {
            let presented = headers
                .get(auth::DEVICE_AUTH_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(auth::presented_bearer);

            let verified = (|| {
                let token = presented
                    .ok_or_else(|| auth::AuthError::Decode("missing device auth header".into()))?;
                let public_key = state
                    .server_keys
                    .public_key(&expected.server_key_id)
                    .ok_or_else(|| {
                        auth::AuthError::Decode(format!(
                            "unknown server key id {}",
                            expected.server_key_id
                        ))
                    })?;
                let transfer_id = uuid::Uuid::parse_str(&request.transfer_id)
                    .map_err(|error| auth::AuthError::Decode(format!("transfer id: {error}")))?;

                auth::verify_sender_token(
                    token,
                    &public_key,
                    &auth::VerifyExpectations {
                        transfer_id,
                        expected_sender_device_id: expected.expected_sender_device_id,
                        my_receiver_device_id: expected.receiver_device_id,
                        expected_issuer: &expected.expected_issuer,
                        expected_purpose: auth::DEVICE_AUTH_PURPOSE,
                    },
                )
            })();

            match verified {
                Ok(claims) => tracing::info!(
                    transfer_id = %request.transfer_id,
                    sender_device = %claims.sender_device_id,
                    "sender device authenticated"
                ),

                Err(error) => {
                    tracing::warn!(
                        transfer_id = %request.transfer_id,
                        peer = "direct",
                        %error,
                        "sender device authentication FAILED"
                    );

                    return Err(TransferError::SenderAuthenticationFailed(error));
                }
            }
        }
    }

    /*
     * A session is the sender asking again. Whatever it was refused before, this
     * session starts from what the receiver actually holds — which is what the
     * sender is about to ask for and re-send.
     */
    if let Some(download) = state.downloads.read().await.get(&request.transfer_id) {
        download.refused.store(false, Ordering::Relaxed);
    }

    /*
     * Decode sender ephemeral public key
     */
    let sender_public =
        crypto::decode_public_key(&request.sender_ephemeral_public_key).map_err(|e| {
            tracing::warn!(
                transfer_id = %request.transfer_id,
                error = %e,
                "failed to decode sender public key"
            );

            TransferError::Invalid(e)
        })?;

    tracing::debug!(
        transfer_id = %request.transfer_id,
        "sender public key decoded"
    );

    if state
        .downloads
        .read()
        .await
        .contains_key(&request.transfer_id)
    {
        /*
         * A streaming sender opens its session with nothing described and
         * describes the files later, once it has hashed them — so this second
         * handshake is how the digests reach a transfer that is already running.
         * Nothing is re-established; the session and its key are the ones
         * already in force, and the conflict is still the answer.
         */
        if absorb_expected(&state, &request.transfer_id, request.expected).await {
            tracing::info!(
                transfer_id = %request.transfer_id,
                "recorded the sender's digests on a live transfer"
            );

            return Err(TransferError::Conflict(format!(
                "transfer {} is already active",
                request.transfer_id
            )));
        }

        tracing::warn!(
            transfer_id = %request.transfer_id,
            "duplicate transfer request rejected"
        );

        let duplicate = Arc::new(DownloadState {
            transfer_id: request.transfer_id.clone(),
            total_bytes: request.file_size,
            received_bytes: AtomicU64::new(0),
            received_chunks: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            dirs_created: Mutex::new(HashSet::new()),
            started_at: std::time::Instant::now(),
            last_activity: Mutex::new(std::time::Instant::now()),
            status: Mutex::new(TransferStatus::Failed),
            report: crate::transfer::report::Telemetry::new(
                crate::transfer::report::Role::Receiver,
            ),
            phases: Mutex::new(crate::transfer::report::PhaseTimings::default()),
            network_report: Mutex::new(network_report::NetworkReport::new(
                crate::transfer::report::Role::Receiver,
                &request.transfer_id,
                network_report::paths(None, None),
                None,
            )),
            network_written: Mutex::new(std::time::Instant::now()),
        });

        state.events.emit(DomainEvent::TransferFailed {
            progress: progress::make_download(&duplicate),
        });

        return Err(TransferError::Conflict(format!(
            "transfer {} is already active",
            request.transfer_id
        )));
    }

    let destination_root = state.host.downloads_root().map_err(|e| {
        tracing::error!(
            transfer_id = %request.transfer_id,
            error = %e,
            "failed to resolve receiver download root"
        );

        TransferError::Internal(e)
    })?;

    let available_space = state.host.available_space(&destination_root).map_err(|e| {
        tracing::error!(
            transfer_id = %request.transfer_id,
            error = %e,
            "failed to determine receiver storage availability"
        );

        TransferError::Internal(e)
    })?;

    if available_space < request.file_size {
        tracing::warn!(
            transfer_id = %request.transfer_id,
            required_bytes = request.file_size,
            available_bytes = available_space,
            "receiver does not have enough free storage"
        );

        let insufficient = Arc::new(DownloadState {
            transfer_id: request.transfer_id.clone(),
            total_bytes: request.file_size,
            received_bytes: AtomicU64::new(0),
            received_chunks: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            dirs_created: Mutex::new(HashSet::new()),
            started_at: std::time::Instant::now(),
            last_activity: Mutex::new(std::time::Instant::now()),
            status: Mutex::new(TransferStatus::Failed),
            report: crate::transfer::report::Telemetry::new(
                crate::transfer::report::Role::Receiver,
            ),
            phases: Mutex::new(crate::transfer::report::PhaseTimings::default()),
            network_report: Mutex::new(network_report::NetworkReport::new(
                crate::transfer::report::Role::Receiver,
                &request.transfer_id,
                network_report::paths(None, None),
                None,
            )),
            network_written: Mutex::new(std::time::Instant::now()),
        });

        state.events.emit(DomainEvent::TransferFailed {
            progress: progress::make_download(&insufficient),
        });

        return Err(TransferError::InsufficientStorage(format!(
            "insufficient storage for receiver: requires {} bytes, has {} bytes available",
            request.file_size, available_space
        )));
    }

    /*
     * Load receiver private key
     */
    let private_key_string = state.host.device_private_key().map_err(|e| {
        tracing::error!(
            transfer_id = %request.transfer_id,
            error = %e,
            "failed to load receiver private key"
        );

        TransferError::Internal(e)
    })?;

    tracing::debug!(
        transfer_id = %request.transfer_id,
        private_key_len = private_key_string.len(),
        "receiver private key loaded"
    );

    let receiver_private = crypto::decode_private_key(&private_key_string).map_err(|e| {
        tracing::error!(
            transfer_id = %request.transfer_id,
            error = %e,
            "failed to decode receiver private key"
        );

        TransferError::Internal(e)
    })?;

    tracing::debug!(
        transfer_id = %request.transfer_id,
        "receiver private key decoded"
    );

    /*
     * Derive shared secret
     */
    let shared_secret = crypto::derive_shared_secret(&receiver_private, &sender_public);

    tracing::debug!(
        transfer_id = %request.transfer_id,
        "shared secret derived"
    );

    /*
     * Derive AES-256 transfer key
     */
    let transfer_key = crypto::derive_transfer_key(&shared_secret).map_err(|e| {
        tracing::error!(
            transfer_id = %request.transfer_id,
            error = %e,
            "failed to derive transfer key"
        );

        TransferError::Internal(e)
    })?;

    tracing::debug!(
        transfer_id = %request.transfer_id,
        "transfer key derived"
    );

    /*
     * Store transfer key
     */
    {
        let mut keys = state.keys.write().await;

        keys.insert(request.transfer_id.clone(), transfer_key);

        tracing::debug!(
            transfer_id = %request.transfer_id,
            active_transfers = keys.len(),
            "transfer key stored"
        );
    }

    /*
     * Recover what this receiver already has of the transfer.
     *
     * A sender that re-offers a transfer — because the connection dropped, or
     * the app was restarted — arrives here again. The manifest on disk is what
     * remembers which chunks were completed before that, so loading it now
     * means the first chunk to arrive is measured against real progress rather
     * than an empty record. Nothing about the request or the response changes;
     * this is the receiver looking at its own storage.
     */
    /*
     * The digests the sender describes for its files.
     *
     * They are the only expectation the receiver did not write for itself, so
     * they are the only thing an assembled file can be checked against — see
     * [`crate::transfer::integrity`]. A description for a different transfer is
     * refused rather than kept: it would check this transfer's file against
     * another's bytes and fail it for the wrong reason.
     */
    let described = match request.expected {
        Some(expected) if expected.transfer_id == request.transfer_id => Some(expected),

        Some(expected) => {
            tracing::warn!(
                transfer_id = %request.transfer_id,
                described = %expected.transfer_id,
                "the sender described digests for a different transfer; ignoring them"
            );

            None
        }

        None => None,
    };

    let recovered = {
        let handle = state.manifest_handle(&request.transfer_id).await;
        let mut known = handle.lock().await;

        /*
         * The sender is the authority on its own transfer, so what it describes
         * replaces what was remembered — including the digests of an earlier
         * attempt, whose bytes are no longer the ones being sent.
         */
        let changed = described.is_some() && known.expected != described;

        if changed {
            known.expected = described.clone();

            /*
             * Written down as well as remembered, so that the digests outlive
             * this process: a receiver that restarts mid-transfer has to be
             * able to check the file it goes on to assemble, and by then the
             * sender may be gone. Stored under the record's lock because
             * `store` empties the journal.
             */
            let transfer_dir = state.transfer_dir(&request.transfer_id);

            if let Err(error) = state
                .store_manifest(&request.transfer_id, &transfer_dir, &known, false)
                .await
            {
                tracing::warn!(
                    transfer_id = %request.transfer_id,
                    %error,
                    "could not record the sender's digests; this transfer cannot be checked \
                     if this process ends"
                );
            }
        }

        known.clone()
    };

    /*
     * What the recovered manifest is worth as progress, checked against the
     * bytes on disk rather than believed: a receiver that restarted, or whose
     * files were disturbed while it was away, must not report progress it
     * cannot produce. This is what the first event below carries, so a resumed
     * transfer opens at the progress it already has instead of at zero.
     */
    let (received_bytes, received_chunks) =
        recovered_progress(&recovered, &state.transfer_dir(&request.transfer_id)).await;

    // What this receiver advertised when it accepted, for its network report.
    let network_manifest = crate::transfer::transport_manifest::probe().await;

    let download = Arc::new(DownloadState {
        transfer_id: request.transfer_id.clone(),

        total_bytes: request.file_size,
        received_bytes: AtomicU64::new(received_bytes),

        received_chunks: AtomicU64::new(received_chunks),

        paused: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),

        refused: AtomicBool::new(false),
        dirs_created: Mutex::new(HashSet::new()),

        started_at: std::time::Instant::now(),

        last_activity: Mutex::new(std::time::Instant::now()),

        status: Mutex::new(TransferStatus::Pending),
        report: crate::transfer::report::Telemetry::new(crate::transfer::report::Role::Receiver),
        phases: Mutex::new(crate::transfer::report::PhaseTimings {
            initialization_seconds: Some(initialization_started.elapsed().as_secs_f64()),
            ..crate::transfer::report::PhaseTimings::default()
        }),
        network_report: Mutex::new(network_report::NetworkReport::new(
            crate::transfer::report::Role::Receiver,
            &request.transfer_id,
            network_report::paths(Some(&network_manifest), None),
            None,
        )),
        network_written: Mutex::new(std::time::Instant::now()),
    });

    /*
     * Register active download
     */
    state
        .downloads
        .write()
        .await
        .insert(request.transfer_id.clone(), download.clone());

    // A new session (a first start or a resume) supersedes an interruption this
    // receiver recorded; the transfer is live again.
    state.clear_interrupted(&request.transfer_id).await;

    chunk_sink::write_network_report(&state, &download, TransferStatus::Pending, true).await;

    tracing::info!(
        transfer_id = %request.transfer_id,
        elapsed_ms = initialization_started.elapsed().as_millis() as u64,
        "receiver: session created"
    );

    /*
     * Notify frontend so it can immediately show the transfer.
     */
    state.events.emit(DomainEvent::TransferProgress {
        progress: progress::make_download(&download),
    });

    tracing::info!(
        transfer_id = %request.transfer_id,
        elapsed_ms = initialization_started.elapsed().as_millis() as u64,
        "receiver: transfer session established"
    );

    Ok(StatusCode::OK)
}

/// Which encoding a chunk request declares.
///
/// Absent is identity — the frozen v1 body. An unknown value is refused rather
/// than guessed, because guessing wrong means writing bytes the sender did not
/// mean.
fn chunk_encoding(headers: &HeaderMap) -> std::result::Result<ChunkEncoding, String> {
    let Some(value) = headers.get(compression::CHUNK_ENCODING_HEADER) else {
        return Ok(ChunkEncoding::Identity);
    };

    let raw = value
        .to_str()
        .map_err(|_| "chunk encoding is not valid UTF-8".to_string())?;

    ChunkEncoding::parse(raw).ok_or_else(|| format!("unsupported chunk encoding: {raw}"))
}

/// The plaintext length the sender described for one chunk, if it did.
///
/// This is the decompression bound. A sender built alongside this receiver
/// always describes its chunks, so the fallback
/// ([`compression::MAX_DECOMPRESSED_CHUNK_BYTES`]) is only reached by a peer
/// that compressed without saying what it was sending.
async fn expected_chunk_length(
    state: &ReceiverState,
    transfer_id: &str,
    file_id: &str,
    chunk_index: u64,
) -> Option<u64> {
    let handle = state.manifest_handle(transfer_id).await;
    let known = handle.lock().await;

    known
        .expected
        .as_ref()
        .and_then(|expected| expected.file(file_id))
        .and_then(|file| file.chunk(chunk_index))
        .map(|chunk| chunk.length)
}

pub async fn receive(
    State(state): State<ReceiverState>,
    auth: AuthorizedTransfer,
    headers: HeaderMap,
    body: Bytes,
) -> TransferResult<(StatusCode, HeaderMap)> {
    tracing::debug!(body_size = body.len(), "chunk upload request received");

    let transfer = auth.transfer_id()?;

    // Counted from here to the end of the response, which is what the sender's
    // `recv_inflight_map_len` reports. Dropped on every return path.
    let inflight_counter = state.chunk_inflight_counter(&transfer);
    inflight_counter.fetch_add(1, Ordering::Relaxed);
    let _inflight = InflightGuard(inflight_counter);

    let file = header(&headers, "File-Id").map_err(|e| {
        tracing::warn!(
            transfer_id=%transfer,
            error=?e,
            "missing File-Id"
        );
        e
    })?;

    let relative = header(&headers, "Relative-Path").map_err(|e| {
        tracing::warn!(
            transfer_id=%transfer,
            error=?e,
            "missing Relative-Path"
        );
        e
    })?;

    let index = header(&headers, "Chunk-Index")
        .map_err(|e| {
            tracing::warn!(
                transfer_id=%transfer,
                error=?e,
                "missing Chunk-Index"
            );
            e
        })?
        .parse::<u64>()
        .map_err(|e| {
            tracing::warn!(
                transfer_id=%transfer,
                error=%e,
                "invalid Chunk-Index"
            );

            TransferError::Invalid(format!("invalid Chunk-Index: {e}"))
        })?;

    let total = header(&headers, "Total-Chunks")
        .map_err(|e| {
            tracing::warn!(
                transfer_id=%transfer,
                error=?e,
                "missing Total-Chunks"
            );
            e
        })?
        .parse::<u64>()
        .map_err(|e| {
            tracing::warn!(
                transfer_id=%transfer,
                error=%e,
                "invalid Total-Chunks"
            );

            TransferError::Invalid(format!("invalid Total-Chunks: {e}"))
        })?;

    tracing::debug!(
        transfer_id=%transfer,
        file_id=%file,
        chunk=index,
        total_chunks=total,
        relative_path=%relative,
        body_size=body.len(),
        "chunk metadata parsed"
    );

    if total == 0 {
        return Err(TransferError::Invalid("total chunks cannot be zero".into()));
    }

    if index >= total {
        return Err(TransferError::Invalid(format!(
            "chunk index {index} exceeds total chunks {total}"
        )));
    }

    /*
     * The containment rule lives in the shared core rather than here, so that
     * the v2 framed session is held to exactly the same one. A path that is
     * absolute, or that climbs out with `..`, would let a sender write anywhere
     * the process can reach; a second protocol with its own copy of this check
     * is a second chance to get it wrong.
     */
    if !chunk_sink::is_contained(&relative) {
        tracing::warn!(
            transfer_id=%transfer,
            path=%relative,
            "unsafe path rejected"
        );

        return Err(TransferError::Invalid("unsafe relative path".into()));
    }

    let transfer_key = {
        let keys = state.keys.read().await;

        match keys.get(&transfer) {
            Some(key) => {
                tracing::debug!(
                    transfer_id=%transfer,
                    "transfer key found"
                );

                *key
            }

            None => {
                tracing::error!(
                    transfer_id=%transfer,
                    "transfer key missing"
                );

                return Err(TransferError::Unauthorized(
                    "unknown transfer session".into(),
                ));
            }
        }
    };

    let download = {
        let downloads = state.downloads.read().await;

        match downloads.get(&transfer).cloned() {
            Some(download) => download,

            None => {
                return Err(TransferError::NotFound(
                    "download state not found".to_string(),
                ));
            }
        }
    };

    /*
     * A transfer whose assembly was refused does not take chunks until the
     * sender has been told and has come back for the ones that are missing.
     *
     * The sender counts a chunk as delivered when this handler answers `200`,
     * and it finishes the transfer when its queue drains. Once something has
     * been discarded, answering the *next* chunk — the retry of some other one,
     * which is exactly what the sender does after a failure — would let that
     * queue drain and the sender report a file as delivered that the receiver
     * refused to assemble. Refusing everything until a new session says so is
     * what keeps the two sides telling the same story.
     *
     * An atomic on the download state, not a lock on a process-wide set: every
     * chunk of every transfer used to take that lock to read one boolean.
     */
    if download.refused.load(Ordering::Relaxed) {
        return Err(TransferError::Conflict(format!(
            "{transfer} cannot be assembled as it stands; open a session to \
             resume it and send the chunks that are missing"
        )));
    }

    /*
     * A chunk arriving is the proof the sender is still there; the stall
     * watchdog reads this to tell a slow transfer from an abandoned one.
     */
    *download
        .last_activity
        .lock()
        .expect("activity lock poisoned") = std::time::Instant::now();

    /*
     * A chunk that arrives after the file was published is not needed: the
     * receiver answered the last chunk only once the file was delivered. It is
     * acknowledged and dropped rather than written into a directory that no
     * longer exists.
     */
    if matches!(
        *download.status.lock().expect("download status poisoned"),
        TransferStatus::Completed
    ) {
        return Ok((StatusCode::OK, HeaderMap::new()));
    }

    tracing::debug!(
        transfer_key_hash=%crate::transfer::hash::hex(&transfer_key),
        "sender transfer key fingerprint"
    );

    let nonce_b64 = header(&headers, "Chunk-Nonce").map_err(|e| {
        tracing::warn!(
            transfer_id=%transfer,
            chunk=index,
            error=?e,
            "missing Chunk-Nonce"
        );

        e
    })?;

    let nonce = STANDARD.decode(&nonce_b64).map_err(|e| {
        tracing::warn!(
            transfer_id=%transfer,
            chunk=index,
            error=%e,
            "nonce base64 decode failed"
        );

        TransferError::Invalid("invalid nonce encoding".into())
    })?;

    if nonce.len() != 12 {
        tracing::warn!(
            transfer_id=%transfer,
            chunk=index,
            nonce_length=nonce.len(),
            "invalid nonce length"
        );

        return Err(TransferError::Invalid("nonce must be 12 bytes".into()));
    }

    tracing::debug!(
        transfer_id=%transfer,
        chunk=index,
        nonce=%nonce_b64,
        ciphertext_size=body.len(),
        "attempting chunk decrypt"
    );

    /*
     * Decryption is CPU work on the whole chunk, so it goes to the blocking
     * pool rather than stalling every other transfer sharing this runtime. The
     * body is a `Bytes` — handed over by reference count, not copied.
     */
    let ciphertext_size = body.len();
    let body_for_decrypt = body.clone();

    let decrypted = match tokio::task::spawn_blocking(move || {
        crypto::decrypt_chunk(&transfer_key, &nonce, &body_for_decrypt)
    })
    .await
    {
        Ok(Ok(data)) => data,

        Ok(Err(e)) => {
            tracing::error!(
                transfer_id=%transfer,
                chunk=index,
                error=%e,
                nonce=%nonce_b64,
                ciphertext_size,
                "chunk decryption failed"
            );

            return Err(TransferError::Invalid(format!("chunk decrypt failed: {e}")));
        }

        Err(error) => {
            tracing::error!(
                transfer_id=%transfer,
                chunk=index,
                %error,
                "the chunk decryption task failed"
            );

            return Err(TransferError::Internal(format!(
                "the decryption task failed: {error}"
            )));
        }
    };

    tracing::debug!(
        transfer_id=%transfer,
        chunk=index,
        decrypted_size=decrypted.len(),
        "chunk decrypted"
    );

    /*
     * Expand the chunk if the sender compressed it.
     *
     * The header is per chunk, and absent means identity — the same body every
     * v1 peer has always sent. A receiver only advertises zstd on the handshake,
     * so a compressed body here is one this receiver said it could decode.
     *
     * The expansion is bounded by the sender's own description of the chunk. A
     * compressed body that would expand past it is refused rather than
     * allocated: a few MiB on the wire must not become gigabytes in memory.
     */
    let plaintext = match chunk_encoding(&headers) {
        Ok(ChunkEncoding::Identity) => decrypted,

        Ok(ChunkEncoding::Zstd) => {
            let limit = expected_chunk_length(&state, &transfer, &file, index)
                .await
                .unwrap_or(compression::MAX_DECOMPRESSED_CHUNK_BYTES as u64)
                as usize;

            match compression::decompress(&decrypted, limit) {
                Ok(plaintext) => plaintext,

                Err(error) => {
                    tracing::warn!(
                        transfer_id=%transfer,
                        chunk=index,
                        limit,
                        error=%error,
                        "chunk declared zstd but did not decompress"
                    );

                    return Err(TransferError::Invalid(format!(
                        "chunk decompression failed: {error}"
                    )));
                }
            }
        }

        Err(message) => {
            tracing::warn!(
                transfer_id=%transfer,
                chunk=index,
                %message,
                "chunk declared an encoding this receiver does not know"
            );

            return Err(TransferError::Invalid(message));
        }
    };

    tracing::debug!(
        transfer_id=%transfer,
        chunk=index,
        plaintext_size=plaintext.len(),
        "chunk ready to store"
    );

    /*
     * Everything above this line is v1's own: the frozen header set, the
     * session lookup, the decryption. Everything below is the shared durable
     * core, which is also what the v2 framed session calls — see
     * `crate::transfer::chunk_sink`.
     *
     * One implementation of the write order is what keeps the two protocols
     * from drifting apart on the one property that matters: a chunk is counted
     * only once its bytes are written, and its manifest entry is recorded only
     * after them.
     */
    let (sink_timings, file_complete) = match chunk_sink::accept(
        &state, &download, &transfer, &file, index, total, plaintext,
    )
    .await
    {
        Ok((
            chunk_sink::Accepted::Stored | chunk_sink::Accepted::AlreadyPresent,
            timings,
            file_complete,
        )) => (timings, file_complete),

        Err(chunk_sink::SinkError::Cancelled(_)) => {
            return Err(TransferError::Conflict("transfer cancelled".into()));
        }

        Err(error) => {
            chunk_sink::finalize_download(
                &state,
                &download,
                TransferStatus::Failed,
                Some("persistence"),
                Some(error.to_string()),
                None,
            )
            .await;

            return Err(TransferError::Internal(error.to_string()));
        }
    };

    /*
     * Only the chunk that completes the file can produce anything but
     * `Incomplete`, and `finish` takes the transfer lock. Every other chunk
     * answers without that lock, so a burst of finishing chunks no longer
     * queues behind one another on a transfer they have nothing left to do to.
     */
    let completion = if file_complete {
        chunk_sink::finish(&state, &download, &transfer, &file, total, &relative).await
    } else {
        Ok(chunk_sink::Completion::Incomplete)
    };

    match completion {
        Ok(chunk_sink::Completion::Incomplete | chunk_sink::Completion::Published) => {}

        /*
         * Chunks the sender counted as delivered are not all still here, or the
         * file they assemble into is not the one it described. Answering `200`
         * would let it finish a transfer whose file can never be assembled;
         * refusing fails its transfer, and its next resume asks what the
         * receiver holds and is told the truth.
         *
         * The two refusals keep their own status codes, because `409` and `422`
         * are frozen v1 and an installed client distinguishes them.
         */
        Ok(chunk_sink::Completion::Refused {
            kind,
            lost,
            message,
        }) => {
            match kind {
                /*
                 * The bytes that are still valid are kept; the ones named here
                 * were dropped and have to come again. Naming them lets the
                 * sender resend exactly those instead of failing the transfer
                 * or starting over.
                 */
                chunk_sink::Refusal::Pruned => {
                    let mut response_headers = HeaderMap::new();

                    let indices = lost
                        .iter()
                        .map(|index| index.to_string())
                        .collect::<Vec<_>>()
                        .join(",");

                    if let Ok(value) = HeaderValue::from_str(&indices) {
                        response_headers
                            .insert(crate::transfer::http_client::MISSING_CHUNKS_HEADER, value);
                    }

                    return Ok((StatusCode::CONFLICT, response_headers));
                }

                chunk_sink::Refusal::IntegrityMismatch => {
                    return Err(TransferError::Unprocessable(message));
                }
            }
        }

        Err(error) => {
            /*
             * The file could not be assembled — a missing part, a disk error, a
             * publish that failed. That is the receiver's own state, so it goes
             * in the receiver's report with the stage that produced it, rather
             * than only into a status code the sender reads as "retry".
             */
            chunk_sink::finalize_download(
                &state,
                &download,
                TransferStatus::Failed,
                Some("assembly"),
                Some(error.to_string()),
                None,
            )
            .await;

            return Err(TransferError::Internal(error.to_string()));
        }
    }

    tracing::debug!(
        transfer_id=%transfer,
        chunk=index,
        "chunk processing complete"
    );

    Ok((
        StatusCode::OK,
        chunk_telemetry_headers(&state, &download, &transfer, sink_timings).await,
    ))
}

/// The additive headers on a chunk `200`: where the durability step went, the
/// receiver's live counters, and how much of the sender's `http` time they
/// explain. An installed sender ignores them.
///
/// Telemetry only, and not free: building them costs a manifest lock and ~20
/// header allocations. They are therefore sampled — the first chunk of a
/// transfer, then every [`TELEMETRY_SAMPLE_EVERY`] — so the report keeps a
/// representative series while the steady-state ACK does not pay for it.
const TELEMETRY_SAMPLE_EVERY: u64 = 8;

async fn chunk_telemetry_headers(
    state: &ReceiverState,
    download: &DownloadState,
    transfer: &str,
    sink_timings: chunk_sink::SinkTimings,
) -> HeaderMap {
    let received = download.received_chunks.load(Ordering::Relaxed);

    if received > 1 && !received.is_multiple_of(TELEMETRY_SAMPLE_EVERY) {
        return HeaderMap::new();
    }

    let mut response_headers = HeaderMap::new();

    /*
     * The receiver's live counters, for the sender's `timeseries`. Each is a
     * counter read or an in-memory value — no disk walk and no new timer — so
     * the per-chunk cost is a handful of headers.
     */
    let (journal_flushes, journal_entries) = download.report.journal_totals();

    let compaction = state.compaction_stats(transfer);

    /*
     * The in-memory manifest, as the sender's time series sees it: how many
     * chunks it holds, what it costs, and how fast a lookup is.
     */
    let (manifest_chunks, manifest_memory) = {
        let handle = state.manifest_handle(transfer).await;
        let record = handle.lock().await;

        (record.chunk_count(), record.memory_estimate())
    };

    let lookups = state.manifest_lookup_summary(transfer);
    let microseconds = |millis: Option<f64>| millis.map(|ms| (ms * 1000.0).round() as u64);

    let recv_counters = [
        (
            crate::transfer::http_client::MANIFEST_CHUNKS_HEADER,
            manifest_chunks.to_string(),
        ),
        (
            crate::transfer::http_client::MANIFEST_LOOKUP_P50_US_HEADER,
            microseconds(lookups.p50_ms).unwrap_or(0).to_string(),
        ),
        (
            crate::transfer::http_client::MANIFEST_LOOKUP_P95_US_HEADER,
            microseconds(lookups.p95_ms).unwrap_or(0).to_string(),
        ),
        (
            crate::transfer::http_client::MANIFEST_MEMORY_HEADER,
            manifest_memory.to_string(),
        ),
        (
            crate::transfer::http_client::COMPACTION_MS_HEADER,
            (compaction.total_ns.load(Ordering::Relaxed) / 1_000_000).to_string(),
        ),
        (
            crate::transfer::http_client::COMPACTION_UNDER_LOCK_MS_HEADER,
            (compaction.under_lock_ns.load(Ordering::Relaxed) / 1_000_000).to_string(),
        ),
        (
            crate::transfer::http_client::JOURNAL_FLUSHES_HEADER,
            journal_flushes.to_string(),
        ),
        (
            crate::transfer::http_client::JOURNAL_ENTRIES_HEADER,
            journal_entries.to_string(),
        ),
        (
            crate::transfer::http_client::INFLIGHT_HEADER,
            state
                .chunk_inflight_counter(transfer)
                .load(Ordering::Relaxed)
                .to_string(),
        ),
        (
            crate::transfer::http_client::JOURNAL_PENDING_HEADER,
            state.journal_pending(transfer).await.to_string(),
        ),
        (
            crate::transfer::http_client::PART_FILES_HEADER,
            u32::try_from(download.received_chunks.load(Ordering::Relaxed))
                .unwrap_or(u32::MAX)
                .to_string(),
        ),
        (
            crate::transfer::http_client::INCOMING_BYTES_HEADER,
            download.received_bytes.load(Ordering::Relaxed).to_string(),
        ),
        (
            crate::transfer::http_client::COMPACTIONS_HEADER,
            compaction.count.load(Ordering::Relaxed).to_string(),
        ),
    ];

    for (name, value) in recv_counters {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response_headers.insert(HeaderName::from_static(name), value);
        }
    }

    for (name, elapsed) in [
        (
            crate::transfer::http_client::LOCK_WAIT_MS_HEADER,
            sink_timings.lock_wait,
        ),
        (
            crate::transfer::http_client::PART_WRITE_MS_HEADER,
            sink_timings.part_write,
        ),
        (
            crate::transfer::http_client::JOURNAL_MS_HEADER,
            sink_timings.journal,
        ),
        (
            crate::transfer::http_client::ACCEPT_MS_HEADER,
            sink_timings.accepted_for,
        ),
    ] {
        let millis = elapsed.as_millis().min(u32::MAX as u128);

        if let Ok(value) = HeaderValue::from_str(&millis.to_string()) {
            response_headers.insert(HeaderName::from_static(name), value);
        }
    }

    response_headers
}

pub async fn get_public_key(
    State(state): State<ReceiverState>,
    _auth: AuthorizedTransfer,
) -> TransferResult<(HeaderMap, Json<PublicKeyResponse>)> {
    let public_key = state.host.device_public_key().map_err(|e| {
        tracing::error!(
            error = %e,
            "failed to load device public key"
        );

        TransferError::Internal(e)
    })?;

    tracing::info!("device public key requested");

    /*
     * Advertise the chunk encodings this receiver can decode, and the largest
     * chunk body it will accept. The sender compresses and plans its chunk size
     * only from these headers, so a sender pointed at an older receiver — or the
     * frozen fixture — continues to send identity chunks at the legacy size.
     * Response headers do not change the frozen body shape.
     */
    let mut advertised = HeaderMap::new();

    advertised.insert(
        HeaderName::from_static(compression::NEGOTIATION_HEADER),
        HeaderValue::from_static(compression::ZSTD_NAME),
    );

    advertised.insert(
        HeaderName::from_static(MAX_CHUNK_BYTES_HEADER),
        HeaderValue::from_str(&MAX_CHUNK_SIZE.to_string())
            .expect("a decimal number is a valid header value"),
    );

    Ok((advertised, Json(PublicKeyResponse { public_key })))
}

/// The bytes and chunks a recovered manifest is worth as progress.
///
/// An entry counts only when the bytes on disk still match it — the same
/// four-part test [`manifest::verified_completion`] applies — so a manifest that
/// outlived the `.part` files it describes, or whose bytes were changed
/// underneath it, contributes nothing and the transfer opens at the progress it
/// can actually produce. That check reads every chunk back, which is the same
/// cost the resume report pays; it happens once per session, not per chunk.
///
/// Split out from the handler so it can be tested without a running app.
pub async fn recovered_progress(record: &manifest::Manifest, transfer_dir: &Path) -> (u64, u64) {
    let completion = manifest::verified_completion(record, transfer_dir).await;

    let mut bytes = 0u64;
    let mut chunks = 0u64;

    for file in &completion {
        for chunk in &file.chunks {
            bytes += chunk.chunk_length;
            chunks += 1;
        }
    }

    (bytes, chunks)
}

/// What assembling one file came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Assembly {
    /// The file was assembled, checked against the sender's digests when it
    /// described any, and moved into place.
    Published,

    /// The assembled file is not the one the sender described. The chunks that
    /// are wrong or missing have been dropped from the manifest and from disk,
    /// and that verdict has been written down, so the sender's next resume sends
    /// them again. Nothing was published.
    Rejected { chunks: Vec<u64> },
}

/// Assemble one file, check it against what the sender said it would be, and
/// publish it only if it is.
///
/// Split out from the chunk handler so the decision can be exercised without a
/// running app: it needs only the manifest, the transfer's directory, and where
/// the file is to end up.
///
/// A rejection is a *durable* verdict. The chunks behind it are forgotten and
/// the manifest is written before the caller is told, so that whatever the
/// sender does next — resume, retry this chunk, or ask what is held — it is told
/// the truth about a file that could not be assembled. A rejected file is never
/// renamed into place: a transfer that fails verification must not leave its
/// output looking finished.
pub async fn assemble_and_publish(
    record: &mut manifest::Manifest,
    transfer_dir: &Path,
    file_id: &str,
    total: u64,
    destination: &Path,
) -> TransferResult<Assembly> {
    let parts = transfer_dir.join(file_id);
    let assembly = manifest::assembly_path(&parts);

    let expected = record
        .expected
        .as_ref()
        .and_then(|expected| expected.file(file_id))
        .cloned();

    let digest = expected.as_ref().map(|file| file.sha256.as_str());

    /*
     * A file received at its offsets has no parts to assemble: the assembly file
     * is the output, and publishing it is only the whole-file check and the move.
     * Everything else still concatenates its `.part` files.
     */
    let direct = record.file_uses_assembly(file_id);

    let merged = if direct {
        merger::publish(&assembly, destination, digest).await
    } else {
        merger::merge(&parts, destination, total, digest).await
    };

    match merged {
        Ok(()) => Ok(Assembly::Published),

        Err(TransferError::IntegrityMismatch {
            expected: wanted,
            actual,
            ..
        }) => {
            tracing::error!(
                file_id,
                expected = %wanted,
                actual = %actual,
                "the assembled file is not the one the sender described"
            );

            let chunks = if direct {
                manifest::discard_untrusted_direct(
                    record,
                    &assembly,
                    file_id,
                    total,
                    expected.as_ref(),
                )
                .await
            } else {
                manifest::discard_untrusted(record, &parts, file_id, total, expected.as_ref()).await
            };

            manifest::store(transfer_dir, record)
                .await
                .map_err(TransferError::Io)?;

            Ok(Assembly::Rejected { chunks })
        }

        Err(error) => Err(error),
    }
}

/// Build the resume report for a transfer, or the error that says there is
/// nothing to report on.
///
/// Split out from the handler so it can be tested without a running app: it
/// needs only the transfer's identity, whether a session is live, and the
/// directory its manifest would live in.
///
/// A transfer is known when a session is live **or** a manifest survived a
/// restart. The second case is the reason this exists — after a restart nothing
/// is in memory, and the manifest on disk is the only thing that remembers what
/// was received.
async fn resume_state(
    transfer_id: &str,
    is_live: bool,
    transfer_dir: &Path,
) -> TransferResult<TransferResumeResponse> {
    let manifest_exists = fs::metadata(manifest::manifest_path(transfer_dir))
        .await
        .is_ok()
        || fs::metadata(manifest::journal_path(transfer_dir))
            .await
            .is_ok();

    if !is_live && !manifest_exists {
        return Err(TransferError::NotFound(format!(
            "unknown transfer {transfer_id}"
        )));
    }

    /*
     * An unreadable manifest reports nothing rather than failing the request.
     * The transfer demonstrably existed, and "I hold nothing" is both true and
     * the safe answer: the sender offers every chunk again.
     */
    let record = manifest::load_or_default(transfer_dir, transfer_id).await;

    let files = manifest::verified_completion(&record, transfer_dir)
        .await
        .into_iter()
        .map(|file| FileResumeState {
            file_id: file.file_id,
            chunks: file
                .chunks
                .into_iter()
                .map(|chunk| ChunkResumeState {
                    chunk_index: chunk.chunk_index,
                    chunk_length: chunk.chunk_length,
                    chunk_hash: chunk.chunk_hash,
                })
                .collect(),
        })
        .collect();

    Ok(TransferResumeResponse {
        transfer_id: transfer_id.to_string(),
        files,
    })
}

/// The sender's sent-chunk manifest, posted for the receiver to check.
///
/// Advisory only: the receiver never skips or trusts anything because of it. It
/// compares the list with what its own manifest verifies on disk and logs the
/// difference, which is how a lost or unacknowledged chunk becomes visible.
#[derive(Debug, Deserialize)]
pub struct ResumeManifestRequest {
    pub transfer_id: String,
    #[serde(default)]
    pub sent: Vec<SentChunk>,
}

/// One chunk the sender recorded as acknowledged.
#[derive(Debug, Deserialize)]
pub struct SentChunk {
    pub file_id: String,
    pub chunk_index: u64,
}

/// `POST /transfer/resume` — the sender says what it sent; the receiver answers
/// with what it actually holds.
///
/// The response is exactly what `GET /transfer/status` returns, so the sender
/// runs the same hash verification on it. What the manifest adds is a check at
/// the receiver: chunks the sender counted that this device cannot verify are
/// reported, because those are the bytes that would otherwise be skipped by a
/// sender trusting its own record.
pub async fn resume_with_manifest(
    State(state): State<ReceiverState>,
    _auth: AuthorizedTransfer,
    Json(request): Json<ResumeManifestRequest>,
) -> TransferResult<Json<TransferResumeResponse>> {
    let transfer = request.transfer_id;
    let is_live = state.downloads.read().await.contains_key(&transfer);

    let report = resume_state(&transfer, is_live, &state.transfer_dir(&transfer)).await?;

    let held: HashSet<(String, u64)> = report
        .files
        .iter()
        .flat_map(|file| {
            file.chunks
                .iter()
                .map(|chunk| (file.file_id.clone(), chunk.chunk_index))
        })
        .collect();

    let not_held = request
        .sent
        .iter()
        .filter(|chunk| !held.contains(&(chunk.file_id.clone(), chunk.chunk_index)))
        .count();

    if not_held > 0 {
        tracing::warn!(
            transfer_id = %transfer,
            sender_claims = request.sent.len(),
            verified = held.len(),
            not_held_by_receiver = not_held,
            "sender recorded chunks this receiver cannot verify; they will be sent again"
        );
    } else {
        tracing::info!(
            transfer_id = %transfer,
            sender_claims = request.sent.len(),
            verified = held.len(),
            "sender resume manifest matches what this receiver holds"
        );
    }

    Ok(Json(report))
}

/// Report which chunks of a transfer the receiver already holds.
///
/// The sender calls this before re-offering a transfer it has partly sent, so
/// that resuming costs the chunks still missing rather than the whole file. The
/// answer is derived from the persisted manifest, checked against the bytes on
/// disk, and contains no chunk data.
pub async fn transfer_status(
    State(state): State<ReceiverState>,
    auth: AuthorizedTransfer,
) -> TransferResult<Json<TransferResumeResponse>> {
    let transfer = auth.transfer_id()?;

    let is_live = state.downloads.read().await.contains_key(&transfer);

    let report = resume_state(&transfer, is_live, &state.transfer_dir(&transfer)).await;

    match &report {
        Ok(response) => tracing::info!(
            transfer_id = %transfer,
            files = response.files.len(),
            "reported transfer resume state"
        ),

        Err(error) => tracing::warn!(
            transfer_id = %transfer,
            %error,
            "transfer resume state not available"
        ),
    }

    report.map(Json)
}

/// `POST /transfer/cancel` — stop a transfer and remove everything it holds.
///
/// The receiver's half of a cancellation. The sender has already stopped, and
/// this is it saying so, because the receiver is the party holding the bytes:
/// the `.part` files, the manifest, and the in-memory session, key and manifest
/// entry all go. Removing the directory is what makes the cancellation survive a
/// restart — the receiver's knowledge of a transfer it was in the middle of
/// comes from that directory, so a transfer whose directory is gone is not one
/// it can be talked into resuming.
///
/// A new path rather than a change to the three `/transfer/*` endpoints the
/// protocol freezes (ADR-0010 §1). A receiver that predates it answers `404`,
/// which the sender reads as "could not tell it" and moves on — see
/// [`crate::transfer::http_client::HttpClient::cancel_transfer`].
pub async fn cancel_transfer(
    State(state): State<ReceiverState>,
    auth: AuthorizedTransfer,
) -> TransferResult<StatusCode> {
    let transfer = auth.transfer_id()?;

    match state
        .cancel_download(&transfer, "cancelled by the sender")
        .await
    {
        Ok(true) => Ok(StatusCode::OK),

        Ok(false) => Err(TransferError::NotFound(format!(
            "no transfer {transfer} to cancel"
        ))),

        // Logged and reported, never fatal: a directory that cannot be removed
        // is left to the sweep rather than taking the receiver down.
        Err(error) => {
            tracing::error!(
                transfer_id = %transfer,
                %error,
                "could not remove a cancelled transfer's data"
            );

            Err(TransferError::Internal(format!(
                "cancel cleanup failed: {error}"
            )))
        }
    }
}

/// Remove the transfers nobody has come back for, and forget them.
///
/// Takes the receiver's maps rather than the whole [`ReceiverState`] so that
/// what it does to them can be exercised without a running app — see the tests.
///
/// Forgetting is not tidiness. The manifest cache is what the receiver answers a
/// sender's resume query from, so a cached manifest for a directory that has
/// been swept would have it claim chunks it no longer holds, and the sender
/// would send nothing and wait for a file that can never be assembled.
async fn sweep_abandoned(
    root: &Path,
    active: &HashSet<String>,
    ttl: Duration,
    now: SystemTime,
    manifests: &tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<manifest::Manifest>>>>,
    keys: &tokio::sync::RwLock<HashMap<String, [u8; 32]>>,
) -> Vec<String> {
    let removed = cleanup::sweep(root, ttl, active, now).await;

    if !removed.is_empty() {
        let mut manifests = manifests.lock().await;
        let mut keys = keys.write().await;

        for id in &removed {
            manifests.remove(id);
            keys.remove(id);
        }
    }

    removed
}

/// Sweep for abandoned transfers, for as long as the receiver runs.
///
/// Runs once at startup and then on [`cleanup::SWEEP_INTERVAL`]. Nothing here is
/// fatal: a sweep that fails logs and waits for the next one, because the
/// alternative is a receiver that stops accepting transfers over a directory it
/// could not delete.
pub async fn run_cleanup(state: ReceiverState, ttl: Duration, interval: Duration) {
    loop {
        /*
         * A completed transfer keeps its download state until the next pass, so
         * that a chunk still in flight when the file published is acknowledged
         * rather than answered with "no such transfer". Once the transfer's
         * directory is gone there is nothing left to answer for, so the state
         * goes with it — bounded by one sweep interval.
         */
        {
            let finished: Vec<String> = {
                let downloads = state.downloads.read().await;

                downloads
                    .iter()
                    .filter(|(_, download)| {
                        matches!(
                            *download.status.lock().expect("download status poisoned"),
                            TransferStatus::Completed
                                | TransferStatus::Failed
                                | TransferStatus::Cancelled
                        )
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            };

            if !finished.is_empty() {
                let mut downloads = state.downloads.write().await;

                for id in finished {
                    downloads.remove(&id);
                }
            }
        }

        let active: HashSet<String> = state.downloads.read().await.keys().cloned().collect();

        let removed = sweep_abandoned(
            &state.staging_root,
            &active,
            ttl,
            SystemTime::now(),
            &state.manifests,
            &state.keys,
        )
        .await;

        if !removed.is_empty() {
            tracing::info!(transfers = ?removed, "removed transfers nobody came back for");

            // Stop their journal batchers too, or every swept transfer would
            // leave a task behind for the life of the process.
            for id in &removed {
                state.forget_transfer(id).await;
                state.clear_interrupted(id).await;
            }
        }

        tokio::time::sleep(interval).await;
    }
}

/// The resume handshake's decisions, checked without a running app.
///
/// `resume_state` is deliberately separate from the handler so that the parts
/// that matter — what counts as a known transfer, and what is reported once it
/// is — can be exercised directly. The handler above it only reads the request
/// headers and the live-session map.
#[cfg(test)]
#[path = "writer_tests.rs"]
mod writer_tests;
