//! A headless loopback benchmark for the transfer path.
//!
//! Runs the real receiver (`writer::router`) on a loopback socket and the real
//! sender (`UploadManager`, with the real HTTP client, chunker and encryptor)
//! against it in one process: no Tauri, no webview, no network between them
//! except `127.0.0.1`. Whatever throughput this measures is the app's, not the
//! link's.
//!
//! The only doubles are the receiver's [`ReceiverHost`] — a directory, unlimited
//! space and a key pair this process made up — and an in-memory SQLite for the
//! sender's file registry, exactly as `resumability_tests` does it.
//!
//! Driven by `examples/loopback.rs`; not used by the application.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::mpsc;
use vilsend_core::RecordingEventSink;

use crate::{
    models::{
        file_info::FileInfo,
        transfer::{
            ConnectionType, LocalTransferFile, TransferMetadata, TransferStatus,
            TransferStatusResponse,
        },
    },
    services::{
        generate_device_keypair::{generate_device_keypair, DeviceKeyPair},
        local_transfer_file_service::LocalTransferFileService,
    },
    transfer::{
        manager::UploadManager,
        persist::{InMemorySecretStore, TransferStore},
        report, scanner,
        writer::{self, ReceiverHost, ReceiverState},
    },
};

/// How long a benchmark transfers before giving up.
const TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// What to send, and how.
#[derive(Debug, Clone)]
pub struct LoopbackConfig {
    /// The file (or directory) to send.
    pub source: PathBuf,
    /// Requested chunk size. The receiver may clamp it.
    pub chunk_size: usize,
    /// Chunks in flight.
    pub concurrency: usize,
    /// `0` binds an ephemeral port.
    pub port: u16,
    /// Where the receiver's staging, the sender's state and the delivered file
    /// live. `None` uses a fresh directory under the system temp.
    pub data_dir: Option<PathBuf>,
}

/// One measured phase of a chunk, from the sender's report.
#[derive(Debug, Clone)]
pub struct Phase {
    pub name: &'static str,
    pub share_percent: Option<f64>,
    pub total_seconds: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
}

/// Everything the benchmark measured.
#[derive(Debug)]
pub struct LoopbackResult {
    pub endpoint: String,
    pub transfer_id: String,
    pub bytes: u64,
    pub chunks: u64,
    pub retries: u64,
    /// Wall clock from `start` to the terminal status, including the handshake.
    pub wall_seconds: f64,
    pub wall_mib_s: f64,
    /// The chunk size the transfer actually planned. The sender clamps a
    /// requested size to [`crate::transfer::constants::MAX_PLANNED_CHUNK_SIZE`]
    /// and to what the receiver accepts.
    pub effective_chunk_size: Option<u64>,
    /// The sender's own window: acknowledged bytes over the upload window.
    pub report_mib_s: Option<f64>,
    pub chunk_latency: Option<Phase>,
    pub breakdown: Vec<Phase>,
    pub dominant: Option<String>,
    pub report_path: PathBuf,
}

/// The receiver's world: one output directory, room to spare, a made-up key.
struct BenchHost {
    downloads: PathBuf,
    device: DeviceKeyPair,
}

impl ReceiverHost for BenchHost {
    fn downloads_root(&self) -> Result<PathBuf, String> {
        Ok(self.downloads.clone())
    }

    fn available_space(&self, _path: &Path) -> Result<u64, String> {
        Ok(u64::MAX)
    }

    fn device_private_key(&self) -> Result<String, String> {
        Ok(self.device.private_key.clone())
    }

    fn device_public_key(&self) -> Result<String, String> {
        Ok(self.device.public_key.clone())
    }
}

/// Run one loopback transfer and wait for it to finish.
pub async fn run(config: LoopbackConfig) -> Result<LoopbackResult, String> {
    let root = config.data_dir.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("vilsend-loopback-{}", std::process::id()))
    });

    let downloads = root.join("downloads");
    let uploads = root.join("upload");
    let sender_state = root.join("sender-state");
    let receiver_root = root.join("receiver");

    for dir in [&downloads, &uploads, &sender_state, &receiver_root] {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    }

    let transfer_id = format!("loopback-{}", std::process::id());

    let host = Arc::new(BenchHost {
        downloads: downloads.clone(),
        device: generate_device_keypair(),
    });

    let receiver = ReceiverState::new(host, Arc::new(RecordingEventSink::new()), receiver_root);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", config.port))
        .await
        .map_err(|error| format!("could not bind the receiver: {error}"))?;

    let address = listener
        .local_addr()
        .map_err(|error| format!("could not read the bound address: {error}"))?;

    let endpoint = format!("http://{address}");

    let server = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, writer::router(receiver)).await {
            eprintln!("receiver stopped: {error}");
        }
    });

    let outcome = benchmark_send(&config, &transfer_id, &endpoint, &uploads, &sender_state).await;

    server.abort();

    outcome
}

async fn benchmark_send(
    config: &LoopbackConfig,
    transfer_id: &str,
    endpoint: &str,
    uploads: &Path,
    sender_state: &Path,
) -> Result<LoopbackResult, String> {
    let files = scanner::scan(&[config.source.to_string_lossy().into_owned()])
        .await
        .map_err(|error| format!("could not scan the source: {error}"))?;

    if files.is_empty() {
        return Err("the source contains no files".into());
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .map_err(|error| format!("could not open the sender's registry: {error}"))?;

    let local_files = Arc::new(LocalTransferFileService::new(pool).await);

    for file in &files {
        register_file(&local_files, transfer_id, file).await?;
    }

    // The manager sends progress events here; nothing in the benchmark reads
    // them, but the channel has to stay open for the send to work.
    let (events, _events_rx) = mpsc::unbounded_channel();

    let store = Arc::new(TransferStore::new(
        sender_state.to_path_buf(),
        Arc::new(InMemorySecretStore::new()),
    ));

    let manager = UploadManager::new(
        Arc::new(RecordingEventSink::new()),
        uploads.to_path_buf(),
        local_files,
        events,
        Arc::clone(&store),
    );

    let metadata = TransferMetadata {
        transfer_id: transfer_id.to_owned(),
        receiver_public_key: String::new(),
        network_type: ConnectionType::Lan,
        endpoint: endpoint.to_owned(),
        fallback_endpoint: None,
        auth_token: "loopback".into(),
        sender_auth_token: None,
        chunk_size: Some(config.chunk_size),
        concurrency: Some(config.concurrency),
        max_retries: Some(2),
        transport: None,
        transport_manifest: None,
    };

    let started = Instant::now();

    manager
        .start(metadata)
        .await
        .map_err(|error| format!("the sender refused the transfer: {error}"))?;

    let status = wait_for_terminal(&manager, transfer_id).await?;

    let wall_seconds = started.elapsed().as_secs_f64();

    if !matches!(status.status, TransferStatus::Completed) {
        return Err(format!(
            "the transfer ended as {:?} after {wall_seconds:.1}s ({} of {} chunks)",
            status.status, status.uploaded_chunks, status.total_chunks
        ));
    }

    let report_path = report::report_path(&store.reports_dir(), transfer_id);

    let report = wait_for_report(&report_path).await;

    let wall_mib_s = if wall_seconds > 0.0 {
        status.uploaded_bytes as f64 / wall_seconds / (1024.0 * 1024.0)
    } else {
        0.0
    };

    let mut result = LoopbackResult {
        endpoint: endpoint.to_owned(),
        transfer_id: transfer_id.to_owned(),
        bytes: status.uploaded_bytes,
        chunks: status.total_chunks,
        retries: u64::from(status.retry_count),
        wall_seconds,
        wall_mib_s,
        effective_chunk_size: None,
        report_mib_s: None,
        chunk_latency: None,
        breakdown: Vec::new(),
        dominant: None,
        report_path: report_path.clone(),
    };

    if let Some(report) = report {
        result.report_mib_s = report["throughput"]["mib_s"].as_f64();
        result.effective_chunk_size = report["files"]
            .as_array()
            .and_then(|files| files.first())
            .and_then(|file| {
                let size = file["size_bytes"].as_u64()?;
                let chunks = file["chunks"].as_u64()?.max(1);

                Some(size.div_ceil(chunks))
            });
        result.chunk_latency = phase_of("chunk_latency", &report["chunk_latency"]);
        result.dominant = report["chunk_breakdown"]["dominant"]
            .as_str()
            .map(str::to_owned);

        for name in [
            "read",
            "compress",
            "encrypt",
            "encrypt_cpu",
            "http",
            "recv_lock_wait",
            "recv_part_write",
            "recv_journal",
            "recv_accept",
        ] {
            if let Some(phase) = phase_of(name, &report["chunk_breakdown"][name]) {
                result.breakdown.push(phase);
            }
        }
    }

    Ok(result)
}

async fn register_file(
    local_files: &LocalTransferFileService,
    transfer_id: &str,
    file: &FileInfo,
) -> Result<(), String> {
    local_files
        .insert(LocalTransferFile {
            transfer_id: transfer_id.to_owned(),
            file_path: file.path.to_string_lossy().into_owned(),
            file_name: file.relative_path.clone(),
            file_size: file.size,
        })
        .await
        .map_err(|error| format!("could not register {}: {error}", file.path.display()))
}

async fn wait_for_terminal(
    manager: &UploadManager,
    transfer_id: &str,
) -> Result<TransferStatusResponse, String> {
    let deadline = Instant::now() + TIMEOUT;

    loop {
        let status = manager
            .status(transfer_id)
            .map_err(|error| format!("the sender lost the transfer: {error}"))?;

        if matches!(
            status.status,
            TransferStatus::Completed
                | TransferStatus::Failed
                | TransferStatus::Interrupted
                | TransferStatus::Cancelled
        ) {
            return Ok(status);
        }

        if Instant::now() >= deadline {
            return Err(format!(
                "the transfer did not finish in {}s",
                TIMEOUT.as_secs()
            ));
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The terminal status is set before the report is written, so the caller can
/// observe `Completed` while the file is still missing.
async fn wait_for_report(path: &Path) -> Option<serde_json::Value> {
    for _ in 0..500 {
        if let Ok(bytes) = tokio::fs::read(path).await {
            return serde_json::from_slice(&bytes).ok();
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    None
}

fn phase_of(name: &'static str, value: &serde_json::Value) -> Option<Phase> {
    if !value.is_object() {
        return None;
    }

    // `chunk_latency` is a bare `LatencySummary`; the breakdown entries nest it
    // under `latency`.
    let p50_ms = value["p50_ms"]
        .as_f64()
        .or_else(|| value["latency"]["p50_ms"].as_f64());
    let p95_ms = value["p95_ms"]
        .as_f64()
        .or_else(|| value["latency"]["p95_ms"].as_f64());

    Some(Phase {
        name,
        share_percent: value["share_percent"].as_f64(),
        total_seconds: value["total_seconds"].as_f64(),
        p50_ms,
        p95_ms,
    })
}
