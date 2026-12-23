//! What a restart does with the transfers a previous run left behind.

use super::*;
use crate::models::transfer::ConnectionType;
use crate::transfer::integrity::ExpectedTransfer;
use crate::transfer::manifest::test_support::TempDir;
use crate::transfer::persist::{PersistedChunk, PersistedFile, STATE_VERSION};
use sqlx::sqlite::SqlitePoolOptions;
use vilsend_core::RecordingEventSink;

/// A manager over a real (in-memory) database and a scratch state
/// directory, with a recording sink standing in for the webview.
async fn build_manager(store: Arc<TransferStore>) -> UploadManager {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("an in-memory database");

    let local_files = Arc::new(LocalTransferFileService::new(pool).await);

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    UploadManager::new(
        Arc::new(RecordingEventSink::new()),
        std::env::temp_dir().join("vilsend-manager-test-uploads"),
        local_files,
        tx,
        store,
    )
}

fn record(transfer_id: &str, status: TransferStatus, completed: usize) -> PersistedTransfer {
    PersistedTransfer {
        version: STATE_VERSION,
        transfer_id: transfer_id.to_string(),
        endpoint: "https://receiver.example".into(),
        network_type: ConnectionType::Tunnel,
        chunk_size: 1024,
        concurrency: 2,
        max_retries: 3,
        files: vec![PersistedFile {
            id: "f-1".into(),
            path: "/tmp/a.bin".into(),
            relative_path: "a.bin".into(),
            size: 4096,
            modified_nanos: None,
        }],
        total_bytes: 4096,
        total_chunks: 4,
        report: None,
        completed_chunks: (0..completed as u64)
            .map(|chunk_index| PersistedChunk {
                file_id: "f-1".into(),
                chunk_index,
            })
            .collect(),
        status,
    }
}

/*
 * ----------------------------------------------------------------------
 * A restart rebuilds what the previous run had
 * ----------------------------------------------------------------------
 */

#[tokio::test]
async fn a_terminal_transfer_that_died_before_its_report_is_reported_on_restart() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    // A run that reached its terminal state and died before writing the
    // report: the record is all that survived.
    store
        .save(&record("t-1", TransferStatus::Completed, 4))
        .await
        .expect("saving");

    let manager = build_manager(Arc::clone(&store)).await;

    assert_eq!(manager.restore_persisted().await, 1);

    let path = store.reports_dir().join("t-1.json");

    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("the recovered report")).expect("json");

    assert_eq!(json["transfer_id"], "t-1");
    assert_eq!(json["status"], "COMPLETED");

    assert_eq!(json["recovered"], true);

    /*
     * This record carries no telemetry — it was written before the transfer
     * kept any — so there is no duration to report and the report must say
     * so rather than claim the transfer took the microseconds since it was
     * restored.
     */
    assert!(json["duration_seconds"].is_null());

    let unavailable = json["unavailable"].as_array().expect("unavailable");

    assert!(unavailable
        .iter()
        .any(|item| item.as_str().unwrap_or_default().starts_with("duration")));
}

#[tokio::test]
async fn a_recovered_report_keeps_the_measurements_the_checkpoint_saved() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    let mut record = record("t-1", TransferStatus::Completed, 4);
    record.report = Some(crate::transfer::report::PersistedTelemetry {
        started_unix_ms: Some(1_700_000_000_000),
        elapsed_ms: 20_000,
        first_chunk_start_ms: Some(500),
        first_chunk_ack_ms: Some(900),
        upload_start_ms: Some(500),
        upload_end_ms: Some(19_000),
        files: vec![crate::transfer::report::PersistedFileTelemetry {
            file_id: "f-1".into(),
            first_ms: Some(500),
            last_ms: Some(19_000),
            chunks: 4,
            bytes: 4096,
            retries: 2,
            failed: 0,
            completed: false,
        }],
        ..crate::transfer::report::PersistedTelemetry::default()
    });

    store.save(&record).await.expect("saving");

    let manager = build_manager(Arc::clone(&store)).await;
    assert_eq!(manager.restore_persisted().await, 1);

    let path = store.reports_dir().join("t-1.json");

    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("the recovered report")).expect("json");

    assert_eq!(json["recovered"], true);
    assert_eq!(json["status"], "COMPLETED");

    assert!(
        json["duration_seconds"].as_f64().unwrap() >= 20.0,
        "the duration is the run's, not the instant of recovery"
    );
    assert!(json["throughput"]["mib_s"].is_number());
    assert_eq!(json["files"][0]["chunks_done"], 4);
    assert_eq!(json["files"][0]["retries"], 2);
    assert_eq!(
        json["files"][0]["outcome"], "unknown",
        "acknowledged, but this side never saw the publication"
    );
}

#[tokio::test]
async fn a_restart_does_not_overwrite_a_report_that_was_written() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    store
        .save(&record("t-1", TransferStatus::Completed, 4))
        .await
        .expect("saving");

    let reports = store.reports_dir();
    std::fs::create_dir_all(&reports).expect("reports dir");
    std::fs::write(reports.join("t-1.json"), b"{\"written\":true}").expect("an existing report");

    let manager = build_manager(Arc::clone(&store)).await;
    manager.restore_persisted().await;

    let bytes = std::fs::read(reports.join("t-1.json")).expect("reading");

    assert_eq!(
        bytes, b"{\"written\":true}",
        "recovery must not replace a report the run itself wrote"
    );
}

#[tokio::test]
async fn a_restart_restores_an_interrupted_transfer() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    // The previous run: three of four chunks acknowledged, then it stopped.
    store
        .save(&record("t-1", TransferStatus::Uploading, 3))
        .await
        .expect("saving");

    let manager = build_manager(Arc::clone(&store)).await;

    assert_eq!(manager.restore_persisted().await, 1);

    let status = manager.status("t-1").expect("the transfer is back");

    assert_eq!(status.transfer_id, "t-1");
    assert_eq!(status.receiver_endpoint, "https://receiver.example");
    assert_eq!(status.total_chunks, 4);
    assert_eq!(
        status.uploaded_chunks, 3,
        "the acknowledged chunks must come back"
    );
    assert_eq!(status.total_bytes, 4096);
}

#[tokio::test]
async fn a_restart_reads_chunks_the_sent_journal_recorded_after_the_checkpoint() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    // The checkpoint predates the last two acknowledgements.
    store
        .save(&record("t-1", TransferStatus::Uploading, 1))
        .await
        .expect("saving");

    for chunk_index in [1, 2] {
        store
            .append_sent(
                "t-1",
                &PersistedChunk {
                    file_id: "f-1".into(),
                    chunk_index,
                },
            )
            .await
            .expect("appending to the sent journal");
    }

    let manager = build_manager(Arc::clone(&store)).await;
    assert_eq!(manager.restore_persisted().await, 1);

    let status = manager.status("t-1").expect("the transfer is back");

    assert_eq!(
        status.uploaded_chunks, 3,
        "the checkpoint and the sent journal together are the progress"
    );
}

/// A structurally valid plan for the 4096-byte file in `record`, split into
/// four 1024-byte chunks.
fn stored_plan() -> ExpectedTransfer {
    use crate::transfer::integrity::{ExpectedChunk, ExpectedFile};

    ExpectedTransfer {
        transfer_id: "t-1".into(),
        files: vec![ExpectedFile {
            file_id: "f-1".into(),
            relative_path: "a.bin".into(),
            size: 4096,
            sha256: "ff".repeat(32),
            chunks: (0..4)
                .map(|index| ExpectedChunk {
                    index,
                    length: 1024,
                    sha256: format!("{index:02x}").repeat(32),
                })
                .collect(),
        }],
    }
}

#[tokio::test]
async fn a_restart_restores_the_digest_plan_the_previous_run_left() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    store
        .save(&record("t-1", TransferStatus::Uploading, 0))
        .await
        .expect("saving");
    store
        .save_plan("t-1", &stored_plan())
        .await
        .expect("saving the plan");

    let manager = build_manager(store).await;
    assert_eq!(manager.restore_persisted().await, 1);

    assert_eq!(
        manager.get("t-1").expect("the transfer is back").expected(),
        Some(stored_plan()),
        "the plan has to come back with the transfer, or the resume hashes everything again"
    );
}

#[tokio::test]
async fn a_restored_transfer_reports_the_bytes_its_chunks_account_for() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    // Three of four 1024-byte chunks.
    store
        .save(&record("t-1", TransferStatus::Uploading, 3))
        .await
        .expect("saving");

    let manager = build_manager(store).await;
    manager.restore_persisted().await;

    assert_eq!(
        manager.status("t-1").expect("back").uploaded_bytes,
        3072,
        "the byte count is derived from the chunk set, not stored twice"
    );
}

#[tokio::test]
async fn a_restored_transfer_comes_back_paused() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    store
        .save(&record("t-1", TransferStatus::Uploading, 1))
        .await
        .expect("saving");

    let manager = build_manager(store).await;
    manager.restore_persisted().await;

    assert_eq!(
        manager.status("t-1").expect("back").status,
        TransferStatus::Paused,
        "nothing runs after a restart, so nothing may claim to be running"
    );
}

#[tokio::test]
async fn a_completed_transfer_whose_chunks_are_all_there_stays_completed() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    store
        .save(&record("t-1", TransferStatus::Completed, 4))
        .await
        .expect("saving");

    let manager = build_manager(store).await;
    manager.restore_persisted().await;

    assert_eq!(
        manager.status("t-1").expect("back").status,
        TransferStatus::Completed
    );
}

#[tokio::test]
async fn a_state_file_claiming_unearned_completion_is_not_trusted() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    // Says "completed", accounts for one chunk of four.
    store
        .save(&record("t-1", TransferStatus::Completed, 1))
        .await
        .expect("saving");

    let manager = build_manager(store).await;
    manager.restore_persisted().await;

    assert_eq!(
        manager.status("t-1").expect("back").status,
        TransferStatus::Paused,
        "local state alone does not get to call a transfer finished"
    );
}

#[tokio::test]
async fn a_transfer_with_no_state_file_is_not_restored() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

    let manager = build_manager(store).await;

    assert_eq!(manager.restore_persisted().await, 0);
    assert!(
        manager.status("t-nonexistent").is_err(),
        "a transfer nobody wrote must stay unknown"
    );
}

#[tokio::test]
async fn a_corrupt_state_file_does_not_stop_the_restart() {
    let scratch = TempDir::new();
    let state_dir = scratch.path().join("state");
    let store = Arc::new(TransferStore::in_memory(state_dir.clone()));

    store
        .save(&record("t-good", TransferStatus::Uploading, 2))
        .await
        .expect("saving");

    tokio::fs::create_dir_all(&state_dir).await.expect("mkdir");
    tokio::fs::write(state_dir.join("t-bad.json"), b"broken")
        .await
        .expect("writing a broken state file");

    let manager = build_manager(store).await;

    assert_eq!(manager.restore_persisted().await, 1);
    assert!(
        manager.status("t-good").is_ok(),
        "the readable transfer must still come back"
    );
    assert!(manager.status("t-bad").is_err());
}

#[tokio::test]
async fn restoring_twice_does_not_clobber_a_transfer_in_progress() {
    let scratch = TempDir::new();
    let state_dir = scratch.path().join("state");
    let store = Arc::new(TransferStore::in_memory(state_dir.clone()));

    store
        .save(&record("t-1", TransferStatus::Uploading, 1))
        .await
        .expect("saving");

    let manager = build_manager(Arc::clone(&store)).await;

    assert_eq!(manager.restore_persisted().await, 1);

    // A later, fuller state file — as a running transfer would have written.
    store
        .save(&record("t-1", TransferStatus::Uploading, 4))
        .await
        .expect("saving again");

    // The restore is idempotent: it must not replace live state with what
    // happens to be on disk.
    assert_eq!(manager.restore_persisted().await, 0);
    assert_eq!(manager.status("t-1").expect("back").uploaded_chunks, 1);
}

/*
 * ----------------------------------------------------------------------
 * Transfers that were never interrupted are unaffected
 * ----------------------------------------------------------------------
 */

#[tokio::test]
async fn a_new_transfer_still_refuses_to_start_twice() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));
    let manager = build_manager(store).await;

    let metadata = TransferMetadata {
        transfer_id: "t-new".into(),
        receiver_public_key: String::new(),
        network_type: ConnectionType::Lan,
        endpoint: "https://receiver.example".into(),
        fallback_endpoint: None,
        auth_token: "token".into(),
        sender_auth_token: None,
        chunk_size: Some(1024),
        concurrency: Some(1),
        max_retries: Some(1),
        transport: None,
        transport_manifest: None,
    };

    // Nothing is registered for this transfer in the local files table, so
    // it fails for the ordinary reason — not because of persistence, and
    // not by reaching the network.
    assert!(
        manager.start(metadata).await.is_err(),
        "starting with no local files must still be refused"
    );
    assert!(manager.status("t-new").is_err());
}

#[tokio::test]
async fn a_transfer_that_was_never_started_has_no_state_file() {
    let scratch = TempDir::new();
    let state_dir = scratch.path().join("state");
    let store = Arc::new(TransferStore::in_memory(state_dir.clone()));
    let manager = build_manager(store).await;

    manager.restore_persisted().await;

    assert!(
        !state_dir.exists()
            || std::fs::read_dir(&state_dir)
                .map(|entries| entries.count() == 0)
                .unwrap_or(true),
        "a manager that never started a transfer must not write any state"
    );
}

#[tokio::test]
async fn cancelling_removes_the_persisted_record() {
    let scratch = TempDir::new();
    let state_dir = scratch.path().join("state");
    let store = Arc::new(TransferStore::in_memory(state_dir.clone()));

    store
        .save(&record("t-1", TransferStatus::Uploading, 2))
        .await
        .expect("saving");
    store
        .save_plan("t-1", &stored_plan())
        .await
        .expect("saving the plan");

    let manager = build_manager(Arc::clone(&store)).await;
    manager.restore_persisted().await;

    manager.cancel("t-1").await.expect("cancelling");

    assert!(
        !state_dir.join("t-1.json").exists(),
        "a cancelled transfer is not one anybody wants continued"
    );
    assert!(
        !state_dir.join("t-1.plan").exists(),
        "and neither is its digest plan"
    );

    // And a later restart does not bring it back.
    let after = build_manager(store).await;
    assert_eq!(after.restore_persisted().await, 0);
}

#[tokio::test]
async fn an_unknown_transfer_is_still_reported_as_not_found() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));
    let manager = build_manager(store).await;

    assert!(matches!(
        manager.status("t-nobody"),
        Err(TransferError::NotFound(_))
    ));
}

/// The registry is the one lock whose poison the engine refuses to build
/// on: reads recover, a new transfer does not.
#[tokio::test]
async fn a_poisoned_registry_refuses_new_transfers_and_keeps_reading() {
    let scratch = TempDir::new();
    let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));
    let manager = build_manager(store).await;

    let known = Arc::new(restored_state(
        &record("t-1", TransferStatus::Uploading, 0),
        None,
    ));

    lock_or_recover(&manager.transfers, "transfers").insert("t-1".into(), known);

    // Poison the registry: a thread panics while holding it.
    let registry = Arc::clone(&manager.transfers);

    std::thread::spawn(move || {
        let _guard = registry.lock().expect("a fresh lock");

        panic!("poisoning the registry on purpose");
    })
    .join()
    .expect_err("the poisoning thread panicked");

    // Reading is unaffected: the map itself is still sound.
    assert_eq!(
        manager
            .status("t-1")
            .expect("a poisoned registry is still readable")
            .transfer_id,
        "t-1"
    );

    // Establishing a new transfer is refused, with an error the UI can show.
    let metadata = TransferMetadata {
        transfer_id: "t-2".into(),
        receiver_public_key: String::new(),
        network_type: ConnectionType::Lan,
        endpoint: "https://receiver.example".into(),
        fallback_endpoint: None,
        auth_token: String::new(),
        sender_auth_token: None,
        chunk_size: None,
        concurrency: None,
        max_retries: None,
        transport: None,
        transport_manifest: None,
    };

    let error = manager
        .start(metadata)
        .await
        .expect_err("a poisoned registry refuses the transfer");

    assert!(
        matches!(error, TransferError::Internal(_)),
        "unexpected error: {error:?}"
    );
}

/// Resuming against a real receiver.
///
/// These drive the whole path — the HTTP client, the claim checking, the job
/// queue, the workers — against a stub receiver on a real socket, because the
/// interesting failures in a resume are the ones that only appear once a second
/// process is answering.
#[cfg(test)]
mod resume_tests {
    use super::super::*;
    use crate::models::file_info::FileInfo;
    use crate::transfer::manifest::test_support::TempDir;
    use crate::transfer::persist::{PersistedChunk, PersistedFile, TransferSecrets, STATE_VERSION};
    use axum::{
        body::Bytes,
        extract::State as AxumState,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use sqlx::sqlite::SqlitePoolOptions;
    use std::sync::Mutex as StdMutex;
    use vilsend_core::RecordingEventSink;

    /// A receiver that answers the three endpoints a resume uses, and records
    /// the chunks it is actually sent.
    #[derive(Default)]
    struct StubReceiver {
        /// Every chunk the sender POSTed, in the order it arrived.
        received: StdMutex<Vec<(String, u64, usize)>>,
        /// What `GET /transfer/status` answers. `None` means `NOT_FOUND`.
        report: StdMutex<Option<Value>>,
        /// Whether `POST /transfer/start` answers `CONFLICT` — a receiver that
        /// never noticed the sender leave.
        session_already_active: StdMutex<bool>,
        public_key: StdMutex<String>,
        /// How many times `GET /transfer/status` was asked. One resume asks
        /// once, so two resumes racing must still produce one query — and one
        /// queue — between them.
        status_queries: StdMutex<usize>,
        /// The digests the sender described in its last `POST /transfer/start`,
        /// if it described any. `None` means the request carried none.
        described: StdMutex<Option<Value>>,
        /// Every `POST /transfer/start` the sender made, in order, with the
        /// digests it carried — `None` for a start that described nothing.
        starts: StdMutex<Vec<Option<Value>>>,
        /// How many times the sender asked the receiver to cancel.
        cancelled: StdMutex<usize>,
    }

    impl StubReceiver {
        fn received(&self) -> Vec<(String, u64, usize)> {
            self.received.lock().expect("received lock").clone()
        }

        fn received_indices(&self) -> Vec<u64> {
            let mut indices: Vec<u64> = self
                .received()
                .into_iter()
                .map(|(_, index, _)| index)
                .collect();

            indices.sort_unstable();
            indices
        }
    }

    async fn stub_start(
        AxumState(receiver): AxumState<Arc<StubReceiver>>,
        body: Bytes,
    ) -> StatusCode {
        let mut described = None;

        if let Ok(request) = serde_json::from_slice::<Value>(&body) {
            if let Some(expected) = request.get("expected") {
                described = Some(expected.clone());

                *receiver.described.lock().expect("described lock") = Some(expected.clone());
            }
        }

        receiver.starts.lock().expect("starts lock").push(described);

        if *receiver.session_already_active.lock().expect("active lock") {
            StatusCode::CONFLICT
        } else {
            StatusCode::OK
        }
    }

    async fn stub_status(
        AxumState(receiver): AxumState<Arc<StubReceiver>>,
    ) -> (StatusCode, Json<Value>) {
        *receiver.status_queries.lock().expect("queries lock") += 1;

        match receiver.report.lock().expect("report lock").clone() {
            Some(report) => (StatusCode::OK, Json(report)),
            None => (StatusCode::NOT_FOUND, Json(json!({}))),
        }
    }

    async fn stub_cancel(AxumState(receiver): AxumState<Arc<StubReceiver>>) -> StatusCode {
        *receiver.cancelled.lock().expect("cancelled lock") += 1;

        StatusCode::OK
    }

    async fn stub_public_key(AxumState(receiver): AxumState<Arc<StubReceiver>>) -> Json<Value> {
        let key = receiver.public_key.lock().expect("key lock").clone();

        Json(json!({ "public_key": key }))
    }

    async fn stub_chunk(
        AxumState(receiver): AxumState<Arc<StubReceiver>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        let file_id = headers
            .get("File-Id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();

        let index = headers
            .get("Chunk-Index")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(u64::MAX);

        receiver
            .received
            .lock()
            .expect("received lock")
            .push((file_id, index, body.len()));

        StatusCode::OK
    }

    /// Bind a stub receiver and return it with the endpoint to reach it at.
    async fn serve_stub() -> (Arc<StubReceiver>, String) {
        let receiver = Arc::new(StubReceiver::default());

        *receiver.public_key.lock().expect("key lock") = crate::transfer::crypto::encode_public_key(
            &crate::transfer::crypto::generate_ephemeral_keypair().public_key,
        );

        let router = Router::new()
            .route("/transfer/start", post(stub_start))
            .route("/transfer/status", get(stub_status))
            .route("/transfer/public-key", get(stub_public_key))
            .route("/transfer/chunk", post(stub_chunk))
            .route("/transfer/cancel", post(stub_cancel))
            .with_state(Arc::clone(&receiver));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binding a stub receiver");

        let address = listener.local_addr().expect("local addr");

        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        (receiver, format!("http://{address}"))
    }

    /// The plan for a `size`-byte file split into `chunk_size` pieces.
    fn plan(path: &std::path::Path, size: u64, chunk_size: usize) -> Vec<ChunkJob> {
        chunker::jobs(
            "t-1",
            &[FileInfo {
                id: "f-1".into(),
                path: path.to_path_buf(),
                relative_path: "a.bin".into(),
                size,
                modified_nanos: None,
            }],
            chunk_size,
        )
    }

    /// The modification stamp a scan of `path` would record.
    fn record_modified_nanos(path: &std::path::Path) -> Option<u64> {
        std::fs::metadata(path)
            .ok()
            .and_then(|metadata| crate::models::file_info::modified_nanos(&metadata))
    }

    /// A persisted record for that file, as a previous run would have left it.
    fn record(
        path: &std::path::Path,
        size: u64,
        chunk_size: usize,
        completed: &[u64],
    ) -> PersistedTransfer {
        let total_chunks = size.div_ceil(chunk_size as u64).max(1);

        PersistedTransfer {
            version: STATE_VERSION,
            transfer_id: "t-1".into(),
            endpoint: String::new(), // filled in by the caller
            network_type: crate::models::transfer::ConnectionType::Lan,
            chunk_size,
            concurrency: 1,
            max_retries: 1,
            files: vec![PersistedFile {
                id: "f-1".into(),
                path: path.to_string_lossy().into_owned(),
                relative_path: "a.bin".into(),
                size,
                modified_nanos: record_modified_nanos(path),
            }],
            total_bytes: size,
            total_chunks,
            report: None,
            completed_chunks: completed
                .iter()
                .map(|chunk_index| PersistedChunk {
                    file_id: "f-1".into(),
                    chunk_index: *chunk_index,
                })
                .collect(),
            status: TransferStatus::Uploading,
        }
    }

    /// A receiver report naming the given chunks, with their real digests.
    async fn report_for(jobs: &[ChunkJob], indices: &[u64]) -> Value {
        let mut chunks = Vec::new();

        for job in jobs.iter().filter(|job| indices.contains(&job.index)) {
            chunks.push(json!({
                "chunk_index": job.index,
                "chunk_length": job.length,
                "chunk_hash": resume::chunk_digest(job).await.expect("digest"),
            }));
        }

        json!({
            "transfer_id": "t-1",
            "files": [{ "file_id": "f-1", "chunks": chunks }],
        })
    }

    /// A transfer as a restart would leave it: state on disk, secrets in the
    /// store, and a manager that has restored it.
    async fn restored(
        scratch: &TempDir,
        size: u64,
        chunk_size: usize,
        completed: &[u64],
        endpoint: &str,
    ) -> (UploadManager, Arc<TransferStore>, std::path::PathBuf) {
        let path = scratch.path().join("a.bin");

        std::fs::write(&path, vec![b'x'; size as usize]).expect("writing the source file");

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("an in-memory database");

        let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

        let mut record = record(&path, size, chunk_size, completed);
        record.endpoint = endpoint.to_string();

        store.save(&record).await.expect("saving the record");
        store
            .save_secrets(
                "t-1",
                &TransferSecrets {
                    transfer_key: [0x7F; 32],
                    auth_token: "a-token".into(),
                },
            )
            .expect("saving secrets");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let manager = UploadManager::new(
            Arc::new(RecordingEventSink::new()),
            std::env::temp_dir().join("vilsend-resume-test-uploads"),
            Arc::new(LocalTransferFileService::new(pool).await),
            tx,
            Arc::clone(&store),
        );

        assert_eq!(
            manager.restore_persisted().await,
            1,
            "the record must restore"
        );

        (manager, store, path)
    }

    /// Poll until the transfer stops moving.
    async fn settle(manager: &UploadManager) -> TransferStatusResponse {
        for _ in 0..250 {
            let status = manager.status("t-1").expect("status");

            if matches!(
                status.status,
                TransferStatus::Completed | TransferStatus::Failed
            ) {
                return status;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        panic!("the transfer never settled");
    }

    /// Leave the transfer the way a scheduler that gave up leaves it: status
    /// `Failed`, no workers, and the same written down where a restart reads it.
    async fn fail(manager: &UploadManager, store: &TransferStore) {
        let mut record = store.load("t-1").await.expect("the record is there");
        record.status = TransferStatus::Failed;
        store.save(&record).await.expect("saving the failed record");

        let state = manager
            .get("t-1")
            .expect("the transfer is still in the map");
        *state.status.lock().expect("status lock poisoned") = TransferStatus::Failed;
        state.set_running(false);
    }

    const SIZE: u64 = 10;
    const CHUNK: usize = 4;

    /// A manager with `t-1` registered the way the command layer registers one,
    /// and nothing restored: a transfer that has never run.
    async fn registered(scratch: &TempDir) -> (UploadManager, std::path::PathBuf) {
        let path = scratch.path().join("a.bin");

        std::fs::write(&path, vec![b'x'; SIZE as usize]).expect("writing the source file");

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("an in-memory database");

        let local_files = Arc::new(LocalTransferFileService::new(pool).await);

        local_files
            .insert(crate::models::transfer::LocalTransferFile {
                transfer_id: "t-1".into(),
                file_path: path.to_string_lossy().into_owned(),
                file_name: "a.bin".into(),
                file_size: SIZE,
            })
            .await
            .expect("registering the file");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let manager = UploadManager::new(
            Arc::new(RecordingEventSink::new()),
            std::env::temp_dir().join("vilsend-resume-test-uploads"),
            local_files,
            tx,
            Arc::new(TransferStore::in_memory(scratch.path().join("state"))),
        );

        (manager, path)
    }

    /// The metadata the command layer hands `start`, pointed at `endpoint`.
    fn metadata(endpoint: &str) -> TransferMetadata {
        TransferMetadata {
            transfer_id: "t-1".into(),
            receiver_public_key: String::new(),
            network_type: crate::models::transfer::ConnectionType::Lan,
            endpoint: endpoint.to_string(),
            fallback_endpoint: None,
            auth_token: "a-token".into(),
            sender_auth_token: None,
            chunk_size: Some(CHUNK),
            concurrency: Some(1),
            max_retries: Some(1),
            transport: None,
            transport_manifest: None,
        }
    }

    /// The sender's description of the ten bytes of `x` the tests transfer.
    fn described_sha256() -> String {
        crate::transfer::hash::hex(&vec![b'x'; SIZE as usize])
    }

    /*
     * ----------------------------------------------------------------------
     * How much of the transfer goes over the wire
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn a_transfer_with_no_completed_chunks_sends_every_chunk() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        // The receiver has never heard of this transfer.
        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;

        assert_eq!(plan(&path, SIZE, CHUNK).len(), 3);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(receiver.received_indices(), vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn a_transfer_with_half_its_chunks_complete_sends_only_the_rest() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // The receiver holds chunks 0 and 2.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 2]).await);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(
            receiver.received_indices(),
            vec![1],
            "only the chunk the receiver did not confirm goes over the wire"
        );
    }

    #[tokio::test]
    async fn a_start_command_for_a_known_transfer_continues_it_instead_of_resending() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        /*
         * The receiver's user clicked Resume: the control plane forwards that as
         * another `START_TRANSFER`. The receiver still holds chunks 0 and 2, so
         * only chunk 1 may cross the wire.
         */
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 2]).await);

        manager
            .start_or_resume(metadata(&endpoint))
            .await
            .expect("continuing");

        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(receiver.received_indices(), vec![1]);
    }

    #[tokio::test]
    async fn an_empty_auth_token_does_not_block_a_resume() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;

        // The control plane never puts a token on START_TRANSFER, so this is
        // what a transfer started from it stores.
        store
            .save_secrets(
                "t-1",
                &TransferSecrets {
                    transfer_key: [0x7F; 32],
                    auth_token: String::new(),
                },
            )
            .expect("saving a tokenless secret");

        let jobs = plan(&path, SIZE, CHUNK);
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager
            .resume("t-1")
            .await
            .expect("an empty token is not a missing credential");

        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(receiver.received_indices(), vec![1, 2]);
    }

    #[tokio::test]
    async fn a_checkpoint_after_a_finished_transfer_cannot_recreate_its_record() {
        let scratch = TempDir::new();
        let (_receiver, endpoint) = serve_stub().await;

        let (manager, store, _path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let state = manager.get("t-1").expect("tracked");

        store
            .append_sent(
                "t-1",
                &PersistedChunk {
                    file_id: "f-1".into(),
                    chunk_index: 0,
                },
            )
            .await
            .expect("appending");

        manager.persister.erase("t-1").await;

        // A checkpoint spawned by the last chunk, landing after the cleanup.
        manager.persister.save(&state).await;

        assert!(
            store.load("t-1").await.is_none(),
            "a late checkpoint must not resurrect a finished transfer's record"
        );
        assert!(
            store.load_secrets("t-1").expect("secrets").is_none(),
            "and the secrets stay gone"
        );
        assert!(
            store.load_sent("t-1").await.is_empty(),
            "and so does the sent journal"
        );
    }

    #[tokio::test]
    async fn a_resume_for_a_transfer_whose_key_is_gone_starts_it_over() {
        let scratch = TempDir::new();
        let (_receiver, endpoint) = serve_stub().await;

        let (manager, store, _path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;

        /*
         * The shape the checkpoint race used to leave behind: the record
         * survives, its keychain secret does not.
         */
        let record = store.load("t-1").await.expect("the record");
        store.remove("t-1").await.expect("removing");
        store
            .save(&record)
            .await
            .expect("re-saving the record alone");

        /*
         * `start` is the path that runs. It fails here only because this
         * harness registered no local file rows — not with a resume failure.
         */
        let error = manager
            .start_or_resume(metadata(&endpoint))
            .await
            .expect_err("start cannot proceed without the file rows");

        assert!(
            error.to_string().contains("no local files"),
            "a credential-less transfer is started over, not resumed: {error}"
        );
        assert!(
            store.load("t-1").await.is_none(),
            "and its stale record is removed"
        );
    }

    #[tokio::test]
    async fn a_transfer_with_every_chunk_complete_sends_nothing() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 1, 2]).await);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert!(
            receiver.received().is_empty(),
            "not one chunk may be sent when the receiver has them all"
        );
    }

    /*
     * ----------------------------------------------------------------------
     * The two restarts
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn a_sender_restart_sends_only_what_the_receiver_is_missing() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        // The previous run acknowledged nothing, so its state file says so.
        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");
        settle(&manager).await;

        assert_eq!(
            receiver.received_indices(),
            vec![1, 2],
            "the chunks the receiver kept are not sent again"
        );
    }

    #[tokio::test]
    async fn a_receiver_restart_resumes_the_missing_chunks() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        // The receiver restarted: it forgot the session, so `start` succeeds and
        // it derives a fresh key from the ephemeral key the sender presents.
        *receiver.session_already_active.lock().expect("active lock") = false;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // Its manifest survived, so it still knows about chunk 0.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(
            receiver.received_indices(),
            vec![1, 2],
            "a receiver restart must not cost the chunks it still holds"
        );
    }

    #[tokio::test]
    async fn a_receiver_that_never_noticed_the_sender_leave_keeps_its_key() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        *receiver.session_already_active.lock().expect("active lock") = true;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");
        settle(&manager).await;

        assert_eq!(receiver.received_indices(), vec![1, 2]);

        // The store's copy is removed when the transfer completes; the key in
        // use is the in-memory one, which is what the sender sent with.
        let state = manager.get("t-1").expect("tracked");

        assert_eq!(
            state.transfer_key(),
            [0x7F; 32],
            "a receiver that refused the handshake kept its key, so the sender must keep it too"
        );
    }

    /*
     * ----------------------------------------------------------------------
     * A failed transfer resumes like any other transfer without a queue
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn a_failed_transfer_can_be_resumed() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // The receiver kept chunk 0 before the sender's run died.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        fail(&manager, &store).await;

        assert_eq!(
            manager.status("t-1").expect("status").status,
            TransferStatus::Failed,
            "the transfer starts out the way a failed run leaves it"
        );

        let response = manager
            .resume("t-1")
            .await
            .expect("a failed transfer must be resumable");

        assert_eq!(response.transfer_id, "t-1");
        assert_eq!(
            response.status,
            TransferStatus::Uploading,
            "the caller is told the transfer is moving again, not still failed"
        );

        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(receiver.received_indices(), vec![1, 2]);
    }

    #[tokio::test]
    async fn a_failed_transfer_sends_only_the_chunks_the_receiver_is_missing() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // Two of the three chunks survived on the receiver's side.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 1]).await);

        fail(&manager, &store).await;

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);

        assert_eq!(
            receiver.received_indices(),
            vec![2],
            "a resumed failed transfer must not re-upload a chunk the receiver confirmed"
        );

        assert_eq!(
            status.uploaded_chunks, 3,
            "and it still counts the chunks it did not have to send"
        );

        assert_eq!(status.uploaded_bytes, SIZE);
    }

    #[tokio::test]
    async fn a_failed_transfer_with_nothing_to_skip_reaches_completed() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        // A receiver that has forgotten the transfer entirely.
        let (manager, store, _path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;

        fail(&manager, &store).await;

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(status.uploaded_chunks, 3);
        assert_eq!(status.uploaded_bytes, SIZE);

        assert_eq!(
            receiver.received_indices(),
            vec![0, 1, 2],
            "with nothing confirmed, everything goes over the wire exactly once"
        );
    }

    #[tokio::test]
    async fn repeated_resume_calls_do_not_start_duplicate_workers() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        /*
         * Two resumes at once, as a double-click or a retry racing the user's
         * own produces. Exactly one of them may ask the receiver what it holds
         * and start workers on the answer; the other has to join that run.
         */
        let (first, second) = tokio::join!(manager.resume("t-1"), manager.resume("t-1"));

        first.expect("the first resume");
        second.expect("the second resume");

        assert_eq!(
            *receiver.status_queries.lock().expect("queries lock"),
            1,
            "a second resume must join the run the first one started, not start another"
        );

        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);

        assert_eq!(
            receiver.received_indices(),
            vec![1, 2],
            "no chunk may be sent twice because two resumes raced"
        );
    }

    /*
     * ----------------------------------------------------------------------
     * Cancelling, and telling the receiver
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn cancelling_a_transfer_tells_the_receiver() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, _path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;

        manager.cancel("t-1").await.expect("cancelling");

        assert_eq!(
            *receiver.cancelled.lock().expect("cancelled lock"),
            1,
            "the receiver holds the bytes, so it has to be told to drop them"
        );
    }

    #[tokio::test]
    async fn cancelling_does_not_depend_on_the_receiver_answering() {
        let scratch = TempDir::new();

        // Nothing is listening on this port: the receiver is gone, or never was.
        let (manager, _store, _path) =
            restored(&scratch, SIZE, CHUNK, &[], "http://127.0.0.1:1").await;

        assert!(
            manager.cancel("t-1").await.is_ok(),
            "a cancellation is the user's, and must not fail because a peer is unreachable"
        );

        assert!(
            manager.status("t-1").is_err(),
            "and the transfer is gone locally all the same"
        );
    }

    /*
     * ----------------------------------------------------------------------
     * What the sender describes to the receiver
     * ----------------------------------------------------------------------
     */

    /*
     * ----------------------------------------------------------------------
     * Streaming: the session does not wait for the digests
     * ----------------------------------------------------------------------
     */

    /// Opening the session must not wait for the hashing pass. The handshake is
    /// made with nothing described, the transfer starts sending, and the
    /// description follows on a second start once it exists.
    ///
    /// That the chunks behind it are really sent before the description is
    /// proved by `scheduler::tests::every_chunk_but_the_last_streams_before_the_digests_are_ready`;
    /// this asserts the sender actually makes that two-start handshake.
    #[tokio::test]
    async fn the_session_opens_before_the_files_are_hashed() {
        if !super::super::DESCRIBE_DIGESTS {
            return;
        }
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _path) = registered(&scratch).await;

        manager.start(metadata(&endpoint)).await.expect("starting");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);

        let starts = receiver.starts.lock().expect("starts lock").clone();

        assert!(
            starts.len() >= 2,
            "the transfer has to open a session and then describe its files, saw {} start(s)",
            starts.len()
        );
        assert!(
            starts[0].is_none(),
            "the session must open before the hashing pass, not after it"
        );
        assert_eq!(
            starts[1]
                .as_ref()
                .map(|expected| &expected["files"][0]["sha256"]),
            Some(&serde_json::Value::String(described_sha256())),
            "and the digests follow on the next start"
        );

        assert_eq!(receiver.received_indices(), vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn a_new_transfer_describes_what_its_files_should_hash_to() {
        if !super::super::DESCRIBE_DIGESTS {
            return;
        }

        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, path) = registered(&scratch).await;

        manager.start(metadata(&endpoint)).await.expect("starting");
        settle(&manager).await;

        let described = receiver
            .described
            .lock()
            .expect("described lock")
            .clone()
            .expect("a new transfer has to describe its files, or nothing can check them");

        assert_eq!(described["transfer_id"], "t-1");

        let file = &described["files"][0];

        assert_eq!(
            file["file_id"],
            receiver.received()[0].0,
            "the same file the chunk headers name"
        );
        assert_eq!(file["relative_path"], "a.bin");
        assert_eq!(file["size"], SIZE);
        assert_eq!(
            file["sha256"],
            described_sha256(),
            "the digest is of the file the sender reads and sends"
        );

        let chunks = file["chunks"].as_array().expect("chunks are listed");

        assert_eq!(chunks.len(), plan(&path, SIZE, CHUNK).len());
        assert_eq!(chunks[0]["length"], 4);
        assert_eq!(chunks[2]["length"], 2, "the tail is a short chunk");
    }

    #[tokio::test]
    async fn a_resume_describes_what_its_files_should_hash_to() {
        if !super::super::DESCRIBE_DIGESTS {
            return;
        }

        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        /*
         * A transfer a previous run started. Nothing about the digests survives
         * in memory — they are derived from the files — so the resume has to
         * work them out again before it opens the session, or the receiver is
         * left checking the file it assembles against an older description, or
         * against nothing at all.
         */
        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");
        settle(&manager).await;

        let described = receiver
            .described
            .lock()
            .expect("described lock")
            .clone()
            .expect("a resume has to describe the files again");

        let file = &described["files"][0];

        assert_eq!(file["file_id"], "f-1");
        assert_eq!(file["sha256"], described_sha256());
        assert_eq!(file["chunks"].as_array().expect("chunks").len(), 3);
    }

    /*
     * ----------------------------------------------------------------------
     * A claim that does not check out costs a resend, not correctness
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn a_receivers_unverifiable_claims_cause_retransmission() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, _path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;

        /*
         * The receiver says it holds everything, but with digests that do not
         * match the sender's bytes — a stale manifest, a reused transfer id, or
         * a receiver that is simply wrong.
         */
        *receiver.report.lock().expect("report lock") = Some(json!({
            "transfer_id": "t-1",
            "files": [{
                "file_id": "f-1",
                "chunks": [
                    { "chunk_index": 0, "chunk_length": 4, "chunk_hash": "00" },
                    { "chunk_index": 1, "chunk_length": 4, "chunk_hash": "11" },
                    { "chunk_index": 2, "chunk_length": 2, "chunk_hash": "22" },
                ],
            }],
        }));

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(
            receiver.received_indices(),
            vec![0, 1, 2],
            "claims that cannot be verified must not skip anything"
        );
    }

    #[tokio::test]
    async fn a_report_for_the_wrong_transfer_causes_a_full_resend() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        let mut report = report_for(&jobs, &[0, 1, 2]).await;

        report["transfer_id"] = json!("t-someone-else");

        *receiver.report.lock().expect("report lock") = Some(report);

        manager.resume("t-1").await.expect("resuming");
        settle(&manager).await;

        assert_eq!(receiver.received_indices(), vec![0, 1, 2]);
    }

    /*
     * ----------------------------------------------------------------------
     * Progress counts what was skipped as much as what was sent
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn progress_reflects_skipped_and_newly_uploaded_chunks() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // Two of the three chunks are already there.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 1]).await);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(
            status.uploaded_chunks, 3,
            "the two skipped chunks count as done; a resume must not report a \
             nearly-finished transfer as nearly empty"
        );
        assert_eq!(
            status.uploaded_bytes, SIZE,
            "and the byte count covers them too"
        );
        assert_eq!(status.total_chunks, 3);
        assert_eq!(status.total_bytes, SIZE);

        assert_eq!(
            receiver.received_indices(),
            vec![2],
            "only chunk 2 was sent"
        );
    }

    #[tokio::test]
    async fn a_resume_reports_the_skipped_chunks_before_it_sends_anything() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // The receiver holds the first two chunks: eight of the ten bytes.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 1]).await);

        manager.resume("t-1").await.expect("resuming");

        let state = manager.get("t-1").expect("the transfer is live");
        let progress = progress::make(&state);

        assert_eq!(
            progress.uploaded_bytes, 8,
            "the chunks being skipped are progress from the moment the resume is accepted"
        );
        assert_eq!(progress.total_bytes, SIZE);
        assert_eq!(progress.percentage, 80.0);
        assert!(
            receiver.received().is_empty(),
            "and none of it has gone over the wire yet"
        );
    }

    #[tokio::test]
    async fn a_half_completed_transfer_resumes_at_half_progress() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        // Two four-byte chunks; the receiver has the first.
        let (manager, _store, path) = restored(&scratch, 8, 4, &[], &endpoint).await;
        let jobs = plan(&path, 8, 4);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");

        let progress = progress::make(&manager.get("t-1").expect("live"));

        assert_eq!(progress.uploaded_bytes, 4);
        assert_eq!(progress.total_bytes, 8);
        assert_eq!(progress.percentage, 50.0);
    }

    #[tokio::test]
    async fn a_finished_transfer_reports_every_byte() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        // One chunk skipped, two sent.
        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");

        assert_eq!(settle(&manager).await.status, TransferStatus::Completed);

        let progress = progress::make(&manager.get("t-1").expect("live"));

        assert_eq!(progress.uploaded_bytes, SIZE);
        assert_eq!(progress.total_bytes, SIZE);
        assert_eq!(progress.percentage, 100.0);
    }

    #[tokio::test]
    async fn a_stale_completed_chunk_does_not_contribute_to_a_restored_transfer() {
        let scratch = TempDir::new();
        let (_receiver, endpoint) = serve_stub().await;

        /*
         * The state file claims chunk 0 of the file — and a chunk 99 the file
         * does not have, as a record written before the plan was rebuilt, or by
         * a build that counted something it should not have, would.
         */
        let (manager, _store, _path) = restored(&scratch, SIZE, CHUNK, &[0, 99], &endpoint).await;

        let status = manager.status("t-1").expect("the transfer is back");

        assert_eq!(status.uploaded_chunks, 1, "only the real chunk counts");
        assert_eq!(status.uploaded_bytes, 4, "and only its bytes");

        let progress = progress::make(&manager.get("t-1").expect("live"));

        assert_eq!(progress.total_bytes, SIZE);
        assert_eq!(progress.percentage, 40.0, "four of the ten bytes");
    }

    #[tokio::test]
    async fn progress_ends_covering_every_chunk() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        // The resume's own response is what a caller sees first.
        let response = manager.resume("t-1").await.expect("resuming");

        assert_eq!(response.total_chunks, 3);
        assert!(
            response.uploaded_chunks <= 3,
            "progress never exceeds the total"
        );

        settle(&manager).await;

        let final_status = manager.status("t-1").expect("status");

        assert_eq!(final_status.uploaded_chunks, 3);
        assert_eq!(final_status.uploaded_bytes, SIZE);
    }

    /*
     * ----------------------------------------------------------------------
     * What the state file says afterwards
     * ----------------------------------------------------------------------
     */

    #[tokio::test]
    async fn the_completed_set_is_replaced_by_what_the_receiver_confirms() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        // The state file claims nothing, but the receiver holds chunk 0.
        let (manager, store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0]).await);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);
        assert_eq!(
            status.uploaded_chunks, 3,
            "every chunk the receiver confirmed counts as done, whether it was sent or skipped"
        );

        /*
         * The status flips before the final write and its cleanup land, so wait
         * for the record: a finished transfer must leave nothing to resume from.
         */
        for _ in 0..250 {
            if store.load("t-1").await.is_none() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(
            store.load("t-1").await.is_none(),
            "a completed transfer's checkpoint is removed"
        );
        assert!(
            store.load_secrets("t-1").expect("secrets").is_none(),
            "and so are its secrets"
        );
    }

    #[tokio::test]
    async fn resuming_a_settled_transfer_sends_nothing_by_itself() {
        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;

        let (manager, _store, path) = restored(&scratch, SIZE, CHUNK, &[], &endpoint).await;
        let jobs = plan(&path, SIZE, CHUNK);

        *receiver.report.lock().expect("report lock") = Some(report_for(&jobs, &[0, 1, 2]).await);

        manager.resume("t-1").await.expect("resuming");
        let status = settle(&manager).await;

        assert_eq!(status.status, TransferStatus::Completed);

        let received_before = receiver.received().len();

        manager.pause("t-1").await.expect("pausing");
        manager.resume("t-1").await.expect("resuming again");

        assert_eq!(
            receiver.received().len(),
            received_before,
            "resuming a transfer with no workers must not send anything by itself"
        );
    }

    /*
     * ----------------------------------------------------------------------
     * A persisted digest plan is a cache, and a changed file invalidates it
     * ----------------------------------------------------------------------
     */

    /// Move a file's modification time forward, the way an edit does.
    fn edited_now(path: &std::path::Path) {
        let later = std::time::SystemTime::now() + Duration::from_secs(30);

        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("opening the source to stamp it")
            .set_modified(later)
            .expect("setting the modification time");
    }

    /// A manager over `store`, with no restore performed yet.
    async fn manager_for(store: Arc<TransferStore>) -> UploadManager {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("an in-memory database");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        UploadManager::new(
            Arc::new(RecordingEventSink::new()),
            std::env::temp_dir().join("vilsend-resume-test-uploads"),
            Arc::new(LocalTransferFileService::new(pool).await),
            tx,
            store,
        )
    }

    #[tokio::test]
    async fn a_resume_re_hashes_a_source_file_that_changed_after_it_was_planned() {
        if !super::super::DESCRIBE_DIGESTS {
            return;
        }

        let scratch = TempDir::new();
        let (receiver, endpoint) = serve_stub().await;
        let path = scratch.path().join("a.bin");

        // The previous run: plan these bytes, and record the stamp it saw.
        std::fs::write(&path, b"xxxxxxxxxx").expect("writing the source");
        let planned_at = record_modified_nanos(&path);

        let source = FileInfo {
            id: "f-1".into(),
            path: path.clone(),
            relative_path: "a.bin".into(),
            size: SIZE,
            modified_nanos: planned_at,
        };

        let stale = integrity::plan("t-1", std::slice::from_ref(&source), CHUNK)
            .await
            .expect("planning");

        // Same length, different bytes, a later stamp: what an edit looks like.
        std::fs::write(&path, b"yyyyyyyyyy").expect("rewriting the source");
        edited_now(&path);

        let store = Arc::new(TransferStore::in_memory(scratch.path().join("state")));

        let mut record = record(&path, SIZE, CHUNK, &[]);
        record.endpoint = endpoint.clone();
        record.files[0].modified_nanos = planned_at;

        store.save(&record).await.expect("saving the record");
        store
            .save_plan("t-1", &stale)
            .await
            .expect("saving the plan");
        store
            .save_secrets(
                "t-1",
                &TransferSecrets {
                    transfer_key: [0x7F; 32],
                    auth_token: "a-token".into(),
                },
            )
            .expect("saving secrets");

        let manager = manager_for(Arc::clone(&store)).await;
        assert_eq!(manager.restore_persisted().await, 1);

        manager.resume("t-1").await.expect("resuming");

        assert_eq!(settle(&manager).await.status, TransferStatus::Completed);

        /*
         * The refreshed stamp has to be kept with the transfer. Otherwise the
         * recomputed plan describes the file correctly, but the record still
         * says the old stamp matched nothing — so the next resume would hash
         * the same unchanged file again.
         */
        let state = manager.get("t-1").expect("the transfer is still known");

        assert_eq!(
            state.files_with_stamps()[0].modified_nanos,
            record_modified_nanos(&path),
            "the stamp the new plan was made against must replace the stale one"
        );
        assert!(
            integrity::plan_is_current(
                "t-1",
                &state.expected().expect("the plan is in memory"),
                &state.files_with_stamps(),
                CHUNK,
            )
            .await,
            "so the plan is reusable on the next resume"
        );

        let described = receiver
            .described
            .lock()
            .expect("described lock")
            .clone()
            .expect("the resume must describe its files");

        assert_eq!(
            described["files"][0]["sha256"],
            crate::transfer::hash::hex(b"yyyyyyyyyy"),
            "a file edited after planning must be described by the bytes it holds now"
        );
    }
}
