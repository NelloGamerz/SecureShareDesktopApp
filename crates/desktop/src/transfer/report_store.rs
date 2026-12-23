use crate::models::transfer::TransferStatus;
use crate::transfer::manager::DESCRIBE_DIGESTS;
use crate::transfer::persist::TransferStore;
use crate::transfer::state::UploadState;
use crate::transfer::{network_report, report};
use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
};

/// Writes this manager's reports: the live network report and the one
/// performance report a transfer leaves behind.
///
/// Reports are history, not state: a write that fails is logged and dropped,
/// and never fails a transfer.
#[derive(Clone)]
pub(crate) struct ReportStore {
    dir: PathBuf,
}

impl ReportStore {
    pub(crate) fn new(store: &TransferStore) -> Self {
        Self {
            dir: store.reports_dir(),
        }
    }

    /// Refresh the network report: the paths from the start request plus how
    /// far the transfer has got.
    ///
    /// Best effort — it is history, not state, and a transfer must not fail
    /// over a file it cannot write.
    pub(crate) async fn write_network_report(&self, state: &Arc<UploadState>) {
        let status = state.status.lock().expect("status lock poisoned").clone();

        let report = {
            let mut report = state
                .network_report
                .lock()
                .expect("network report lock poisoned");

            report.update(
                report::status_name(status),
                state.uploaded_bytes.load(Ordering::Relaxed),
                state.total_bytes,
                state.uploaded_chunks.load(Ordering::Relaxed),
                state.total_chunks,
            );

            report.clone()
        };

        if let Err(error) = network_report::write(&self.dir, &report).await {
            tracing::warn!(
                transfer_id = %state.transfer_id,
                %error,
                "could not write the network report"
            );
        }
    }

    /// Write this transfer's performance report, once.
    ///
    /// The telemetry is what makes it exactly once: whichever terminal path
    /// arrives first wins, and the rest are no-ops. A report that cannot be
    /// written is logged and dropped — it is history, not state, and a transfer
    /// must not fail over it.
    pub(crate) async fn finalize_report(
        &self,
        state: &Arc<UploadState>,
        status: TransferStatus,
        cancellation_reason: Option<String>,
        failure_stage: Option<String>,
        failure_reason: Option<String>,
        recovered: bool,
    ) {
        // The terminal status is already set by every caller, so this is the
        // file's last word on the transfer.
        self.write_network_report(state).await;

        let chunk_size = state.chunk_size.max(1) as u64;

        let files = state
            .files
            .iter()
            .map(|file| report::FileDescriptor {
                file_id: file.id.clone(),
                relative_path: Some(file.relative_path.clone()),
                size: file.size,
                expected_chunks: file.size.div_ceil(chunk_size).max(1),
            })
            .collect();

        let phases = state.phases.lock().expect("phases lock poisoned").clone();

        let finish = report::Finish {
            transfer_id: state.transfer_id.clone(),
            status,
            total_bytes: state.total_bytes,
            completed_bytes: state.uploaded_bytes.load(Ordering::Relaxed),
            total_chunks: state.total_chunks,
            completed_chunks: state.uploaded_chunks.load(Ordering::Relaxed),
            files,
            retries: state.retry_count.load(Ordering::Relaxed) as u64,
            failure_stage,
            failure_reason,
            cancellation_reason,
            phases,
            unavailable: vec![
                "phases.final_assembly_seconds (the sender does not assemble)".into(),
                "phases.verification_seconds (the sender does not verify the receiver's file)"
                    .into(),
                "phases.publication_seconds (the receiver publishes the file)".into(),
                "resources are process-wide; concurrent transfers share them".into(),
            ],
            recovered,
        };

        state
            .report
            .finalize(
                &self.dir,
                finish,
                crate::transfer::session::COMPRESSION_ENABLED,
                DESCRIBE_DIGESTS,
            )
            .await;
    }

    /// Write a terminal transfer's report from what a restart restored, when
    /// the live one never reached the disk.
    pub(crate) async fn recover_report(&self, state: &Arc<UploadState>) {
        let path = report::report_path(&self.dir, &state.transfer_id);

        if tokio::fs::metadata(&path).await.is_ok() {
            return;
        }

        let status = state.status.lock().expect("status lock poisoned").clone();

        self.finalize_report(state, status, None, None, None, true)
            .await;
    }
}
