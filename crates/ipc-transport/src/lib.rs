pub mod client;
pub mod identity;
#[cfg(all(windows, feature = "pipe-security"))]
pub mod security;
#[cfg(all(windows, feature = "server"))]
pub mod server;

pub use client::parse_launcher_response;
#[cfg(windows)]
pub use client::{
    is_pipe_missing_error, is_transient_pipe_connect_error, open_named_pipe_client,
    try_request_launcher_server_restart,
};
#[cfg(all(windows, feature = "settings-restart"))]
pub use client::{request_settings_shutdown, try_request_launcher_settings_restart};
pub use identity::PipeClient;
#[cfg(all(windows, feature = "server"))]
pub use server::TonicNamedPipeServer;
