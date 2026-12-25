use crate::models::chunk::ChunkJob;
use crate::services::local_transfer_file_service::LocalTransferFileService;
use crate::transfer::http_client::SessionStart;
use crate::transfer::integrity;
use crate::transfer::network_report;
use crate::transfer::persist::{PersistedTransfer, TransferStore};
use crate::transfer::report;
use crate::transfer::report_store::ReportStore;
use crate::transfer::resume;
use crate::transfer::session::{FailoverV1Session, LegacyV1Session, OpenRequest, ProtocolSession};
use crate::transfer::state_persister::StatePersister;
use crate::transfer::transport_manifest::TransportManifest;
use crate::{
    models::transfer::{TransferMetadata, TransferStatus, TransferStatusResponse},
    transfer::{
        chunker, constants,
        errors::{Result, TransferError},
        progress, scanner, scheduler,
        state::{lock_or_recover, TransferCredentials, UploadState},
    },
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::atomic::Ordering,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use vilsend_core::{DomainEvent, EventSink};

/// Milliseconds since `origin`, for the startup timeline every log line shares.
fn since_ms(origin: Instant) -> u64 {
    origin.elapsed().as_millis() as u64
}

/// How long a cancellation waits for the receiver to acknowledge it.
///
/// Telling the receiver is best-effort: it is worth a moment, because it is what
/// frees the receiver's disk now rather than at the next sweep, and it is not
/// worth waiting on a peer that is gone.
const RECEIVER_NOTICE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the sender hashes its files and describes them to the receiver.
///
/// With this off, no digest pass runs and the receiver checks nothing about the
/// assembled file. The per-chunk records the receiver writes for a resume are
/// untouched — those are how a transfer knows what not to send again.
///
/// shortcut: integrity disabled, re-enable by setting this to `true`.
pub(crate) const DESCRIBE_DIGESTS: bool = false;

#[derive(Debug)]
pub enum TransferEvent {
    Completed(String, u64),
    Failed(String, String),
    /// The transfer stopped without finishing — the connection or the peer
    /// went away — and can be resumed. The reason is for the backend's log.
    Interrupted(String, String),
}

#[derive(Clone)]
pub struct UploadManager {
    transfers: Arc<Mutex<HashMap<String, Arc<UploadState>>>>,
    /// The shell's [`EventSink`]. Replaces the `AppHandle` this struct used to
    /// hold: emitting progress was the only thing the handle was for.
    events: Arc<dyn EventSink>,
    upload_root: PathBuf,
    local_files: Arc<LocalTransferFileService>,
    transfer_events: tokio::sync::mpsc::UnboundedSender<TransferEvent>,
    /// Where transfers outlive the process. See `transfer::persist`.
    store: Arc<TransferStore>,
    /// Every write of durable transfer state.
    persister: StatePersister,
    /// The network and performance reports, which are history rather than state.
    reports: ReportStore,
}
impl UploadManager {
    pub fn new(
        events: Arc<dyn EventSink>,
        upload_root: PathBuf,
        local_files: Arc<LocalTransferFileService>,
        transfer_events: tokio::sync::mpsc::UnboundedSender<TransferEvent>,
        store: Arc<TransferStore>,
    ) -> Self {
        let persister = StatePersister::new(Arc::clone(&store));
        let reports = ReportStore::new(&store);

        Self {
            transfers: Arc::new(Mutex::new(HashMap::new())),
            events,
            upload_root,
            local_files,
            transfer_events,
            store,
            persister,
            reports,
        }
    }

    /// Rebuild the transfers a previous run left behind.
    ///
    /// Called during initialization. Nothing is sent: a restored transfer is
    /// put back in the map, paused, with the chunks the receiver had already
    /// acknowledged, so that `status` can describe it and a later step can
    /// decide what to do about it. Resuming is deliberately not this function's
    /// job.
    ///
    /// Returns how many transfers were restored.
    ///
    /// Idempotent: a transfer already in the map is left alone, so calling this
    /// after a restore, or while a transfer is running, cannot clobber live
    /// state with what was on disk.
    pub async fn restore_persisted(&self) -> usize {
        let mut restored = 0;

        for record in self.store.load_all().await {
            /*
             * Read the digest plan before taking the transfer map's lock: it is
             * an async read, and a `std::sync::Mutex` must never be held across
             * an await. It is also optional — a transfer that never had one, or
             * whose plan file was removed, is restored without it and plans
             * again when it is first resumed.
             */
            let expected = self.store.load_plan(&record.transfer_id).await;

            let status = record.resumable_status();

            /*
             * The journal is newer than the checkpoint: a crash between two
             * whole-file checkpoints leaves the acknowledged chunks the journal
             * recorded still counted, so a restored transfer reports — and
             * resumes from — the progress the previous run actually made.
             */
            let journaled = self.store.load_sent(&record.transfer_id).await;

            let state = Arc::new(restored_state(&record, expected));

            if !journaled.is_empty() {
                let mut chunks: HashSet<(String, u64)> = state
                    .completed_chunks()
                    .into_iter()
                    .map(|chunk| (chunk.file_id, chunk.chunk_index))
                    .collect();

                chunks.extend(
                    journaled
                        .into_iter()
                        .map(|chunk| (chunk.file_id, chunk.chunk_index)),
                );

                state.set_completed(chunks);
            }

            {
                let mut transfers = lock_or_recover(&self.transfers, "transfers");

                if transfers.contains_key(&record.transfer_id) {
                    continue;
                }

                tracing::info!(
                    transfer_id = %record.transfer_id,
                    completed_chunks = record.completed_chunks.len(),
                    total_chunks = record.total_chunks,
                    ?status,
                    "restored a persisted transfer"
                );

                transfers.insert(record.transfer_id.clone(), Arc::clone(&state));
            }

            /*
             * A transfer that reached a terminal state before the process ended
             * may have died between that transition and writing its report. If
             * the report is missing, write what the record still knows and say
             * plainly that the timings were lost — a wrong report is worse than
             * an incomplete one.
             */
            if matches!(
                status,
                TransferStatus::Completed
                    | TransferStatus::Failed
                    | TransferStatus::Interrupted
                    | TransferStatus::Cancelled
            ) {
                self.reports.recover_report(&state).await;
            }

            restored += 1;
        }

        restored
    }

    /// The transfer registry, for the path that registers a new transfer.
    ///
    /// A poisoned registry is refused here rather than recovered: `start` is
    /// the only path that establishes new live state, and a panic in the last
    /// registry write means this path cannot vouch for the state it would build
    /// on. The caller gets an error it can show; transfers already registered
    /// stay readable through [`Self::get`], which does recover.
    fn transfers_for_start(
        &self,
    ) -> std::result::Result<MutexGuard<'_, HashMap<String, Arc<UploadState>>>, TransferError> {
        self.transfers.lock().map_err(|_| {
            tracing::error!(
                target: "transfer",
                "refusing to start a transfer: the transfer registry was poisoned"
            );

            TransferError::Internal(
                "transfer registry is poisoned; restart the application before starting another transfer"
                    .into(),
            )
        })
    }

    pub async fn start(&self, metadata: TransferMetadata) -> Result<TransferStatusResponse> {
        if metadata.transfer_id.trim().is_empty() || metadata.endpoint.trim().is_empty()
        // || metadata.file_paths.is_empty()
        {
            return Err(TransferError::Invalid(
                "transferId, endpoint, and filePaths are required".into(),
            ));
        }
        if self
            .transfers_for_start()?
            .contains_key(&metadata.transfer_id)
        {
            return Err(TransferError::Invalid("transfer already active".into()));
        }

        // A reused id may name a transfer that recently finished; its tombstone
        // must not stop this run's checkpoints.
        self.persister.clear_finished(&metadata.transfer_id);

        // A new attempt starts with an empty sent journal, whatever a previous
        // attempt under the same id left behind.
        if let Err(error) = self.store.remove_sent(&metadata.transfer_id).await {
            tracing::warn!(
                transfer_id = %metadata.transfer_id,
                %error,
                "could not clear a leftover sent journal"
            );
        }
        /*
         * The phases below are timed individually. Starting a transfer of any
         * size spends its time in two places — walking the files and hashing
         * every byte — and neither emits a progress event, so these lines are
         * what makes "why has it not started yet?" answerable from the log.
         */
        let startup_started = Instant::now();

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            startup_ms = 0u64,
            "startup: transfer start requested"
        );

        // let files = scanner::scan(&metadata.file_paths).await?;
        let local_files = self
            .local_files
            .get_by_transfer_id(&metadata.transfer_id)
            .await
            .map_err(|e| {
                TransferError::Invalid(format!("failed loading local transfer files: {}", e))
            })?;

        if local_files.is_empty() {
            return Err(TransferError::Invalid(
                "no local files found for transfer".into(),
            ));
        }

        let paths = local_files
            .iter()
            .map(|f| f.file_path.clone())
            .collect::<Vec<_>>();

        let scan_started = Instant::now();
        let files = scanner::scan(&paths).await?;

        if files.is_empty() {
            return Err(TransferError::Invalid(
                "no files found in the selected folder".into(),
            ));
        }

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            files = files.len(),
            elapsed_ms = scan_started.elapsed().as_millis() as u64,
            startup_ms = since_ms(startup_started),
            "startup phase: files scanned"
        );

        /*
         * The wire this transfer will run on, behind the session seam. Building
         * it here rather than reaching for an `HttpClient` at each call site is
         * what leaves room for a second session type later — a failover replaces
         * this value, and nothing downstream changes.
         *
         * Best route first. The dispatcher keeps the tunnel endpoint when a
         * direct path won the selection, so a direct path that dies mid-transfer
         * moves the session to the tunnel instead of failing the transfer.
         */
        let mut routes = vec![metadata.endpoint.clone()];
        routes.extend(metadata.fallback_endpoint.clone());

        let session = FailoverV1Session::new(
            routes,
            metadata.auth_token.clone(),
            metadata.sender_auth_token.clone(),
        );

        /*
         * What the receiver will accept, asked before anything is planned.
         *
         * Chunk size is baked into the jobs and into the digests the receiver is
         * later checked against, so it cannot be revised after the handshake.
         * Asking first is also what keeps this sender compatible: an installed
         * receiver advertises nothing and gets the legacy 4 MiB chunks its 10 MiB
         * body limit accepts, instead of 16 MiB chunks it would refuse with 413.
         */
        let capabilities_started = Instant::now();

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            startup_ms = since_ms(startup_started),
            "startup: capabilities request initiated"
        );

        let capabilities = session.capabilities().await?;

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            max_chunk_bytes = capabilities.max_chunk_bytes,
            elapsed_ms = capabilities_started.elapsed().as_millis() as u64,
            startup_ms = since_ms(startup_started),
            "startup: capabilities response received"
        );

        let total_bytes = files.iter().map(|f| f.size).sum();

        /*
         * A backend may name a size, but never one above this build's cap: the
         * cap is what keeps a stalled chunk cheap to retry. Otherwise the size
         * follows the transfer's own size, within the same 256 KiB–1 MiB band.
         */
        let requested_chunk_size = metadata
            .chunk_size
            .unwrap_or_else(|| chunker::chunk_size_for(total_bytes))
            .clamp(1, constants::MAX_PLANNED_CHUNK_SIZE);

        /*
         * Clamp to what the receiver accepts, and to what this build's body
         * limit and frame cap are derived from. Reporting the clamp is what turns
         * a silent `413` on every chunk into one line in the log at plan time.
         */
        let chunk_size = requested_chunk_size
            .min(capabilities.max_chunk_bytes)
            .min(constants::MAX_CHUNK_SIZE);

        if chunk_size != requested_chunk_size {
            tracing::warn!(
                transfer_id = %metadata.transfer_id,
                requested_chunk_size,
                receiver_max = capabilities.max_chunk_bytes,
                chunk_size,
                "chunk size exceeds what this receiver accepts; clamping it"
            );
        }

        let jobs = chunker::jobs(&metadata.transfer_id, &files, chunk_size);

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            chunks = jobs.len(),
            startup_ms = since_ms(startup_started),
            "startup: chunk jobs generated"
        );

        /*
         * The handshake comes before the digests, not after them.
         *
         * It used to wait for a pass that read every byte of the transfer, which
         * for a large file is the whole of "nothing is happening yet". The
         * digests are not needed to open a session; they are needed before a
         * file can be assembled and checked, which is why only each file's final
         * chunk waits for them (see `scheduler::PlanGate`).
         *
         * The description is optional on the wire: a receiver that never hears
         * it checks nothing, exactly as it did before this build.
         */
        /*
         * Everything up to here is initialization: loading the file list,
         * scanning it, and asking the receiver what it accepts. The handshake
         * is timed on its own, below.
         */
        let initialization_seconds = startup_started.elapsed().as_secs_f64();

        let handshake_started = Instant::now();

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            startup_ms = since_ms(startup_started),
            "startup: handshake request initiated"
        );

        let opened = session
            .open(OpenRequest {
                transfer_id: &metadata.transfer_id,
                file_size: total_bytes,
                expected: None,
                existing_key: None,
            })
            .await?;

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            start = ?opened.start,
            elapsed_ms = handshake_started.elapsed().as_millis() as u64,
            startup_ms = since_ms(startup_started),
            "startup: handshake response received"
        );

        let handshake_seconds = handshake_started.elapsed().as_secs_f64();

        let transfer_key = opened.transfer_key;

        tracing::info!(
            transfer_key_hash=%crate::transfer::hash::hex(&transfer_key),
            "sender transfer key fingerprint"
        );

        let concurrency = metadata
            .concurrency
            .unwrap_or(constants::DEFAULT_CONCURRENCY);

        /*
         * The paths the backend's `START_TRANSFER` named. A malformed manifest
         * costs the report its LAN/P2P detail, never the transfer — the
         * dispatcher has already fallen back to the tunnel in that case.
         */
        let manifest = metadata
            .transport_manifest
            .as_ref()
            .and_then(|value| serde_json::from_value::<TransportManifest>(value.clone()).ok());
        let network = network_report::NetworkReport::new(
            report::Role::Sender,
            &metadata.transfer_id,
            network_report::paths(manifest.as_ref(), Some(metadata.endpoint.as_str())),
            metadata.transport.clone(),
        );

        let state = Arc::new(UploadState {
            transfer_id: metadata.transfer_id.clone(),
            credentials: Mutex::new(TransferCredentials {
                transfer_key,
                auth_token: metadata.auth_token.clone(),
            }),
            sender_auth_token: Mutex::new(metadata.sender_auth_token.clone()),
            endpoint: metadata.endpoint.clone(),
            network_type: metadata.network_type.clone(),
            files,
            chunk_size,
            concurrency,
            total_bytes,
            uploaded_bytes: 0.into(),
            total_chunks: jobs.len() as u64,
            uploaded_chunks: 0.into(),
            paused: false.into(),
            cancelled: false.into(),
            retry_count: 0.into(),
            max_retries: metadata
                .max_retries
                .unwrap_or(constants::DEFAULT_MAX_RETRIES),
            status: Mutex::new(TransferStatus::Queued),
            started_at: std::time::Instant::now(),
            startup_started,
            completed: Mutex::new(std::collections::HashSet::new()),
            running: false.into(),
            resume_lock: tokio::sync::Mutex::new(()),
            // Worked out in the background, while the transfer runs.
            expected: Mutex::new(None),
            plan_stamps: Mutex::new(std::collections::HashMap::new()),
            report: report::Telemetry::new(report::Role::Sender),
            phases: Mutex::new(report::PhaseTimings {
                initialization_seconds: Some(initialization_seconds),
                handshake_seconds: Some(handshake_seconds),
                ..report::PhaseTimings::default()
            }),
            network_report: Mutex::new(network),
        });

        state.report.set_transport(
            metadata.transport.clone(),
            metadata.transport_manifest.clone(),
        );

        let response = state.snapshot();
        self.transfers_for_start()?
            .insert(metadata.transfer_id.clone(), state.clone());

        /*
         * Persist before any chunk moves. The secrets are written now so that a
         * crash during the first chunk still leaves a transfer that can be
         * described and continued; the plan is written once it exists.
         */
        let persistence_started = Instant::now();

        self.persister.save_secrets(&state);
        self.persister.save(&state).await;
        self.reports.write_network_report(&state).await;

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            elapsed_ms = persistence_started.elapsed().as_millis() as u64,
            startup_ms = since_ms(startup_started),
            "startup: transfer state persisted"
        );

        let gate = Arc::new(scheduler::PlanGate::default());
        let session: Arc<dyn ProtocolSession> = Arc::new(session);

        if DESCRIBE_DIGESTS {
            self.spawn_scheduler(
                state.clone(),
                jobs,
                Arc::clone(&session),
                Some(gate.clone()),
            );
            self.plan_in_background(state, session, gate);
        } else {
            self.spawn_scheduler(state, jobs, session, None);
        }

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            startup_ms = since_ms(startup_started),
            "startup: scheduler spawned"
        );

        tracing::info!(
            transfer_id = %metadata.transfer_id,
            total_bytes,
            elapsed_ms = startup_started.elapsed().as_millis() as u64,
            "transfer started"
        );

        Ok(response)
    }

    /// Work out the digests while the transfer is already sending, then describe
    /// them to the receiver and release the chunks that were waiting for them.
    ///
    /// The hashing is the expensive part of starting a large transfer, and it
    /// does not have to happen before the bytes move: the chunks stream, and
    /// only each file's last one is held back. A plan that cannot be worked out
    /// fails the gate, so no file is ever completed unchecked.
    fn plan_in_background(
        &self,
        state: Arc<UploadState>,
        session: Arc<dyn ProtocolSession>,
        gate: Arc<scheduler::PlanGate>,
    ) {
        let manager = self.clone();

        tokio::spawn(async move {
            let files = state.files.clone();
            let chunk_size = state.chunk_size;

            let expected =
                match integrity::plan_with_progress(&state.transfer_id, &files, chunk_size, None)
                    .await
                {
                    Ok(expected) => expected,

                    Err(error) => {
                        tracing::error!(
                            transfer_id = %state.transfer_id,
                            %error,
                            "could not plan the transfer's digests; no file may complete"
                        );

                        gate.fail();

                        return;
                    }
                };

            tracing::info!(
                transfer_id = %state.transfer_id,
                "digest plan complete"
            );

            /*
             * Kept even if the receiver cannot be told, so a resume does not
             * have to read every file again. Written before the delivery so a
             * crash between the two leaves a plan, not nothing.
             */
            state.set_expected(expected.clone());

            if state.cancelled.load(Ordering::Relaxed) {
                return;
            }

            manager
                .persister
                .save_plan(&state.transfer_id, &expected)
                .await;

            /*
             * The handshake again, this time carrying the digests. A receiver
             * that still has the transfer live answers `CONFLICT` and keeps its
             * key — nothing is re-established, only the description is updated.
             */
            match session
                .open(OpenRequest {
                    transfer_id: &state.transfer_id,
                    file_size: state.total_bytes,
                    expected: Some(&expected),
                    existing_key: Some(state.transfer_key()),
                })
                .await
            {
                Ok(opened) => {
                    /*
                     * `Established` means the receiver restarted while the plan
                     * was being worked out and built a fresh session and key
                     * from this handshake. Adopt its key; chunks already in
                     * flight under the old one are refused and retried.
                     */
                    if opened.start == SessionStart::Established
                        && opened.transfer_key != state.transfer_key()
                    {
                        let auth_token = state.auth_token();

                        state.set_credentials(TransferCredentials {
                            transfer_key: opened.transfer_key,
                            auth_token,
                        });

                        manager.persister.save_secrets(&state);
                    }

                    gate.release();
                }

                Err(error) => {
                    tracing::error!(
                        transfer_id = %state.transfer_id,
                        %error,
                        "could not describe the transfer's digests to the receiver"
                    );

                    gate.fail();
                }
            }
        });
    }

    /// Start the workers that send `jobs` for a transfer.
    ///
    /// Shared by `start` and by a resume, because the two differ only in which
    /// jobs they hand over: a resume's queue is what the receiver did not
    /// confirm, and everything downstream of the queue — the progress callback,
    /// the checkpointing, the terminal transitions — is the same.
    ///
    /// Exactly one scheduler may run per transfer at a time. `start` refuses a
    /// transfer id already in the map, and `resume` holds the transfer's
    /// [`UploadState::resume_lock`] while it decides, so two resumes cannot both
    /// find an idle transfer and start a run each.
    fn spawn_scheduler(
        &self,
        state: Arc<UploadState>,
        jobs: Vec<ChunkJob>,
        session: Arc<dyn ProtocolSession>,
        gate: Option<Arc<scheduler::PlanGate>>,
    ) {
        let manager = self.clone();
        let concurrency = state.concurrency;

        state.set_running(true);

        // The sender samples the time series; once per transfer even when a
        // resume spawns a second scheduler for the same state.
        state.report.start_timeseries();

        /*
         * Published before the workers exist rather than from inside the
         * spawned task, so the transfer reads as active from the moment its
         * caller is told the resume was accepted.
         */
        *state.status.lock().expect("status lock poisoned") = TransferStatus::Uploading;

        tokio::spawn(async move {
            let s = state.clone();
            let events = Arc::clone(&manager.events);
            let checkpointing = manager.clone();
            let on_success = Arc::new(move |job: &ChunkJob, retries: u32| {
                s.retry_count.fetch_add(retries, Ordering::Relaxed);
                // Recording the chunk is also what moves the progress counters:
                // one place, so the bytes reported are the bytes of the chunks
                // the set actually holds, and a chunk that arrives twice moves
                // nothing the second time.
                s.mark_completed(&job.file_id, job.index);
                // The journal records the exact progress; the checkpoint is the
                // cheaper whole-file snapshot taken on an interval.
                checkpointing
                    .persister
                    .journal(&s.transfer_id, &job.file_id, job.index);
                events.emit(DomainEvent::TransferProgress {
                    progress: progress::make(&s),
                });
                checkpointing
                    .persister
                    .checkpoint(&s, &checkpointing.reports);
            });
            let result =
                scheduler::run(jobs, concurrency, state.clone(), session, on_success, gate).await;

            if state.cancelled.load(Ordering::Relaxed) {
                state.set_running(false);
                return;
            }

            /*
             * A drained queue is not completion. `scheduler::run` returns `Ok`
             * when every job it was handed succeeded, and the queue is built
             * from the chunks that were still missing — so a transfer is only
             * finished when the acknowledged set covers the whole plan. Calling
             * one complete on a drained queue alone would let a transfer report
             * itself finished with chunks never sent, which is the one thing a
             * resume must never do.
             */
            let outcome = match result {
                Ok(()) if state.is_complete() => {
                    *state.status.lock().expect("status lock poisoned") = TransferStatus::Completed;
                    manager.events.emit(DomainEvent::TransferCompleted {
                        progress: progress::make(&state),
                    });

                    manager
                        .reports
                        .finalize_report(&state, TransferStatus::Completed, None, None, None, false)
                        .await;

                    TransferEvent::Completed(
                        state.transfer_id.clone(),
                        state.started_at.elapsed().as_secs(),
                    )
                }
                Ok(()) => {
                    manager
                        .fail_transfer(
                            &state,
                            "completion",
                            format!(
                                "the send queue drained with only {} of {} chunks acknowledged",
                                state.uploaded_chunks.load(Ordering::Relaxed),
                                state.planned_chunks()
                            ),
                        )
                        .await
                }
                Err(error) if error.interrupted => {
                    manager
                        .interrupt_transfer(&state, "upload", error.message)
                        .await
                }
                Err(error) => manager.fail_transfer(&state, "upload", error.message).await,
            };

            /*
             * The terminal status goes up before the running flag comes down. A
             * resume that arrives in between sees a finished transfer rather
             * than an idle-looking one that is about to be marked failed, so it
             * restarts the transfer instead of mistaking it for parked work.
             */
            state.set_running(false);

            manager.persister.save(&state).await;

            /*
             * A completed or failed transfer has no resume left to serve, so
             * its checkpoint — the record of which chunks went — its plan and
             * its secrets are removed together. An interrupted one keeps them:
             * that is exactly the record a resume reads.
             */
            if matches!(
                outcome,
                TransferEvent::Completed(..) | TransferEvent::Failed(..)
            ) {
                manager.persister.erase(&state.transfer_id).await;
            }

            let _ = manager.transfer_events.send(outcome);
        });
    }

    /// Move a transfer to `Failed` and report why.
    ///
    /// The last progress sample carries the failed status, so a frontend that
    /// only follows progress events sees the transfer stop where it stopped.
    async fn fail_transfer(
        &self,
        state: &Arc<UploadState>,
        stage: &str,
        error: String,
    ) -> TransferEvent {
        *state.status.lock().expect("status lock poisoned") = TransferStatus::Failed;
        tracing::error!(transfer_id=%state.transfer_id,error=%error,"transfer failed");
        self.events.emit(DomainEvent::TransferFailed {
            progress: progress::make(state),
        });

        self.reports
            .finalize_report(
                state,
                TransferStatus::Failed,
                None,
                Some(stage.to_owned()),
                Some(error.clone()),
                false,
            )
            .await;

        TransferEvent::Failed(state.transfer_id.clone(), error)
    }

    /// Move a transfer to `Interrupted` and report why.
    ///
    /// Used for a transfer that stopped mid-flight for reasons outside its own
    /// content — a dropped connection, an unreachable peer, a session that
    /// ended. The chunks already delivered are kept, so resuming sends only
    /// what is missing; marking it `Failed` would claim the transfer itself was
    /// wrong.
    async fn interrupt_transfer(
        &self,
        state: &Arc<UploadState>,
        stage: &str,
        error: String,
    ) -> TransferEvent {
        *state.status.lock().expect("status lock poisoned") = TransferStatus::Interrupted;
        tracing::warn!(transfer_id=%state.transfer_id,error=%error,"transfer interrupted");
        self.events.emit(DomainEvent::TransferInterrupted {
            progress: progress::make(state),
        });

        self.reports
            .finalize_report(
                state,
                TransferStatus::Interrupted,
                None,
                Some(stage.to_owned()),
                Some(error.clone()),
                false,
            )
            .await;

        TransferEvent::Interrupted(state.transfer_id.clone(), error)
    }

    /// Send the chunks a receiver is missing.
    ///
    /// The order here is the whole of chunk-level resume: ask the receiver what
    /// it holds, check every claim against the local plan and the local bytes,
    /// queue what is left, and start workers on that queue. Nothing is assumed
    /// about offsets — a chunk is either confirmed and skipped, or sent whole.
    ///
    /// Returns the response once the workers are running, so the caller sees the
    /// transfer as active immediately.
    async fn continue_transfer(&self, state: &Arc<UploadState>) -> Result<TransferStatusResponse> {
        let resume_started = Instant::now();
        let transfer_id = state.transfer_id.clone();

        /*
         * A transfer restored from disk carries no secrets in memory — they were
         * kept out of the state file on purpose — so the keychain is where the
         * credentials come from. A transfer already live has them in memory and
         * nothing in the keychain.
         */
        let remembered = self
            .store
            .load_secrets(&transfer_id)
            .map_err(TransferError::Invalid)?;

        let key = match remembered.as_ref().map(|secrets| secrets.transfer_key) {
            Some(key) if key != [0u8; 32] => key,
            _ => state.transfer_key(),
        };

        let token = match remembered
            .as_ref()
            .map(|secrets| secrets.auth_token.clone())
        {
            Some(token) if !token.is_empty() => token,
            _ => state.auth_token(),
        };

        if key == [0u8; 32] {
            return Err(TransferError::Invalid(format!(
                "transfer {transfer_id} cannot be resumed: its key is no longer stored"
            )));
        }

        /*
         * An empty token is not a lost credential. The control plane does not
         * put one on `START_TRANSFER`, so every transfer this app starts has an
         * empty token from the beginning; the receiver requires the
         * `Authorization` header to be present, not to carry a value. The key
         * is the only part a resume cannot do without.
         */

        // Adopt them, so everything downstream — the handshake, the workers —
        // sees the credentials this transfer will actually use.
        state.set_credentials(TransferCredentials {
            transfer_key: key,
            auth_token: token.clone(),
        });

        let jobs = chunker::jobs(&transfer_id, &state.files, state.chunk_size);

        if jobs.len() as u64 != state.total_chunks {
            tracing::warn!(
                transfer_id = %transfer_id,
                planned = state.total_chunks,
                rebuilt = jobs.len(),
                "the rebuilt job list does not match the planned chunk count"
            );
        }

        /*
         * The wire this resume will run on. A resume that reopens a session the
         * receiver still has keeps the key it already had — `reopen_session`
         * decides that — so the session is built from the credentials this
         * transfer is actually going to use, not from whatever the endpoint
         * field says.
         */
        let session = LegacyV1Session::to(state.endpoint.clone(), token.clone())
            .with_device_token(state.sender_auth_token());

        /*
         * What does the receiver already have? A receiver that has never heard
         * of this transfer, or that predates the endpoint, answers 404 and is
         * read as holding nothing — the safe interpretation, since it costs a
         * resend rather than a skip.
         */
        let status_started = Instant::now();

        // Tell the receiver what this sender recorded in its sent journal; it
        // answers with what it can verify, which is the authority either way.
        let report = session
            .resume_state_with(&transfer_id, &state.completed_chunks())
            .await?;

        tracing::info!(
            transfer_id = %transfer_id,
            elapsed_ms = status_started.elapsed().as_millis() as u64,
            "resume phase: receiver state read"
        );

        /*
         * Reuse the plan a previous run left when every file it described is
         * still the file on disk. This is the phase that used to read and hash
         * the whole transfer before every resume; with a current plan it costs
         * one `stat` per file.
         *
         * A plan that has fallen behind — a file edited, replaced or removed
         * since it was written — is not trusted at all. It is recomputed, file
         * by file, and still reuses the entries whose files are unchanged.
         */
        let plan_started = Instant::now();

        // The files with whichever stamps the current plan was made against.
        let files = state.files_with_stamps();

        let expected = if !DESCRIBE_DIGESTS {
            None
        } else {
            Some(match state.expected() {
                Some(expected)
                    if integrity::plan_is_current(
                        &transfer_id,
                        &expected,
                        &files,
                        state.chunk_size,
                    )
                    .await =>
                {
                    tracing::info!(
                        transfer_id = %transfer_id,
                        elapsed_ms = plan_started.elapsed().as_millis() as u64,
                        "resume phase: reused the persisted digest plan; no source file was re-read"
                    );

                    expected
                }

                previous => {
                    /*
                     * Stamp before hashing, not after: a stamp older than the bytes
                     * a plan describes only ever costs a re-hash on the next resume,
                     * whereas one newer than them would let a stale plan be reused.
                     */
                    let stamps = integrity::current_stamps(&files).await;

                    let expected = integrity::plan_reusing(
                        &transfer_id,
                        &files,
                        state.chunk_size,
                        previous.as_ref(),
                        // No progress report here: a resume's real progress is the
                        // receiver's acknowledged chunks, and reporting bytes read
                        // would overwrite that count with something smaller.
                        None,
                    )
                    .await?;

                    state.set_plan_stamps(stamps);
                    state.set_expected(expected.clone());
                    self.persister.save_plan(&transfer_id, &expected).await;

                    tracing::info!(
                        transfer_id = %transfer_id,
                        elapsed_ms = plan_started.elapsed().as_millis() as u64,
                        "resume phase: digest plan recomputed"
                    );

                    expected
                }
            })
        };

        /*
         * Re-establish the session before sending. A receiver that restarted has
         * forgotten the transfer and needs the handshake again; one that never
         * noticed our absence already has it live and answers `AlreadyActive`,
         * keeping the key it had — which is why the key this transfer was using
         * is handed in.
         */
        /*
         * A resume's own phases: everything before the handshake — loading the
         * credentials, asking what the receiver holds, validating the plan — is
         * initialization. The handshake is timed on its own, below.
         */
        {
            let mut phases = state.phases.lock().expect("phases lock poisoned");

            phases.initialization_seconds = Some(resume_started.elapsed().as_secs_f64());
        }

        let handshake_started = Instant::now();
        let opened = session
            .open(OpenRequest {
                transfer_id: &transfer_id,
                file_size: state.total_bytes,
                expected: expected.as_ref(),
                existing_key: Some(key),
            })
            .await?;

        {
            let mut phases = state.phases.lock().expect("phases lock poisoned");

            phases.handshake_seconds = Some(handshake_started.elapsed().as_secs_f64());
        }

        tracing::info!(
            transfer_id = %transfer_id,
            start = ?opened.start,
            elapsed_ms = handshake_started.elapsed().as_millis() as u64,
            "resume phase: handshake complete"
        );

        if opened.start == SessionStart::Established {
            // The receiver derived a fresh key from the ephemeral key just sent,
            // so the one in memory is no longer the one it will decrypt with.
            tracing::info!(
                transfer_id = %transfer_id,
                "receiver re-established the session; continuing with a fresh transfer key"
            );

            state.set_credentials(TransferCredentials {
                transfer_key: opened.transfer_key,
                auth_token: token.clone(),
            });

            self.persister.save_secrets(state);
        }

        /*
         * Which report to believe.
         *
         * v1 answers `resume_state` before the handshake and leaves
         * `opened.resume` empty; the v2 framed protocol carries the manifest in
         * the handshake, so its resume point only exists once the session is up.
         * Preferring `opened.resume` when it is present covers both without the
         * engine having to know which protocol it is holding.
         */
        let report = opened.resume.as_ref().or(report.as_ref());

        /*
         * The plan has just been established to describe the files as they are
         * now, so its per-chunk digests are what a read would produce. Checking
         * claims against them is the same integrity check without reading the
         * transfer back off the disk.
         */
        let confirmation =
            resume::confirmed_chunks_with_plan(report, &transfer_id, &jobs, expected.as_ref())
                .await;

        if !confirmation.is_trusted() {
            tracing::warn!(
                transfer_id = %transfer_id,
                rejected = confirmation.rejected.len(),
                "receiver reported chunks that do not match local metadata; \
                 those chunks will be sent again rather than skipped"
            );
        }

        let token = state.auth_token();
        let job_count = jobs.len();

        let (missing, _, _) = resume::missing_jobs(jobs, &confirmation.confirmed);

        /*
         * The receiver is the authority on what it holds, so its confirmed set
         * replaces what the sender believed. Recording it is also what seeds
         * progress: the chunks being skipped are counted at their own length in
         * the plan, so a resume shows a nearly-finished transfer as nearly
         * finished from the moment it is accepted, without any of them being
         * sent. Anything the plan cannot account for is dropped rather than
         * counted.
         */
        let (already_bytes, already_chunks) = state.set_completed(confirmation.confirmed);

        state.set_credentials(TransferCredentials {
            transfer_key: state.transfer_key(),
            auth_token: token.clone(),
        });

        tracing::info!(
            transfer_id = %transfer_id,
            total_chunks = job_count,
            already_present = already_chunks,
            already_present_bytes = already_bytes,
            to_send = missing.len(),
            "resuming transfer"
        );

        self.persister.save(state).await;

        if missing.is_empty() && state.is_complete() {
            /*
             * Every chunk is already there. Nothing is sent and no workers are
             * started — but the transfer is only complete because the receiver
             * confirmed each chunk against bytes we could reproduce, which is
             * the same evidence a normal run finishes on.
             */
            *state.status.lock().expect("status lock poisoned") = TransferStatus::Completed;

            self.events.emit(DomainEvent::TransferCompleted {
                progress: progress::make(state),
            });

            self.persister.save(state).await;
            self.persister.erase(&transfer_id).await;

            tracing::info!(
                transfer_id = %transfer_id,
                elapsed_ms = resume_started.elapsed().as_millis() as u64,
                "receiver already holds every chunk; nothing to send"
            );

            let _ = self.transfer_events.send(TransferEvent::Completed(
                transfer_id,
                state.started_at.elapsed().as_secs(),
            ));

            return Ok(state.snapshot());
        }

        /*
         * A restored transfer comes back paused — nothing was running after the
         * restart, and the flag says so. The workers about to start would park
         * on it immediately, so it has to be cleared as part of resuming.
         */
        state.paused.store(false, Ordering::Relaxed);

        self.spawn_scheduler(Arc::clone(state), missing, Arc::new(session), None);

        tracing::info!(
            transfer_id = %transfer_id,
            elapsed_ms = resume_started.elapsed().as_millis() as u64,
            "transfer resumed"
        );

        // Taken after the workers are up, so the status the caller is handed is
        // the one the transfer is actually in.
        Ok(state.snapshot())
    }

    pub async fn pause(&self, id: &str) -> Result<TransferStatusResponse> {
        let s = self.get(id)?;
        s.paused.store(true, Ordering::Relaxed);
        *s.status.lock().expect("status lock poisoned") = TransferStatus::Paused;
        self.events.emit(DomainEvent::TransferPaused {
            progress: progress::make(&s),
        });

        self.persister.save(&s).await;
        self.reports.write_network_report(&s).await;

        Ok(s.snapshot())
    }

    /// Start a transfer, or continue one this device already owns.
    ///
    /// A receiver's Resume reaches the sender through the control plane as
    /// another `START_TRANSFER`. For a transfer already tracked here that means
    /// "continue": resuming asks the receiver what it holds and sends only the
    /// rest. Anything else is a fresh start.
    pub async fn start_or_resume(
        &self,
        metadata: TransferMetadata,
    ) -> Result<TransferStatusResponse> {
        let Ok(state) = self.get(&metadata.transfer_id) else {
            return self.start(metadata).await;
        };

        /*
         * A record restored without its keychain secret cannot decrypt a
         * single chunk, so resuming it can only fail — and would leave the
         * transfer permanently stuck. Drop the stale state and start over.
         */
        if state.transfer_key() == [0u8; 32]
            && matches!(self.store.load_secrets(&metadata.transfer_id), Ok(None))
        {
            tracing::warn!(
                transfer_id = %metadata.transfer_id,
                "no key is stored for an existing transfer; starting it over"
            );

            state.cancelled.store(true, Ordering::Relaxed);
            lock_or_recover(&self.transfers, "transfers").remove(&metadata.transfer_id);
            self.persister.erase(&metadata.transfer_id).await;

            return self.start(metadata).await;
        }

        /*
         * A RESUME reaches the sender as another `START_TRANSFER`, carrying a
         * freshly minted token. Replace the one this transfer holds rather than
         * append: the handshake presents exactly one, and the old one may
         * already have expired.
         */
        if let Some(fresh) = metadata.sender_auth_token {
            if state.set_sender_auth_token(Some(fresh)) {
                tracing::info!(
                    transfer_id = %metadata.transfer_id,
                    "replaced the sender auth token on resume"
                );
            }
        }

        self.resume(&metadata.transfer_id).await
    }

    /// Continue a transfer.
    ///
    /// Three different situations arrive here, and they are told apart by
    /// whether workers are still alive:
    ///
    /// * **Workers are running.** The transfer is paused, not stopped. Its queue
    ///   is intact and its workers are parked on the pause flag, so clearing the
    ///   flag is the whole of it. This is the original behaviour and it is
    ///   unchanged.
    /// * **No workers.** The transfer was restored after a restart, or its
    ///   workers died with a failure — a failed transfer is, in this respect,
    ///   just one whose queue is gone. Continuing means asking the receiver what
    ///   it holds and sending only the rest: [`Self::continue_transfer`].
    /// * **Two resumes at once.** The transfer's `resume_lock` serialises them,
    ///   so the second call cannot see the idle transfer the first one is
    ///   already restarting and start a second set of workers on it.
    pub async fn resume(&self, id: &str) -> Result<TransferStatusResponse> {
        let s = self.get(id)?;

        /*
         * One resume at a time per transfer. Two calls that arrive together —
         * a double-click, or a retry racing the user's own — must not both find
         * the transfer idle and start a scheduler each: two worker sets on one
         * queue would send every missing chunk twice.
         */
        let _gate = s.resume_lock.lock().await;

        // Cancelling takes a transfer out of the map and deletes its state file;
        // a resume that was parked on the gate must not bring it back.
        if s.cancelled.load(Ordering::Relaxed) {
            return Err(TransferError::NotFound(id.into()));
        }

        /*
         * A `Failed` or `Interrupted` transfer is resumable even if its dying scheduler has not
         * quite finished clearing the running flag, which is why the status is
         * consulted as well as the flag.
         */
        let failed = matches!(
            *s.status.lock().expect("status lock poisoned"),
            TransferStatus::Failed | TransferStatus::Interrupted
        );

        if !s.is_running() || failed {
            return self.continue_transfer(&s).await;
        }

        s.paused.store(false, Ordering::Relaxed);
        *s.status.lock().expect("status lock poisoned") = TransferStatus::Uploading;
        self.events.emit(DomainEvent::TransferResumed {
            progress: progress::make(&s),
        });

        self.persister.save(&s).await;
        self.reports.write_network_report(&s).await;

        Ok(s.snapshot())
    }
    pub async fn cancel(&self, id: &str) -> Result<TransferStatusResponse> {
        let s = self.get(id)?;
        s.cancelled.store(true, Ordering::Relaxed);
        *s.status.lock().expect("status lock poisoned") = TransferStatus::Cancelled;
        let _ = tokio::fs::remove_dir_all(self.upload_root.join("incoming").join(id)).await;
        self.events.emit(DomainEvent::TransferCancelled {
            progress: progress::make(&s),
        });

        self.reports
            .finalize_report(
                &s,
                TransferStatus::Cancelled,
                Some("cancelled by the user".into()),
                None,
                None,
                false,
            )
            .await;
        lock_or_recover(&self.transfers, "transfers").remove(id);

        /*
         * A cancelled transfer is not a transfer anybody wants continued, so
         * its record and its secrets go with it. A checkpoint already in flight
         * is tombstoned too, so it cannot put the record back.
         */
        self.persister.erase(id).await;

        /*
         * Tell the receiver, if it can be told.
         *
         * Cancelling here only stops the sender; the bytes are the receiver's,
         * and until it is told they stay on its disk. It is deliberately
         * best-effort and bounded: an unreachable receiver must not turn a
         * cancellation into a hang, and a receiver that never hears about it
         * still loses the transfer to the TTL sweep — only later, and with the
         * bytes sitting there in the meantime.
         */
        let session = LegacyV1Session::to(s.endpoint.clone(), s.auth_token());

        let notice = tokio::time::timeout(RECEIVER_NOTICE_TIMEOUT, session.cancel(id)).await;

        match notice {
            Ok(Ok(())) => {}

            Ok(Err(error)) => tracing::warn!(
                transfer_id = %id,
                %error,
                "could not tell the receiver about the cancellation; \
                 its chunks will be swept when they time out"
            ),

            Err(_) => tracing::warn!(
                transfer_id = %id,
                timeout_secs = RECEIVER_NOTICE_TIMEOUT.as_secs(),
                "the receiver did not answer the cancellation in time; \
                 its chunks will be swept when they time out"
            ),
        }

        Ok(s.snapshot())
    }
    pub fn status(&self, id: &str) -> Result<TransferStatusResponse> {
        Ok(self.get(id)?.snapshot())
    }
    pub(crate) fn get(&self, id: &str) -> Result<Arc<UploadState>> {
        lock_or_recover(&self.transfers, "transfers")
            .get(id)
            .cloned()
            .ok_or_else(|| TransferError::NotFound(id.into()))
    }
}

/// Rebuild an in-memory transfer from what was persisted.
///
/// The secrets are looked up but not required: a transfer whose keychain entry
/// is gone is still worth describing — it can be shown, cancelled, or sent
/// again — so a missing secret leaves an empty key rather than failing the
/// whole restore. Nothing sends with that state; only a resume would, and
/// resuming is a later step's problem.
fn restored_state(
    record: &PersistedTransfer,
    expected: Option<crate::transfer::integrity::ExpectedTransfer>,
) -> UploadState {
    let mut state = UploadState {
        transfer_id: record.transfer_id.clone(),
        // Left empty deliberately: the key and token were never on disk. A
        // resume reads them back out of the keychain.
        credentials: Mutex::new(TransferCredentials::default()),
        // The token is short-lived and never written to disk; a resume carries
        // a fresh one on its own `START_TRANSFER`.
        sender_auth_token: Mutex::new(None),
        endpoint: record.endpoint.clone(),
        network_type: record.network_type.clone(),
        files: record.file_infos(),
        chunk_size: record.chunk_size,
        concurrency: record.concurrency,
        // Filled in below, from the same file list progress is measured over.
        total_bytes: 0,
        uploaded_bytes: 0.into(),
        total_chunks: 0,
        uploaded_chunks: 0.into(),
        // Nothing is running after a restart, so the flag starts set.
        paused: true.into(),
        cancelled: false.into(),
        retry_count: 0.into(),
        max_retries: record.max_retries,
        status: Mutex::new(record.resumable_status()),
        started_at: Instant::now(),
        startup_started: Instant::now(),
        completed: Mutex::new(std::collections::HashSet::new()),
        // Nothing is running after a restart.
        running: false.into(),
        resume_lock: tokio::sync::Mutex::new(()),
        /*
         * The digest plan a previous run worked out, when it left one. It is
         * still only a cache: `continue_transfer` checks every file's stamp
         * before trusting it, and works the plan out again if any file has
         * changed since it was written.
         */
        expected: Mutex::new(expected),
        // No refresh yet: the record's stamps are the plan's basis until a
        // resume finds something changed.
        plan_stamps: Mutex::new(std::collections::HashMap::new()),
        /*
         * The telemetry a checkpoint left, continued rather than replaced: a
         * report recovered after a restart then knows how long the run took and
         * how much of it moved, instead of reporting zeros.
         */
        report: crate::transfer::report::Telemetry::restore(
            crate::transfer::report::Role::Sender,
            record.report.as_ref(),
        ),
        phases: Mutex::new(
            record
                .report
                .as_ref()
                .map(|report| report.phases.clone())
                .unwrap_or_default(),
        ),
        network_report: Mutex::new(network_report::NetworkReport::restored(
            report::Role::Sender,
            &record.transfer_id,
            &record.endpoint,
        )),
    };

    /*
     * The totals are derived from the file list rather than read back from the
     * record: they are the same fact, and a record whose two halves disagree
     * would otherwise have progress measured against a total its files do not
     * add up to.
     */
    state.total_bytes = state.planned_bytes();
    state.total_chunks = state.planned_chunks();

    /*
     * The acknowledged set is what the record kept that the plan can still
     * account for — an entry naming a file that is no longer in the transfer,
     * or an index past the end of its file, is dropped rather than counted —
     * and `set_completed` derives the byte and chunk counters from what
     * survives. So a restored transfer reports exactly the progress its chunks
     * are worth, and never a stale entry's.
     */
    state.set_completed(
        record
            .completed_chunks
            .iter()
            .map(|chunk| (chunk.file_id.clone(), chunk.chunk_index))
            .collect(),
    );

    state
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod manager_tests;
