use super::{
    recovery::ServerRecoveryState,
    transport::{TransportConnector, TransportLifecycle},
    AzookeyServiceClient, Channel, IPCService, PerformanceLogRequest, WindowServiceClient,
};
use std::{
    convert::Infallible,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll},
};
use tonic::codegen::{http, Service};
use tonic::transport::Endpoint;

struct Incoming(tokio::net::TcpListener);

impl tonic::codegen::tokio_stream::Stream for Incoming {
    type Item = std::io::Result<tokio::net::TcpStream>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0
            .poll_accept(cx)
            .map(|result| Some(result.map(|(stream, _)| stream)))
    }
}

pub(super) fn spawn_local_grpc_server<S>(
    runtime: &tokio::runtime::Runtime,
    service: S,
) -> (
    Channel,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
)
where
    S: Service<
            http::Request<tonic::body::BoxBody>,
            Response = http::Response<tonic::body::BoxBody>,
            Error = Infallible,
        > + tonic::server::NamedService
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = runtime.spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(Incoming(listener)),
    );
    let channel = runtime
        .block_on(
            Endpoint::from_shared(format!("http://{address}"))
                .unwrap()
                .connect(),
        )
        .unwrap();
    (channel, server)
}

impl IPCService {
    pub(crate) fn recovery_for_test(pending: bool) -> Self {
        let runtime = Arc::new(tokio::runtime::Runtime::new().unwrap());
        let channel = {
            let _entered = runtime.enter();
            Endpoint::from_static("http://127.0.0.1:1").connect_lazy()
        };
        let (performance_log_tx, _) = tokio::sync::mpsc::channel::<PerformanceLogRequest>(1);
        Self {
            connection_id: 0,
            azookey_client: AzookeyServiceClient::new(channel),
            window_client: None,
            window_sync_supported: None,
            runtime,
            performance_log_tx,
            server_session_id: None,
            server_reset_recovered: false,
            recovery: Arc::new(ServerRecoveryState {
                pending: AtomicBool::new(pending),
                generation: AtomicU64::new(u64::from(pending)),
                // Model a stalled worker without starting a launcher or server.
                restart_request_in_flight: AtomicBool::new(true),
                ..ServerRecoveryState::default()
            }),
            transport: Arc::new(TransportLifecycle::default()),
            connector: TransportConnector::Injected {
                server_channel: None,
                window_channel: None,
            },
        }
    }

    pub(crate) fn unavailable_for_test() -> (
        Self,
        tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    ) {
        super::tests::unavailable_rpc_service()
    }

    pub(crate) fn complete_restart_for_test(&self) {
        self.recovery.restart_completed_generation.store(
            self.recovery.generation.load(Ordering::Acquire),
            Ordering::Release,
        );
    }

    pub(super) fn attach_test_server_channel(&mut self, channel: Channel) {
        self.azookey_client = AzookeyServiceClient::new(channel.clone());
        match &mut self.connector {
            TransportConnector::Injected { server_channel, .. } => {
                *server_channel = Some(channel);
            }
            TransportConnector::NamedPipe => {
                self.connector = TransportConnector::Injected {
                    server_channel: Some(channel),
                    window_channel: None,
                };
            }
        }
    }

    pub(super) fn attach_test_window_channel(&mut self, channel: Channel) {
        self.window_client = Some(WindowServiceClient::new(channel.clone()));
        match &mut self.connector {
            TransportConnector::Injected { window_channel, .. } => {
                *window_channel = Some(channel);
            }
            TransportConnector::NamedPipe => {
                self.connector = TransportConnector::Injected {
                    server_channel: None,
                    window_channel: Some(channel),
                };
            }
        }
    }
}
