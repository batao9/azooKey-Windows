#[cfg(test)]
use super::IPC_CONNECTION_SEQUENCE;
use super::{
    IPCService, IpcDeadlineExceeded, IPC_CONNECT_DEADLINE, PIPE_BUSY_RETRY_INTERVAL,
    UI_PIPE_BUSY_TIMEOUT,
};
use anyhow::Result;
use hyper_util::rt::TokioIo;
#[cfg(test)]
use shared::proto::azookey_service_client::AzookeyServiceClient;
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time,
};
use tonic::transport::{channel::Channel, Endpoint};
use tower::service_fn;

#[derive(Debug, Clone)]
pub(super) enum TransportConnector {
    NamedPipe,
    #[cfg(test)]
    Injected {
        server_channel: Option<Channel>,
        window_channel: Option<Channel>,
    },
}

impl TransportConnector {
    pub(super) fn can_reconnect_server(&self) -> bool {
        match self {
            Self::NamedPipe => true,
            #[cfg(test)]
            Self::Injected { server_channel, .. } => server_channel.is_some(),
        }
    }

    pub(super) fn reconnect_server(&self, service: &mut IPCService) -> anyhow::Result<()> {
        match self {
            Self::NamedPipe => {
                let refreshed = IPCService::new().map_err(|error| {
                    service.defer_failed_reconnect("reconnect_transport", error)
                })?;
                service.connection_id = refreshed.connection_id;
                service.azookey_client = refreshed.azookey_client;
                service.window_client = refreshed.window_client;
                service.window_sync_supported = refreshed.window_sync_supported;
                service.runtime = refreshed.runtime;
                service.performance_log_tx = refreshed.performance_log_tx;
                service.transport = refreshed.transport;
                Ok(())
            }
            #[cfg(test)]
            Self::Injected {
                server_channel: Some(channel),
                ..
            } => {
                service.azookey_client = AzookeyServiceClient::new(channel.clone());
                service.connection_id = IPC_CONNECTION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                service.transport = Arc::new(TransportLifecycle::default());
                Ok(())
            }
            #[cfg(test)]
            Self::Injected {
                server_channel: None,
                ..
            } => Err(service.recovery_pending_error()),
        }
    }

    pub(super) fn connect_window(
        &self,
        runtime: &tokio::runtime::Runtime,
        operation: &str,
    ) -> Option<Channel> {
        match self {
            Self::NamedPipe => match IPCService::connect_named_pipe_channel(
                runtime,
                "http://[::]:50052",
                shared::ui_pipe_path().ok()?,
                UI_PIPE_BUSY_TIMEOUT,
                None,
            ) {
                Ok(ui_channel) => {
                    tracing::info!(
                        operation,
                        "Candidate window IPC connected after deferred retry"
                    );
                    Some(ui_channel)
                }
                Err(error) => {
                    tracing::debug!(
                        ?error,
                        operation,
                        "Candidate window IPC remains unavailable"
                    );
                    None
                }
            },
            #[cfg(test)]
            Self::Injected { window_channel, .. } => window_channel.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct TransportLifecycle {
    pub(super) opened: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) wake: Arc<tokio::sync::Notify>,
}

impl TransportLifecycle {
    pub(super) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }
}

// Channel clones (including the logging worker) must not keep an old owner
// alive. Retirement wakes the transport's pending read and closes the real pipe.
pub(super) struct RetirableIo<T> {
    inner: Option<T>,
    lifecycle: Arc<TransportLifecycle>,
    retired: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl<T: Unpin> RetirableIo<T> {
    pub(super) fn new(inner: T, lifecycle: Arc<TransportLifecycle>) -> Self {
        let wake = lifecycle.wake.clone();
        let retired = Box::pin(async move { wake.notified().await });
        Self {
            inner: Some(inner),
            lifecycle,
            retired,
        }
    }

    fn io(&mut self, cx: &mut Context<'_>) -> io::Result<Pin<&mut T>> {
        if self.retired.as_mut().poll(cx).is_ready()
            || self.lifecycle.retired.load(Ordering::Acquire)
        {
            self.inner.take();
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "retired IPC transport",
            ));
        }
        Ok(Pin::new(self.inner.as_mut().expect("live transport")))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for RetirableIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().io(cx)?.poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for RetirableIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().io(cx)?.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io(cx)?.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io(cx)?.poll_shutdown(cx)
    }
}

impl IPCService {
    pub(super) fn connect_named_pipe_channel(
        runtime: &tokio::runtime::Runtime,
        endpoint: &'static str,
        pipe_name: &'static str,
        busy_timeout: Duration,
        lifecycle: Option<Arc<TransportLifecycle>>,
    ) -> Result<Channel> {
        let endpoint = Endpoint::try_from(endpoint)?;
        let connect = endpoint.connect_with_connector(service_fn(move |_| {
            let lifecycle = lifecycle.clone();
            async move {
                if lifecycle.as_ref().is_some_and(|state| {
                    state.retired.load(Ordering::Acquire)
                        || state.opened.swap(true, Ordering::AcqRel)
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "IPC transport requires reconstruction",
                    ));
                }
                let busy_started_at = Instant::now();
                let client = loop {
                    match ipc_transport::open_named_pipe_client(pipe_name) {
                        Ok(client) => break client,
                        Err(e)
                            if ipc_transport::is_transient_pipe_connect_error(e.raw_os_error()) =>
                        {
                            if busy_started_at.elapsed() >= busy_timeout {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    format!(
                                    "{pipe_name} remained unavailable for at least {busy_timeout:?}"
                                ),
                                ));
                            }
                        }
                        Err(e) => return Err(e),
                    }

                    time::sleep(PIPE_BUSY_RETRY_INTERVAL).await;
                };

                let lifecycle = lifecycle.unwrap_or_default();
                lifecycle.opened.store(true, Ordering::Release);
                Ok::<_, std::io::Error>(TokioIo::new(RetirableIo::new(client, lifecycle)))
            }
        }));
        let channel = runtime.block_on(async {
            time::timeout(IPC_CONNECT_DEADLINE, connect)
                .await
                .map_err(|_| IpcDeadlineExceeded {
                    operation: "connect_named_pipe",
                    deadline: IPC_CONNECT_DEADLINE,
                })?
                .map_err(anyhow::Error::from)
        })?;

        Ok(channel)
    }
}
