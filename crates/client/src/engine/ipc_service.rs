mod kkc;
mod recovery;
mod transport;
mod window;

use super::state::IMEState;
use anyhow::Result;
use recovery::{await_rpc_with_deadline, ServerRecoveryState};
use shared::proto::{
    azookey_service_client::AzookeyServiceClient, window_service_client::WindowServiceClient,
    PerformanceLogRequest,
};
use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tonic::transport::channel::Channel;
use transport::{TransportConnector, TransportLifecycle};

pub(crate) use recovery::{
    is_ipc_permission_denied, is_non_destructive_ipc_error, requires_ipc_recovery,
    InputLedgerSnapshot, IpcDeadlineExceeded,
};
pub(crate) use window::WindowRpcDelivery;

const INPUT_STYLE_ROMAN2KANA: i32 = 0;
const INPUT_STYLE_DIRECT: i32 = 1;
const PIPE_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const SERVER_PIPE_BUSY_TIMEOUT: Duration = Duration::from_millis(750);
const UI_PIPE_BUSY_TIMEOUT: Duration = Duration::ZERO;
const IPC_CONNECT_DEADLINE: Duration = Duration::from_secs(1);
const INPUT_RPC_DEADLINE: Duration = Duration::from_secs(2);
const STATE_RPC_DEADLINE: Duration = Duration::from_secs(1);
const LEARNING_RPC_DEADLINE: Duration = Duration::from_secs(1);
const UI_RPC_DEADLINE: Duration = Duration::from_millis(250);
const PERFORMANCE_RPC_DEADLINE: Duration = Duration::from_millis(100);

static CLIENT_REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static IPC_CONNECTION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static CLIENT_INPUT_TRACE_REQUEST_ID: Cell<Option<u64>> = const { Cell::new(None) };
}

// connect to kkc server
#[derive(Debug, Clone)]
pub struct IPCService {
    connection_id: u64,
    // kkc server client
    azookey_client: AzookeyServiceClient<Channel>,
    // candidate window server client
    window_client: Option<WindowServiceClient<Channel>>,
    window_sync_supported: Option<bool>,
    runtime: Arc<tokio::runtime::Runtime>,
    performance_log_tx: tokio::sync::mpsc::Sender<PerformanceLogRequest>,
    server_session_id: Option<u64>,
    server_reset_recovered: bool,
    recovery: Arc<ServerRecoveryState>,
    transport: Arc<TransportLifecycle>,
    connector: TransportConnector,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextRemoval {
    pub(crate) candidates: Candidates,
    pub(crate) raw_input: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReconversionResult {
    pub(crate) candidates: Candidates,
    pub(crate) selection_index: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Candidates {
    pub context_epoch: u64,
    pub explicit_selection: Option<ExplicitSelection>,
    pub texts: Vec<String>,
    pub sub_texts: Vec<String>,
    pub hiragana: String,
    pub corresponding_count: Vec<i32>,
    pub candidate_ids: Vec<u64>,
    pub canonical_raw_input: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitSelection {
    pub surface: String,
    pub allow_learning: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClauseSnapshotOperation {
    Clear,
    Push,
    Pop,
}

impl ClauseSnapshotOperation {
    fn proto_value(self) -> i32 {
        use shared::proto::CompositionSnapshotOperation;

        match self {
            Self::Clear => CompositionSnapshotOperation::Clear as i32,
            Self::Push => CompositionSnapshotOperation::Push as i32,
            Self::Pop => CompositionSnapshotOperation::Pop as i32,
        }
    }
}

impl Candidates {
    pub(crate) fn is_empty_composition(&self) -> bool {
        self.texts.is_empty()
            && self.sub_texts.is_empty()
            && self.hiragana.is_empty()
            && self.corresponding_count.is_empty()
            && self.candidate_ids.is_empty()
    }

    #[inline]
    fn has_same_composition(&self, other: &Self) -> bool {
        self.texts == other.texts
            && self.sub_texts == other.sub_texts
            && self.hiragana == other.hiragana
            && self.corresponding_count == other.corresponding_count
    }
}

fn next_request_id() -> u64 {
    let counter = CLIENT_REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    (u64::from(std::process::id()) << 32) | (counter & 0xffff_ffff)
}

fn current_or_next_request_id() -> u64 {
    CLIENT_INPUT_TRACE_REQUEST_ID
        .with(|current| current.get())
        .unwrap_or_else(next_request_id)
}

pub(crate) fn current_input_trace_request_id() -> Option<u64> {
    CLIENT_INPUT_TRACE_REQUEST_ID.with(|current| current.get())
}

pub(crate) fn client_performance_log_enabled() -> bool {
    IMEState::performance_log_enabled()
}

fn duration_millis_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn client_performance_start() -> Option<Instant> {
    client_performance_log_enabled().then(Instant::now)
}

#[derive(Debug)]
pub(crate) struct ClientInputTraceGuard {
    request_id: u64,
    previous_request_id: Option<u64>,
}

impl ClientInputTraceGuard {
    pub(crate) fn begin() -> Self {
        let request_id = next_request_id();
        let previous_request_id =
            CLIENT_INPUT_TRACE_REQUEST_ID.with(|current| current.replace(Some(request_id)));
        Self {
            request_id,
            previous_request_id,
        }
    }

    pub(crate) fn request_id(&self) -> u64 {
        self.request_id
    }
}

impl Drop for ClientInputTraceGuard {
    fn drop(&mut self) {
        CLIENT_INPUT_TRACE_REQUEST_ID.with(|current| current.set(self.previous_request_id));
    }
}

impl IPCService {
    /// Cloud ranking is stateless and must never occupy the TSF input thread or recovery ledger.
    pub(crate) fn rerank_candidates_background(
        &self,
        request: shared::proto::RerankCandidatesRequest,
        result: std::sync::mpsc::Sender<Option<usize>>,
    ) -> tokio::task::JoinHandle<()> {
        let mut client = self.azookey_client.clone();
        self.runtime.spawn(async move {
            let mut request = tonic::Request::new(request);
            request.set_timeout(Duration::from_millis(1800));
            let selected = tokio::time::timeout(
                Duration::from_millis(1800),
                client.rerank_candidates(request),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|response| response.into_inner().selected_index)
            .map(|index| index as usize);
            let _ = result.send(selected);
        })
    }

    fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
        // Tonic, ranking and log delivery must progress while the host is idle.
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
    }

    pub fn new() -> Result<Self> {
        let runtime = Arc::new(Self::runtime()?);
        let connection_id = IPC_CONNECTION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let transport = Arc::new(TransportLifecycle::default());

        let server_channel = Self::connect_named_pipe_channel(
            &runtime,
            "http://[::]:50051",
            shared::server_pipe_path()?,
            SERVER_PIPE_BUSY_TIMEOUT,
            Some(transport.clone()),
        )?;
        let window_client = if crate::tsf::candidate_ui::is_active() {
            None
        } else {
            match Self::connect_named_pipe_channel(
                &runtime,
                "http://[::]:50052",
                shared::ui_pipe_path()?,
                UI_PIPE_BUSY_TIMEOUT,
                None,
            ) {
                Ok(ui_channel) => Some(WindowServiceClient::new(ui_channel)),
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "Candidate window IPC is unavailable; continuing without UI connection"
                    );
                    None
                }
            }
        };

        let azookey_client = AzookeyServiceClient::new(server_channel);
        let (performance_log_tx, mut performance_log_rx) =
            tokio::sync::mpsc::channel::<PerformanceLogRequest>(64);
        let mut performance_log_client = azookey_client.clone();
        runtime.spawn(async move {
            while let Some(request) = performance_log_rx.recv().await {
                let mut request = tonic::Request::new(request);
                request.set_timeout(PERFORMANCE_RPC_DEADLINE);
                if let Err(error) = await_rpc_with_deadline(
                    "log_performance",
                    PERFORMANCE_RPC_DEADLINE,
                    performance_log_client.log_performance(request),
                )
                .await
                {
                    tracing::debug!("failed to write client performance log: {error:?}");
                }
            }
        });
        tracing::debug!("Connected to server: {:?}", azookey_client);

        Ok(Self {
            connection_id,
            azookey_client,
            window_client,
            window_sync_supported: None,
            runtime,
            performance_log_tx,
            server_session_id: None,
            server_reset_recovered: false,
            recovery: Arc::new(ServerRecoveryState::default()),
            transport,
            connector: TransportConnector::NamedPipe,
        })
    }

    pub(crate) fn connection_id(&self) -> u64 {
        self.connection_id
    }

    pub(crate) fn context_cache_key(&self) -> (u64, u64) {
        (
            self.connection_id,
            self.recovery.context_epoch.load(Ordering::Acquire),
        )
    }

    fn enqueue_client_performance(
        &self,
        request_id: u64,
        operation: &str,
        stage: &str,
        elapsed: Duration,
        details: String,
    ) {
        let request = PerformanceLogRequest {
            request_id,
            component: "ime".to_string(),
            operation: operation.to_string(),
            stage: stage.to_string(),
            elapsed_ms: duration_millis_u64(elapsed),
            details,
        };

        if let Err(error) = self.performance_log_tx.try_send(request) {
            tracing::debug!("dropped client performance log without blocking input: {error:?}");
        }
    }

    pub(crate) fn log_client_performance(
        &self,
        request_id: u64,
        operation: &str,
        stage: &str,
        elapsed: Duration,
        details: String,
    ) {
        if !client_performance_log_enabled() {
            return;
        }

        self.enqueue_client_performance(request_id, operation, stage, elapsed, details);
    }

    fn log_client_performance_from_start(
        &self,
        start: Option<Instant>,
        request_id: u64,
        operation: &str,
        stage: &str,
        details: impl FnOnce() -> String,
    ) {
        if let Some(start) = start {
            self.enqueue_client_performance(
                request_id,
                operation,
                stage,
                start.elapsed(),
                details(),
            );
        }
    }
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod window_tests;
