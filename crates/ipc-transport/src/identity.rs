// RPC authorization propagates Tonic's prescribed error type without boxing.
#![allow(clippy::result_large_err)]

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tonic::{Request, Status};

/// Assigned by the pipe transport, never supplied by RPC metadata.
#[derive(Debug)]
pub struct PipeClient {
    connected: AtomicBool,
    management_allowed: bool,
}

impl PipeClient {
    #[cfg(any(all(windows, feature = "server"), test, feature = "test-util"))]
    fn create(management_allowed: bool) -> Arc<Self> {
        Arc::new(Self {
            connected: AtomicBool::new(true),
            management_allowed,
        })
    }

    #[cfg(all(windows, feature = "server", not(any(test, feature = "test-util"))))]
    pub(crate) fn new(management_allowed: bool) -> Arc<Self> {
        Self::create(management_allowed)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn new(management_allowed: bool) -> Arc<Self> {
        Self::create(management_allowed)
    }

    #[cfg(all(windows, feature = "server", not(any(test, feature = "test-util"))))]
    pub(crate) fn disconnect(&self) {
        self.connected.store(false, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn disconnect(&self) {
        self.connected.store(false, Ordering::Release);
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn from_request<T>(request: &Request<T>) -> Result<&Arc<Self>, Status> {
        let client = request
            .extensions()
            .get::<Arc<Self>>()
            .ok_or_else(|| Status::unauthenticated("missing pipe connection identity"))?;
        if !client.is_connected() {
            return Err(Status::unavailable("pipe connection closed"));
        }
        Ok(client)
    }

    pub fn authorize_management<T>(request: &Request<T>) -> Result<(), Status> {
        if Self::from_request(request)?.management_allowed {
            Ok(())
        } else {
            Err(Status::permission_denied(
                "management RPC requires a desktop logon client",
            ))
        }
    }

    pub fn authorize_connection<T>(request: &Request<T>) -> Result<(), Status> {
        Self::from_request(request).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::PipeClient;
    use std::sync::Arc;
    use tonic::{Code, Request};

    fn request(client: &Arc<PipeClient>) -> Request<()> {
        let mut request = Request::new(());
        request.extensions_mut().insert(Arc::clone(client));
        request
    }

    #[test]
    fn authorize_enforces_identity_liveness_and_management_flag() {
        let desktop = PipeClient::new(true);
        let sandbox = PipeClient::new(false);

        assert_eq!(
            PipeClient::authorize_connection(&Request::new(()))
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );
        assert!(PipeClient::authorize_connection(&request(&desktop)).is_ok());
        assert!(PipeClient::authorize_connection(&request(&sandbox)).is_ok());
        assert!(PipeClient::authorize_management(&request(&desktop)).is_ok());
        assert_eq!(
            PipeClient::authorize_management(&request(&sandbox))
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );

        desktop.disconnect();
        assert!(!desktop.is_connected());
        assert_eq!(
            PipeClient::authorize_connection(&request(&desktop))
                .unwrap_err()
                .code(),
            Code::Unavailable
        );
    }
}
