use super::*;
use crate::transfer::{
    integrity::ExpectedTransfer,
    manifest::test_support::{expected_file, TempDir},
};
use axum::response::IntoResponse;

fn request_parts(headers: &[(&str, &str)]) -> Parts {
    let mut builder = axum::http::Request::builder();

    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }

    builder.body(()).expect("request").into_parts().0
}

/// The extractor is the receiver's one authorization rule: no header is 401,
/// and the bearer plus `Transfer-Id` are read for the handlers.
#[tokio::test]
async fn an_authorized_transfer_parses_the_bearer_and_transfer_id() {
    let mut parts = request_parts(&[("Authorization", "Bearer a-token"), ("Transfer-Id", "t-1")]);

    let auth = AuthorizedTransfer::from_request_parts(&mut parts, &())
        .await
        .expect("authorized");

    assert_eq!(auth.token.as_deref(), Some("a-token"));
    assert_eq!(auth.transfer_id().expect("transfer id"), "t-1");

    let mut missing = request_parts(&[("Authorization", "Bearer a-token")]);
    let auth = AuthorizedTransfer::from_request_parts(&mut missing, &())
        .await
        .expect("authorized");

    assert_eq!(
        auth.transfer_id().unwrap_err().into_response().status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn a_request_without_authorization_is_refused() {
    let mut parts = request_parts(&[("Transfer-Id", "t-1")]);

    let error = AuthorizedTransfer::from_request_parts(&mut parts, &())
        .await
        .err()
        .expect("refused");

    assert_eq!(error.into_response().status(), StatusCode::UNAUTHORIZED);
}

/// An absent encoding header is the frozen v1 body, and must keep being
/// read as identity rather than assumed to be compressed.
#[test]
fn a_chunk_without_an_encoding_header_is_identity() {
    assert_eq!(
        chunk_encoding(&HeaderMap::new()).expect("no header is identity"),
        ChunkEncoding::Identity
    );
}

#[test]
fn a_known_chunk_encoding_is_read_off_the_header() {
    let mut headers = HeaderMap::new();

    headers.insert(
        compression::CHUNK_ENCODING_HEADER,
        axum::http::HeaderValue::from_static("zstd"),
    );

    assert_eq!(
        chunk_encoding(&headers).expect("zstd is supported"),
        ChunkEncoding::Zstd
    );
}

/// An encoding this build cannot decode must be refused, not written as if
/// it were plaintext.
#[test]
fn an_unknown_chunk_encoding_is_refused() {
    let mut headers = HeaderMap::new();

    headers.insert(
        compression::CHUNK_ENCODING_HEADER,
        axum::http::HeaderValue::from_static("gzip"),
    );

    let error = chunk_encoding(&headers).expect_err("gzip is not a chunk encoding here");

    assert!(error.contains("gzip"), "got: {error}");
}

/// Write a manifest and matching `.part` files, as a receiver that had
/// received `chunks` would have left them.
async fn receive(transfer_dir: &Path, file_id: &str, chunks: &[(u64, &[u8])]) {
    let parts = transfer_dir.join(file_id);

    fs::create_dir_all(&parts).await.expect("mkdir");

    let mut record = manifest::load_or_default(transfer_dir, "t-manifest").await;

    for (index, bytes) in chunks {
        manifest::write_part(&manifest::part_path(&parts, *index), bytes)
            .await
            .expect("writing the part");

        record.record(manifest::ChunkEntry {
            file_id: file_id.to_string(),
            chunk_index: *index,
            chunk_length: bytes.len() as u64,
            chunk_hash: crate::transfer::hash::hex(bytes),
            offset: None,
            written_nanos: None,
        });
    }

    manifest::store(transfer_dir, &record)
        .await
        .expect("storing");
}

/*
 * ----------------------------------------------------------------------
 * What a recovered manifest is worth as progress
 * ----------------------------------------------------------------------
 */

#[tokio::test]
async fn a_recovered_transfer_counts_the_chunks_it_already_has() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"abcd"), (1, b"efgh")]).await;

    let record = manifest::load_or_default(&dir, "t-manifest").await;

    assert_eq!(
        recovered_progress(&record, &dir).await,
        (8, 2),
        "a session that resumes opens with the bytes it already holds, not at zero"
    );
}

#[tokio::test]
async fn a_manifest_entry_the_bytes_no_longer_back_is_not_progress() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"abcd"), (1, b"efgh")]).await;

    let record = manifest::load_or_default(&dir, "t-manifest").await;

    // The file the entry describes is gone — a restart into a directory
    // that was cleaned under it, say.
    fs::remove_file(manifest::part_path(&dir.join("f-1"), 0))
        .await
        .expect("removing the part");

    assert_eq!(
        recovered_progress(&record, &dir).await,
        (4, 1),
        "an entry with no bytes behind it contributes nothing"
    );
}

#[tokio::test]
async fn a_manifest_entry_whose_bytes_changed_is_not_progress() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    // Two chunks, so that dropping the bad one still leaves the good one to
    // account for.
    receive(&dir, "f-1", &[(0, b"abcd"), (1, b"efgh")]).await;

    let record = manifest::load_or_default(&dir, "t-manifest").await;

    // Same length, different bytes: only the digest can tell the two apart.
    manifest::write_part(&manifest::part_path(&dir.join("f-1"), 0), b"wxyz")
        .await
        .expect("rewriting the part");

    assert_eq!(
        recovered_progress(&record, &dir).await,
        (4, 1),
        "the chunk whose bytes changed is not progress; the other one still is"
    );
}

#[tokio::test]
async fn a_transfer_with_nothing_recovered_opens_at_zero() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    let record = manifest::load_or_default(&dir, "t-manifest").await;

    assert_eq!(recovered_progress(&record, &dir).await, (0, 0));
}

/*
 * ----------------------------------------------------------------------
 * The file that is published is the file the sender described
 * ----------------------------------------------------------------------
 */

/// A three-chunk file written as parts, with a manifest recording what
/// arrived and the sender's description of what it should have been.
async fn received(scratch: &TempDir, file_id: &str) -> (manifest::Manifest, PathBuf) {
    let chunks: Vec<(u64, &'static [u8])> = vec![(0, b"abcd"), (1, b"efgh"), (2, b"ij")];

    let transfer_dir = scratch.transfer_dir();
    let parts = transfer_dir.join(file_id);

    fs::create_dir_all(&parts).await.expect("mkdir");

    let mut record = manifest::Manifest::new("t-manifest");

    for (index, bytes) in &chunks {
        manifest::write_part(&manifest::part_path(&parts, *index), bytes)
            .await
            .expect("writing a part");

        record.record(manifest::ChunkEntry {
            file_id: file_id.to_string(),
            chunk_index: *index,
            chunk_length: bytes.len() as u64,
            chunk_hash: crate::transfer::hash::hex(bytes),
            offset: None,
            written_nanos: None,
        });
    }

    record.expected = Some(ExpectedTransfer {
        transfer_id: "t-manifest".into(),
        files: vec![expected_file(file_id, &chunks)],
    });

    (record, transfer_dir)
}

/// Rewrite one chunk on disk and record it, so the receiver's own per-chunk
/// check has nothing to object to and only the sender's digests can tell.
async fn silently_replace(record: &mut manifest::Manifest, parts: &Path, index: u64) {
    let bytes: &[u8] = b"WXYZ";

    manifest::write_part(&manifest::part_path(parts, index), bytes)
        .await
        .expect("rewriting the part");

    record.record(manifest::ChunkEntry {
        file_id: "f-1".into(),
        chunk_index: index,
        chunk_length: bytes.len() as u64,
        chunk_hash: crate::transfer::hash::hex(bytes),
        offset: None,
        written_nanos: None,
    });
}

#[tokio::test]
async fn an_assembled_file_that_matches_the_sender_is_published() {
    let scratch = TempDir::new();
    let (mut record, transfer_dir) = received(&scratch, "f-1").await;
    let destination = scratch.path().join("out").join("a.bin");

    let outcome = assemble_and_publish(&mut record, &transfer_dir, "f-1", 3, &destination)
        .await
        .expect("assembling");

    assert_eq!(outcome, Assembly::Published);
    assert_eq!(
        fs::read(&destination).await.expect("reading the result"),
        b"abcdefghij"
    );
    assert_eq!(record.chunks.len(), 3, "nothing had to be dropped");
}

#[tokio::test]
async fn a_chunk_that_changed_after_it_was_recorded_fails_the_final_check() {
    let scratch = TempDir::new();
    let (mut record, transfer_dir) = received(&scratch, "f-1").await;
    let destination = scratch.path().join("out").join("a.bin");

    silently_replace(&mut record, &transfer_dir.join("f-1"), 1).await;

    let outcome = assemble_and_publish(&mut record, &transfer_dir, "f-1", 3, &destination)
        .await
        .expect("assembling");

    assert_eq!(
        outcome,
        Assembly::Rejected { chunks: vec![1] },
        "the sender's digests are the only thing that can name this chunk"
    );

    assert!(
        !destination.exists(),
        "a file that failed its check must not be left where it looks delivered"
    );

    assert_eq!(record.chunks.len(), 2, "the chunk behind it is dropped");

    let persisted = manifest::load(&transfer_dir)
        .await
        .expect("reading")
        .expect("the manifest is there");

    assert_eq!(
        persisted.chunks.len(),
        2,
        "and the verdict is written down, so a resume asks for it again"
    );
}

#[tokio::test]
async fn a_retransmitted_chunk_can_complete_the_file() {
    let scratch = TempDir::new();
    let (mut record, transfer_dir) = received(&scratch, "f-1").await;
    let destination = scratch.path().join("out").join("a.bin");
    let parts = transfer_dir.join("f-1");

    silently_replace(&mut record, &parts, 1).await;

    assert!(
        matches!(
            assemble_and_publish(&mut record, &transfer_dir, "f-1", 3, &destination)
                .await
                .expect("assembling"),
            Assembly::Rejected { .. }
        ),
        "the first attempt has to fail"
    );

    // The sender sends that one chunk again, and this time it is the right
    // one: the chunk the discard removed is exactly the chunk re-written.
    manifest::write_part(&manifest::part_path(&parts, 1), b"efgh")
        .await
        .expect("writing the part again");

    record.record(manifest::ChunkEntry {
        file_id: "f-1".into(),
        chunk_index: 1,
        chunk_length: 4,
        chunk_hash: crate::transfer::hash::hex(b"efgh"),
        offset: None,
        written_nanos: None,
    });

    let outcome = assemble_and_publish(&mut record, &transfer_dir, "f-1", 3, &destination)
        .await
        .expect("assembling");

    assert_eq!(outcome, Assembly::Published);
    assert_eq!(
        fs::read(&destination).await.expect("reading the result"),
        b"abcdefghij"
    );
}

#[tokio::test]
async fn the_senders_digests_still_apply_after_a_restart() {
    let scratch = TempDir::new();
    let (record, transfer_dir) = received(&scratch, "f-1").await;
    let destination = scratch.path().join("out").join("a.bin");

    // What a restart leaves behind: the manifest on disk, nothing in memory.
    manifest::store(&transfer_dir, &record)
        .await
        .expect("storing");

    let mut reloaded = manifest::load(&transfer_dir)
        .await
        .expect("reading")
        .expect("the manifest is there");

    silently_replace(&mut reloaded, &transfer_dir.join("f-1"), 2).await;

    let outcome = assemble_and_publish(&mut reloaded, &transfer_dir, "f-1", 3, &destination)
        .await
        .expect("assembling");

    assert_eq!(
        outcome,
        Assembly::Rejected { chunks: vec![2] },
        "the digests came back with the manifest, so the check still holds"
    );
    assert!(!destination.exists());
}

/*
 * ----------------------------------------------------------------------
 * A cancellation outlives the process that made it
 * ----------------------------------------------------------------------
 */

#[tokio::test]
async fn a_cancelled_transfer_is_not_resurrected_by_a_restart() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"abcd"), (1, b"efgh")]).await;

    // A receiver that had forgotten everything would still know this one
    // from the manifest on disk — which is exactly what has to go.
    assert!(
        resume_state("t-manifest", false, &dir).await.is_ok(),
        "the transfer is known before it is cancelled"
    );

    cleanup::remove_transfer(scratch.path(), "t-manifest")
        .await
        .expect("cancelling");

    assert!(!dir.exists(), "the manifest and the parts go together");

    let error = resume_state("t-manifest", false, &dir)
        .await
        .expect_err("a cancelled transfer is not one to resume");

    assert_eq!(
        axum::response::IntoResponse::into_response(error).status(),
        StatusCode::NOT_FOUND,
        "nothing in memory and nothing on disk is nothing to resume from"
    );
}

#[tokio::test]
async fn sweeping_forgets_what_it_removes() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"abcd")]).await;

    let manifests = tokio::sync::Mutex::new(HashMap::from([(
        "t-manifest".to_string(),
        Arc::new(tokio::sync::Mutex::new(
            manifest::load_or_default(&dir, "t-manifest").await,
        )),
    )]));
    let keys = tokio::sync::RwLock::new(HashMap::from([("t-manifest".to_string(), [7u8; 32])]));

    let ttl = Duration::from_secs(60);

    let removed = sweep_abandoned(
        scratch.path(),
        &HashSet::new(),
        ttl,
        SystemTime::now() + ttl + Duration::from_secs(1),
        &manifests,
        &keys,
    )
    .await;

    assert_eq!(removed, vec!["t-manifest"]);
    assert!(!dir.exists());

    assert!(
        manifests.lock().await.is_empty(),
        "a cached manifest would have the receiver claiming chunks it no longer holds"
    );
    assert!(
        keys.read().await.is_empty(),
        "and a key for a transfer that is gone is worth nothing"
    );
}

#[tokio::test]
async fn sweeping_leaves_a_transfer_that_is_still_running() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"abcd")]).await;

    let manifests = tokio::sync::Mutex::new(HashMap::from([(
        "t-manifest".to_string(),
        Arc::new(tokio::sync::Mutex::new(
            manifest::load_or_default(&dir, "t-manifest").await,
        )),
    )]));
    let keys = tokio::sync::RwLock::new(HashMap::from([("t-manifest".to_string(), [7u8; 32])]));

    let ttl = Duration::from_secs(60);
    let active: HashSet<String> = ["t-manifest".to_string()].into_iter().collect();

    let removed = sweep_abandoned(
        scratch.path(),
        &active,
        ttl,
        SystemTime::now() + ttl + Duration::from_secs(1),
        &manifests,
        &keys,
    )
    .await;

    assert!(removed.is_empty());
    assert!(
        dir.exists(),
        "a live transfer is not swept, however old it looks"
    );
    assert_eq!(manifests.lock().await.len(), 1);
    assert_eq!(keys.read().await.len(), 1);
}

#[tokio::test]
async fn a_chunk_whose_bytes_were_lost_is_dropped_rather_than_waited_for() {
    let scratch = TempDir::new();
    let (mut record, transfer_dir) = received(&scratch, "f-1").await;
    let destination = scratch.path().join("out").join("a.bin");
    let parts = transfer_dir.join("f-1");

    fs::remove_file(manifest::part_path(&parts, 1))
        .await
        .expect("removing the part");

    /*
     * The chunk was recorded, so the gate is satisfied and the full check
     * runs. The gate asks whether every chunk arrived, not whether it is
     * still on disk: a chunk that arrived and then went missing is one the
     * sender believes it has delivered, and waiting for it to be sent again
     * would be waiting forever.
     */
    assert!(manifest::all_chunks_recorded(&record, "f-1", 3));

    let verification = manifest::verify_and_prune(&mut record, &parts, "f-1", 3).await;

    assert!(!verification.complete, "the file is not whole");
    assert!(
        verification.pruned,
        "and the entry goes, which is what makes a resume ask for it again"
    );
    assert!(
        !manifest::all_chunks_recorded(&record, "f-1", 3),
        "so the file cannot be called complete"
    );

    assert!(
        assemble_and_publish(&mut record, &transfer_dir, "f-1", 3, &destination)
            .await
            .is_err(),
        "and nothing is published from a file that is missing a chunk"
    );

    assert!(!destination.exists());
}

#[tokio::test]
async fn an_unknown_transfer_is_not_found() {
    let scratch = TempDir::new();

    // No live session and nothing on disk: the receiver has never heard of
    // it. `NOT_FOUND` is what the chunk path already answers for a transfer
    // it holds no state for.
    let result = resume_state("t-nobody", false, &scratch.transfer_dir()).await;

    let error = result.expect_err("an unknown transfer must not report");

    assert!(error.to_string().contains("t-nobody"), "got: {error}");
    assert_eq!(
        axum::response::IntoResponse::into_response(error).status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_live_transfer_with_no_chunks_reports_empty_completion() {
    let scratch = TempDir::new();

    // A session exists but nothing has arrived yet.
    let report = resume_state("t-manifest", true, &scratch.transfer_dir())
        .await
        .expect("a live transfer is known");

    assert_eq!(report.transfer_id, "t-manifest");
    assert!(
        report.files.is_empty(),
        "nothing received must be an empty report, not an error"
    );
}

#[tokio::test]
async fn a_transfer_restarted_with_a_manifest_is_known() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"chunk zero".as_slice())]).await;

    // Not live — this is the state after the receiver restarted, with only
    // the manifest on disk to go on.
    let report = resume_state("t-manifest", false, &dir)
        .await
        .expect("a manifest on disk makes the transfer known");

    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].file_id, "f-1");
}

#[tokio::test]
async fn completed_chunks_are_reported_with_everything_a_sender_needs() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(
        &dir,
        "f-1",
        &[(0, b"chunk zero".as_slice()), (1, b"chunk one".as_slice())],
    )
    .await;
    receive(&dir, "f-2", &[(0, b"other file".as_slice())]).await;

    let report = resume_state("t-manifest", true, &dir).await.expect("known");

    assert_eq!(report.files.len(), 2);

    let first = report
        .files
        .iter()
        .find(|file| file.file_id == "f-1")
        .expect("f-1 reported");

    assert_eq!(first.chunks.len(), 2);
    assert_eq!(first.chunks[0].chunk_index, 0);
    assert_eq!(first.chunks[0].chunk_length, 10);
    assert_eq!(
        first.chunks[0].chunk_hash,
        crate::transfer::hash::hex(b"chunk zero")
    );
    assert_eq!(first.chunks[1].chunk_index, 1);
}

#[tokio::test]
async fn stale_chunks_are_not_reported() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(
        &dir,
        "f-1",
        &[(0, b"chunk zero".as_slice()), (1, b"chunk one!".as_slice())],
    )
    .await;

    // The bytes behind chunk 1 change after the manifest recorded them.
    fs::write(manifest::part_path(&dir.join("f-1"), 1), b"CHUNK ONE!")
        .await
        .expect("altering the part");

    let report = resume_state("t-manifest", true, &dir).await.expect("known");

    assert_eq!(
        report.files[0].chunks.len(),
        1,
        "a chunk that no longer verifies must not be offered as held"
    );
    assert_eq!(report.files[0].chunks[0].chunk_index, 0);
}

#[tokio::test]
async fn the_report_carries_no_chunk_data() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(&dir, "f-1", &[(0, b"chunk zero".as_slice())]).await;

    let report = resume_state("t-manifest", true, &dir).await.expect("known");

    // Serialising is the contract: the response must describe chunks
    // without carrying a single byte of them.
    let json = serde_json::to_string(&report).expect("serialise");

    assert!(!json.contains("chunk zero"), "no chunk bytes in the report");

    let value: serde_json::Value = serde_json::from_str(&json).expect("parse");

    assert_eq!(value["transfer_id"], "t-manifest");
    assert_eq!(value["files"][0]["file_id"], "f-1");
    assert_eq!(value["files"][0]["chunks"][0]["chunk_index"], 0);
    assert_eq!(value["files"][0]["chunks"][0]["chunk_length"], 10);
    assert_eq!(
        value["files"][0]["chunks"][0]["chunk_hash"],
        crate::transfer::hash::hex(b"chunk zero")
    );
}

#[tokio::test]
async fn a_transfer_restart_reports_the_same_chunks() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    receive(
        &dir,
        "f-1",
        &[(0, b"chunk zero".as_slice()), (1, b"chunk one".as_slice())],
    )
    .await;

    // Before the restart: the session is live.
    let before = resume_state("t-manifest", true, &dir).await.expect("live");

    // After: nothing in memory, and the same answer must come off disk.
    let after = resume_state("t-manifest", false, &dir)
        .await
        .expect("known");

    assert_eq!(
        serde_json::to_value(&after).expect("serialise"),
        serde_json::to_value(&before).expect("serialise"),
        "the resume report must be identical across a restart"
    );
}

#[tokio::test]
async fn an_unreadable_manifest_reports_nothing_rather_than_failing() {
    let scratch = TempDir::new();
    let dir = scratch.transfer_dir();

    fs::create_dir_all(&dir).await.expect("mkdir");
    fs::write(manifest::manifest_path(&dir), b"not json")
        .await
        .expect("writing a corrupt manifest");

    // The transfer existed — there is a manifest — so it is not unknown.
    // The honest answer is that nothing is verified.
    let report = resume_state("t-manifest", false, &dir)
        .await
        .expect("a transfer with a manifest is known");

    assert!(report.files.is_empty());
}

/// The receiver's own interruption has to outlive a refetch and a restart:
/// the control plane keeps the transfer at its old status, so this set is
/// what puts it back in the list.
#[tokio::test]
async fn an_interrupted_transfer_is_remembered_across_a_restart() {
    struct Host(PathBuf);

    impl ReceiverHost for Host {
        fn downloads_root(&self) -> Result<PathBuf, String> {
            Ok(self.0.clone())
        }

        fn available_space(&self, _path: &Path) -> Result<u64, String> {
            Ok(u64::MAX)
        }

        fn device_private_key(&self) -> Result<String, String> {
            Ok(String::new())
        }

        fn device_public_key(&self) -> Result<String, String> {
            Ok(String::new())
        }
    }

    let scratch = TempDir::new();
    let root = scratch.path().to_path_buf();

    let state = ReceiverState::new(
        Arc::new(Host(root.join("downloads"))),
        Arc::new(vilsend_core::RecordingEventSink::new()),
        root.clone(),
    );

    state.mark_interrupted("t-1").await;

    assert_eq!(state.interrupted_transfers().await, vec!["t-1".to_owned()]);

    let restarted = ReceiverState::new(
        Arc::new(Host(root.join("downloads"))),
        Arc::new(vilsend_core::RecordingEventSink::new()),
        root,
    );

    assert_eq!(
        restarted.interrupted_transfers().await,
        vec!["t-1".to_owned()],
        "a restart must not forget what the receiver stopped"
    );

    restarted.clear_interrupted("t-1").await;

    assert!(restarted.interrupted_transfers().await.is_empty());
}
