use super::{
    recovery::{
        append_input_segment, await_rpc_with_deadline, fallback_input_ledger,
        is_ipc_permission_denied, is_non_destructive_ipc_error, mark_input_ledger_incomplete,
        move_input_cursor, pop_input_segment_character, preserve_recovery_error,
        recovery_generation_is_current, requires_ipc_recovery, restart_generation_ready,
        restart_request_needed, CompositionOperation, InputLedger, IpcDeadlineExceeded,
        NonIdempotentEditAttempt, ServerRecoveryState,
    },
    transport::{RetirableIo, TransportLifecycle},
    Candidates, ClauseSnapshotOperation, IPCService, INPUT_STYLE_DIRECT, INPUT_STYLE_ROMAN2KANA,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

#[test]
fn ipc_worker_progresses_without_host_block_on() {
    let runtime = IPCService::runtime().unwrap();
    assert_eq!(runtime.metrics().num_workers(), 1);
    let (tx, rx) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        tokio::time::sleep(Duration::from_millis(1)).await;
        tx.send(()).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
}

struct NeverResponds {
    dropped: Arc<AtomicBool>,
}

impl Future for NeverResponds {
    type Output = Result<(), tonic::Status>;

    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}

impl Drop for NeverResponds {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

#[test]
fn retired_transport_closes_pipe_even_while_channel_clones_remain() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct WakeFlag(Arc<AtomicBool>);
    impl std::task::Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let lifecycle = Arc::new(TransportLifecycle::default());
        let logging_clone = lifecycle.clone();
        let (client, mut server) = tokio::io::duplex(8);
        let mut client = RetirableIo::new(client, lifecycle.clone());
        server.write_all(b"a").await.unwrap();
        let mut buf = [0];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [b'a']);

        // Poll a blocked read before retirement, as tonic does on an idle
        // channel. Retirement must wake it, rather than wait for more I/O.
        let mut read = Box::pin(client.read(&mut buf));
        let awakened = Arc::new(AtomicBool::new(false));
        let waker = std::task::Waker::from(Arc::new(WakeFlag(awakened.clone())));
        assert!(read
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        lifecycle.retire();
        assert!(awakened.load(Ordering::Acquire));
        let error = tokio::time::timeout(Duration::from_secs(1), read)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
        assert!(logging_clone.retired.load(Ordering::Acquire));
    });
}

#[test]
fn empty_contextual_append_preserves_partial_commit_candidates_without_rpc() {
    // The dummy transport cannot serve RPCs. Both input styles must keep the
    // ShrinkText response rather than replace it with an empty handshake response.
    let mut service = IPCService::recovery_for_test(false);
    service.record_successful_append("su", INPUT_STYLE_ROMAN2KANA);
    let ledger = service.input_ledger_snapshot().0;
    let remaining = Candidates {
        context_epoch: 0,
        explicit_selection: None,
        texts: vec!["す".into()],
        sub_texts: vec![String::new()],
        hiragana: "す".into(),
        corresponding_count: vec![2],
        candidate_ids: vec![7],
        canonical_raw_input: None,
    };
    for direct in [false, true] {
        let actual = if direct {
            service.append_text_direct_with_context(String::new(), &remaining)
        } else {
            service.append_text_with_context(String::new(), &remaining)
        }
        .expect("empty contextual append must not make an RPC");
        assert!(actual.has_same_composition(&remaining));
        assert_eq!(actual.candidate_ids, remaining.candidate_ids);
        assert_eq!(service.input_ledger_snapshot().0, ledger);
        assert!(!service.recovery_pending());
    }
}

#[test]
fn permission_denied_preserves_mutation_ledger_without_reconnect_or_restart() {
    let mut service = IPCService::recovery_for_test(false);
    service.record_successful_append("tya", INPUT_STYLE_ROMAN2KANA);
    service.record_successful_remove();
    service.record_successful_append("k", INPUT_STYLE_ROMAN2KANA);
    let before = service.input_ledger_snapshot().0;
    let mut attempts = 0;
    let error = service
        .run_non_idempotent_edit_with_reconnect::<Candidates>("remove_text", |_| {
            attempts += 1;
            Err(tonic::Status::permission_denied("another live owner").into())
        })
        .unwrap_err();

    assert_eq!(attempts, 1);
    assert!(is_ipc_permission_denied(&error));
    assert!(is_non_destructive_ipc_error(&error));
    assert!(!requires_ipc_recovery(&error));
    assert!(!service.recovery_pending());
    assert!(!service.transport.retired.load(Ordering::Acquire));
    assert_eq!(service.input_ledger_snapshot().0, before);
    let preserved = preserve_recovery_error(error);
    assert!(is_ipc_permission_denied(&preserved));
    assert!(!requires_ipc_recovery(&preserved));
}

#[test]
fn reconnect_incomplete_ledger_defers_input_until_fallback_recovery_is_ready() {
    let mut service = IPCService::recovery_for_test(false);
    service.record_successful_append("ka", INPUT_STYLE_ROMAN2KANA);
    service.invalidate_input_ledger();
    let before = service.input_ledger_snapshot().0;
    let error = service.reconnect().unwrap_err();
    assert!(is_non_destructive_ipc_error(&error));
    assert!(requires_ipc_recovery(&error));
    assert!(service.recovery_pending());
    assert!(!service.recovery_restart_ready());
    assert_eq!(service.input_ledger_snapshot().0, before);
    service.complete_restart_for_test();
    assert!(service.recovery_restart_ready());
}

use shared::proto::{ReplaceCompositionRequest, ReplaceCompositionResponse};
use tonic::codegen::{http, BoxFuture, Service};

#[derive(Clone)]
struct Probe {
    requests: Arc<std::sync::Mutex<Vec<ReplaceCompositionRequest>>>,
    deny: Arc<AtomicBool>,
    unavailable: Arc<AtomicBool>,
    missing_raw_input: Arc<AtomicBool>,
    append_requests: Arc<AtomicUsize>,
    stall_appends: Arc<AtomicBool>,
    fail_replacements: Arc<AtomicBool>,
}
impl tonic::server::NamedService for Probe {
    const NAME: &'static str = "azookey.AzookeyService";
}
impl tonic::server::UnaryService<ReplaceCompositionRequest> for Probe {
    type Response = ReplaceCompositionResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;
    fn call(&mut self, request: tonic::Request<ReplaceCompositionRequest>) -> Self::Future {
        let request = request.into_inner();
        let reading = match request
            .operations
            .first()
            .map(|operation| operation.text.as_str())
        {
            Some("na") => "な",
            Some("kana")
                if request.operations.iter().any(|operation| {
                    operation.kind == shared::proto::CompositionOperationKind::Shrink as i32
                }) =>
            {
                "な"
            }
            Some("kana") => "かな",
            _ => "",
        };
        self.requests.lock().unwrap().push(request);
        let denied = self.deny.load(Ordering::Acquire);
        let unavailable = self.fail_replacements.load(Ordering::Acquire);
        Box::pin(async move {
            if unavailable {
                return Err(tonic::Status::unavailable("server is still starting"));
            }
            if denied {
                return Err(tonic::Status::permission_denied("another live owner"));
            }
            Ok(tonic::Response::new(ReplaceCompositionResponse {
                composing_text: Some(probe_composing_text(reading)),
                server_session_id: 7,
                raw_input: None,
            }))
        })
    }
}
fn probe_composing_text(reading: &str) -> shared::proto::ComposingText {
    shared::proto::ComposingText {
        hiragana: reading.to_string(),
        suggestions: vec![shared::proto::Suggestion {
            text: reading.to_string(),
            corresponding_count: reading.chars().count() as i32,
            candidate_id: 1,
            ..Default::default()
        }],
    }
}

impl tonic::server::UnaryService<shared::proto::RemoveTextRequest> for Probe {
    type Response = shared::proto::RemoveTextResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;
    fn call(&mut self, _: tonic::Request<shared::proto::RemoveTextRequest>) -> Self::Future {
        // Lose the first edit response, then accept its replay after replacement.
        let unavailable = self.unavailable.swap(false, Ordering::AcqRel);
        let missing_raw_input = self.missing_raw_input.load(Ordering::Acquire);
        Box::pin(async move {
            if unavailable {
                return Err(tonic::Status::unavailable("edit response lost"));
            }
            Ok(tonic::Response::new(shared::proto::RemoveTextResponse {
                composing_text: Some(probe_composing_text("t")),
                raw_input: (!missing_raw_input).then(|| "ty".to_string()),
                server_session_id: 7,
            }))
        })
    }
}

struct AdvanceProbe;
impl tonic::server::UnaryService<shared::proto::AdvanceClauseRequest> for AdvanceProbe {
    type Response = shared::proto::AdvanceClauseResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;
    fn call(&mut self, _: tonic::Request<shared::proto::AdvanceClauseRequest>) -> Self::Future {
        Box::pin(async {
            Ok(tonic::Response::new(shared::proto::AdvanceClauseResponse {
                shrunk_text: Some(probe_composing_text("な")),
                navigation_text: Some(probe_composing_text("な")),
                raw_input: "na".into(),
                server_session_id: 7,
            }))
        })
    }
}

struct AdjustmentProbe;
impl tonic::server::UnaryService<shared::proto::AdjustClauseBoundaryRequest> for AdjustmentProbe {
    type Response = shared::proto::AdjustClauseBoundaryResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;
    fn call(
        &mut self,
        _: tonic::Request<shared::proto::AdjustClauseBoundaryRequest>,
    ) -> Self::Future {
        Box::pin(async {
            Ok(tonic::Response::new(
                shared::proto::AdjustClauseBoundaryResponse {
                    composing_text: Some(probe_composing_text("かな")),
                    applied: true,
                    adjusted_input_count: 2,
                    cursor_offset: 1,
                    server_session_id: 7,
                },
            ))
        })
    }
}

impl Probe {
    // Match the Tonic error type used by the RPCs under test.
    #[allow(clippy::result_large_err)]
    fn mutation_status(&self) -> Result<(), tonic::Status> {
        if self.unavailable.load(Ordering::Acquire) {
            Err(tonic::Status::unavailable(
                "transport closed after clause edit",
            ))
        } else if self.deny.load(Ordering::Acquire) {
            Err(tonic::Status::permission_denied("another live owner"))
        } else {
            Ok(())
        }
    }
}
impl tonic::server::UnaryService<shared::proto::AppendTextRequest> for Probe {
    type Response = shared::proto::AppendTextResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;
    fn call(&mut self, request: tonic::Request<shared::proto::AppendTextRequest>) -> Self::Future {
        self.append_requests.fetch_add(1, Ordering::Relaxed);
        let empty = request.into_inner().text_to_append.is_empty();
        let stalled = self.stall_appends.load(Ordering::Acquire);
        let status = if empty {
            if self.unavailable.swap(false, Ordering::AcqRel) {
                Err(tonic::Status::unavailable("handshake response lost"))
            } else {
                Ok(())
            }
        } else {
            self.mutation_status()
        };
        Box::pin(async move {
            if stalled {
                std::future::pending::<()>().await;
            }
            status?;
            Ok(tonic::Response::new(shared::proto::AppendTextResponse {
                composing_text: Some(if empty {
                    shared::proto::ComposingText::default()
                } else {
                    probe_composing_text("なk")
                }),
                server_session_id: 7,
                raw_input: None,
            }))
        })
    }
}
impl tonic::server::UnaryService<shared::proto::UpdateCompositionSnapshotRequest> for Probe {
    type Response = shared::proto::UpdateCompositionSnapshotResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;
    fn call(
        &mut self,
        _: tonic::Request<shared::proto::UpdateCompositionSnapshotRequest>,
    ) -> Self::Future {
        let status = self.mutation_status();
        Box::pin(async move {
            status?;
            Ok(tonic::Response::new(
                shared::proto::UpdateCompositionSnapshotResponse {
                    server_session_id: 7,
                },
            ))
        })
    }
}
impl Service<http::Request<tonic::body::BoxBody>> for Probe {
    type Response = http::Response<tonic::body::BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    fn call(&mut self, request: http::Request<tonic::body::BoxBody>) -> Self::Future {
        let path = request.uri().path().to_string();
        let probe = self.clone();
        Box::pin(async move {
            match path.rsplit('/').next().unwrap() {
                "ReplaceComposition" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                        ReplaceCompositionResponse,
                        ReplaceCompositionRequest,
                    >::default());
                    Ok(grpc.unary(probe, request).await)
                }
                "RemoveText" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                        shared::proto::RemoveTextResponse,
                        shared::proto::RemoveTextRequest,
                    >::default());
                    Ok(grpc.unary(probe, request).await)
                }
                "AdvanceClause" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    Ok(grpc.unary(AdvanceProbe, request).await)
                }
                "AdjustClauseBoundary" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    Ok(grpc.unary(AdjustmentProbe, request).await)
                }
                "AppendText" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                        shared::proto::AppendTextResponse,
                        shared::proto::AppendTextRequest,
                    >::default());
                    Ok(grpc.unary(probe, request).await)
                }
                "UpdateCompositionSnapshot" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                        shared::proto::UpdateCompositionSnapshotResponse,
                        shared::proto::UpdateCompositionSnapshotRequest,
                    >::default());
                    Ok(grpc.unary(probe, request).await)
                }
                _ => panic!("unexpected probe RPC: {path}"),
            }
        })
    }
}
fn recovery_rpc_service() -> (
    IPCService,
    Probe,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    let mut service = IPCService::recovery_for_test(false);
    let probe = Probe {
        requests: Arc::default(),
        deny: Arc::new(AtomicBool::new(true)),
        unavailable: Arc::new(AtomicBool::new(false)),
        missing_raw_input: Arc::new(AtomicBool::new(false)),
        append_requests: Arc::default(),
        stall_appends: Arc::default(),
        fail_replacements: Arc::default(),
    };
    let (channel, server) =
        super::test_support::spawn_local_grpc_server(service.runtime.as_ref(), probe.clone());
    service.attach_test_server_channel(channel);
    (service, probe, server)
}

pub(super) fn unavailable_rpc_service() -> (
    IPCService,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    let (service, probe, server) = recovery_rpc_service();
    probe.deny.store(false, Ordering::Release);
    probe.unavailable.store(true, Ordering::Release);
    probe.fail_replacements.store(true, Ordering::Release);
    (service, server)
}

#[test]
fn load_failure_tonic_timeout_preserves_input_without_immediate_replay() {
    let (mut service, probe, server) = recovery_rpc_service();
    probe.deny.store(false, Ordering::Release);
    probe.stall_appends.store(true, Ordering::Release);
    service.record_successful_append("na", INPUT_STYLE_ROMAN2KANA);
    let before = service.input_ledger_snapshot().0;
    let mut request = tonic::Request::new(shared::proto::AppendTextRequest {
        text_to_append: "k".into(),
        input_style: INPUT_STYLE_ROMAN2KANA,
        request_id: 1,
    });
    // Make Tonic's own timer expire before the outer watchdog, as can happen
    // when the input thread resumes after a period of heavy startup load.
    request.set_timeout(Duration::from_millis(20));
    let error = IPCService::block_on_server_rpc(
        service.runtime.as_ref(),
        &service.recovery,
        "append_text",
        Duration::from_secs(2),
        service.azookey_client.append_text(request),
    )
    .unwrap_err();

    assert_eq!(
        error.downcast_ref::<tonic::Status>().unwrap().code(),
        tonic::Code::Cancelled
    );
    assert!(super::recovery::is_ipc_deadline(&error));
    assert!(is_non_destructive_ipc_error(&error));
    assert!(!IPCService::should_reconnect_rpc_error(&error));
    assert!(service.recovery_pending());
    assert_eq!(service.input_ledger_snapshot().0, before);
    assert_eq!(probe.append_requests.load(Ordering::Relaxed), 1);
    assert!(probe.requests.lock().unwrap().is_empty());
    server.abort();
}

#[test]
fn load_failure_failed_reconstruction_keeps_acknowledged_input_for_recovery() {
    let (mut service, probe, server) = recovery_rpc_service();
    probe.deny.store(false, Ordering::Release);
    probe.unavailable.store(true, Ordering::Release);
    probe.fail_replacements.store(true, Ordering::Release);
    service.record_successful_append("na", INPUT_STYLE_ROMAN2KANA);
    let before = service.input_ledger_snapshot().0;

    let error = service.append_text("k".into()).unwrap_err();
    assert!(is_non_destructive_ipc_error(&error));
    assert!(requires_ipc_recovery(&error));
    assert!(service.recovery_pending());
    assert_eq!(service.input_ledger_snapshot().0, before);
    assert_eq!(probe.append_requests.load(Ordering::Relaxed), 1);

    probe.fail_replacements.store(false, Ordering::Release);
    probe.unavailable.store(false, Ordering::Release);
    service.complete_restart_for_test();
    let recovered = service
        .recover_composition_if_needed("na", "な")
        .unwrap()
        .unwrap();
    assert_eq!(recovered.candidates.hiragana, "な");
    assert_eq!(service.append_text("k".into()).unwrap().hiragana, "なk");
    let mut expected = before;
    append_input_segment(&mut expected, "k", INPUT_STYLE_ROMAN2KANA);
    assert_eq!(service.input_ledger_snapshot().0, expected);
    assert!(!service.recovery_pending());
    server.abort();
}

#[test]
fn load_failure_exhausted_retries_defer_instead_of_discarding_input() {
    for operation in ["append_text", "remove_text", "set_context"] {
        let (mut service, probe, server) = recovery_rpc_service();
        probe.deny.store(false, Ordering::Release);
        probe.unavailable.store(true, Ordering::Release);
        service.record_successful_append("na", INPUT_STYLE_ROMAN2KANA);
        let before = service.input_ledger_snapshot().0;
        let mut attempts = 0;
        let mut fail = |_: &mut IPCService| -> anyhow::Result<()> {
            attempts += 1;
            Err(tonic::Status::unavailable("server remains overloaded").into())
        };
        let error = match operation {
            "append_text" => service.append_text("k".into()).unwrap_err(),
            "remove_text" => service
                .run_non_idempotent_edit_with_reconnect(operation, &mut fail)
                .unwrap_err(),
            _ => service
                .run_rpc_with_reconnect(operation, &mut fail)
                .unwrap_err(),
        };
        assert!(is_non_destructive_ipc_error(&error), "{operation}: {error}");
        assert!(requires_ipc_recovery(&error), "{operation}: {error}");
        assert!(service.recovery_pending(), "{operation}");
        assert_eq!(service.input_ledger_snapshot().0, before, "{operation}");
        if operation == "append_text" {
            assert_eq!(probe.append_requests.load(Ordering::Relaxed), 2);
        } else {
            assert_eq!(attempts, 2, "{operation}");
        }
        server.abort();
    }
}

#[test]
fn bare_empty_append_keeps_claim_free_handshake_with_or_without_reconnect() {
    for lose_response in [false, true] {
        let (mut service, probe, server) = recovery_rpc_service();
        probe.unavailable.store(lose_response, Ordering::Release);
        service.record_successful_append("kana", INPUT_STYLE_ROMAN2KANA);
        let before = service.input_ledger_snapshot().0;

        let candidates = service.append_text(String::new()).unwrap();
        assert!(candidates.is_empty_composition());
        assert_eq!(
            probe.append_requests.load(Ordering::Relaxed),
            1 + usize::from(lose_response)
        );
        assert!(
            probe.requests.lock().unwrap().is_empty(),
            "a handshake must not claim input through replacement"
        );
        assert_eq!(service.input_ledger_snapshot().0, before);
        assert!(!service.recovery_pending());
        server.abort();
    }
}

#[test]
fn removal_returns_canonical_raw_input_with_or_without_reconstruction() {
    for lose_response in [false, true] {
        let (mut service, probe, server) = recovery_rpc_service();
        probe.deny.store(false, Ordering::Release);
        probe.unavailable.store(lose_response, Ordering::Release);
        service.record_successful_append("tya", INPUT_STYLE_ROMAN2KANA);

        let removal = service.remove_text().unwrap();
        assert_eq!(removal.raw_input, "ty");
        assert_eq!(removal.candidates.hiragana, "t");
        assert!(!service.recovery_pending());
        let requests = probe.requests.lock().unwrap();
        assert_eq!(requests.len(), usize::from(lose_response));
        if lose_response {
            assert_eq!(requests[0].operations.len(), 1);
            assert_eq!(requests[0].operations[0].text, "tya");
        }
        let ledger = service.input_ledger_snapshot().0;
        assert!(ledger.complete);
        assert_eq!(ledger.operations.len(), 2);
        assert_eq!(ledger.operations[1], CompositionOperation::Remove);
        server.abort();
    }
}

#[test]
fn removal_without_canonical_raw_input_requires_recovery_without_replay() {
    let (mut service, probe, server) = recovery_rpc_service();
    probe.missing_raw_input.store(true, Ordering::Release);
    service.record_successful_append("tya", INPUT_STYLE_ROMAN2KANA);
    let before = service.input_ledger_snapshot().0;

    let error = service.remove_text().unwrap_err();
    assert!(requires_ipc_recovery(&error));
    assert!(service.recovery_pending());
    assert_eq!(service.input_ledger_snapshot().0, before);
    assert!(probe.requests.lock().unwrap().is_empty());
    server.abort();
}

#[test]
fn clause_advance_returns_complete_response_after_reconstruction() {
    let (mut service, probe, server) = recovery_rpc_service();
    probe.deny.store(false, Ordering::Release);
    service.record_successful_append("kana", INPUT_STYLE_ROMAN2KANA);
    let mut attempts = 0;
    let (advance, recovery) = service
        .run_non_idempotent_edit_with_reconnect("advance_clause", |this| {
            attempts += 1;
            if attempts == 1 {
                return Err(tonic::Status::unavailable("edit response lost").into());
            }
            this.send_advance_clause(2, 1, 123)
        })
        .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(
        recovery,
        super::recovery::NonIdempotentEditRecovery::RetriedAfterReconstruction
    );
    assert_eq!(advance.shrunk.hiragana, "な");
    assert_eq!(advance.navigation.hiragana, "な");
    assert!(matches!(advance.raw_input,
        crate::engine::composition::ClauseAdvanceRawInput::Verified(ref raw) if raw == "na"));
    assert_eq!(probe.requests.lock().unwrap().len(), 1);
    server.abort();
}

#[test]
fn replacement_rpc_replays_mixed_mutations_and_preserves_ledger_on_owner_denial() {
    let (mut service, probe, server) = recovery_rpc_service();
    service.record_successful_append("tya", INPUT_STYLE_ROMAN2KANA);
    service.record_successful_remove();
    service.record_successful_append("あ", INPUT_STYLE_DIRECT);
    service.record_successful_move(-1);
    service.record_successful_append("k", INPUT_STYLE_ROMAN2KANA);
    let before = service.input_ledger_snapshot().0;
    assert!(before.complete);

    let error = service.send_replace_composition(&before, 123).unwrap_err();
    assert!(is_ipc_permission_denied(&error));
    assert!(!service.recovery_pending());
    assert_eq!(service.input_ledger_snapshot().0, before);
    probe.deny.store(false, Ordering::Release);
    service.send_replace_composition(&before, 123).unwrap();
    let requests = probe.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let operations = &requests[1].operations;
    assert_eq!(operations.len(), 5);
    assert_eq!(operations[0].text, "tya");
    assert_eq!(operations[0].input_style, INPUT_STYLE_ROMAN2KANA);
    assert_eq!(
        operations[1].kind,
        shared::proto::CompositionOperationKind::Remove as i32
    );
    assert_eq!(operations[2].text, "あ");
    assert_eq!(operations[2].input_style, INPUT_STYLE_DIRECT);
    assert_eq!(
        operations[3].kind,
        shared::proto::CompositionOperationKind::MoveCursor as i32
    );
    assert_eq!(operations[3].cursor_offset, -1);
    assert_eq!(operations[4].text, "k");
    assert_eq!(service.input_ledger_snapshot().0, before);
    server.abort();
}

#[test]
fn mixed_input_recovery_keeps_literal_fragment_and_snapshot_operations() {
    let (mut service, probe, server) = recovery_rpc_service();
    probe.deny.store(false, Ordering::Release);
    service.record_successful_append("google", INPUT_STYLE_ROMAN2KANA);
    service.send_advance_clause(3, 0, 1).unwrap();
    service.record_successful_append("de", INPUT_STYLE_ROMAN2KANA);
    service
        .send_update_composition_snapshot(ClauseSnapshotOperation::Pop, 0, 2)
        .unwrap();
    let ledger = service.input_ledger_snapshot().0;
    assert!(ledger.complete);
    service.send_replace_composition(&ledger, 3).unwrap();
    let requests = probe.requests.lock().unwrap();
    let operations = &requests[0].operations;
    use shared::proto::CompositionOperationKind as Kind;
    assert_eq!(
        operations.iter().map(|op| op.kind).collect::<Vec<_>>(),
        [
            Kind::Append as i32,
            Kind::SnapshotPush as i32,
            Kind::Shrink as i32,
            Kind::Append as i32,
            Kind::SnapshotPop as i32,
        ]
    );
    assert_eq!(operations[0].text, "google");
    assert_eq!(operations[2].cursor_offset, 3);
    assert_eq!(operations[3].text, "de");
    // Rebuilding from only the remaining `gle` would lose its literal style.
    assert!(!operations.iter().any(|op| op.text == "gle"));
    server.abort();
}

#[test]
fn successful_clause_edits_then_unavailable_transport_recover_and_continue_input() {
    for boundary_adjustment in [false, true] {
        let (mut service, probe, server) = recovery_rpc_service();
        probe.deny.store(false, Ordering::Release);
        service.record_successful_append("kana", INPUT_STYLE_ROMAN2KANA);
        let (raw_input, reading) = if boundary_adjustment {
            let adjustment = service
                .send_adjust_clause_boundary(1, 1, "kana", 1)
                .unwrap();
            assert_eq!(adjustment.adjusted_input_count, Some(2));
            ("kana", "かな")
        } else {
            let advance = service.send_advance_clause(2, 1, 1).unwrap();
            assert_eq!(advance.navigation.hiragana, "な");
            ("na", "な")
        };
        let before = service.input_ledger_snapshot().0;
        assert!(before.complete);

        // A live owner's denial must never request fallback/restart even
        // after a preceding successful clause edit.
        probe.deny.store(true, Ordering::Release);
        let denied = service.append_text("k".into()).unwrap_err();
        assert!(is_ipc_permission_denied(&denied));
        assert!(!service.recovery_pending());
        assert_eq!(service.input_ledger_snapshot().0, before);

        probe.deny.store(false, Ordering::Release);
        probe.unavailable.store(true, Ordering::Release);
        let error = service.append_text("k".into()).unwrap_err();
        assert!(requires_ipc_recovery(&error));
        assert!(service.recovery_pending());
        assert!(!service.recovery_restart_ready());
        assert_eq!(service.input_ledger_snapshot().0, before);
        // Reconcile clause caches explicitly: old learning IDs do not
        // survive reconstruction, even though raw/style history is complete.
        assert!(probe.requests.lock().unwrap().is_empty());

        service.complete_restart_for_test();
        let recovered = service
            .recover_composition_if_needed(raw_input, reading)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.candidates.hiragana, reading);
        assert!(!service.recovery_pending());
        let ledger = service.input_ledger_snapshot().0;
        assert!(ledger.complete);
        assert_eq!(
            &ledger.operations[..before.operations.len()],
            &before.operations
        );
        assert_eq!(
            ledger.operations[before.operations.len()],
            CompositionOperation::Snapshot(ClauseSnapshotOperation::Clear)
        );
        assert_eq!(
            ledger.operations.last(),
            Some(&CompositionOperation::MoveCursor(i32::MAX))
        );
        let requests = probe.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].operations[0].text, "kana");
        assert_eq!(
            requests[0].operations[0].input_style,
            INPUT_STYLE_ROMAN2KANA
        );
        drop(requests);

        probe.unavailable.store(false, Ordering::Release);
        assert!(!service
            .append_text("k".into())
            .unwrap()
            .is_empty_composition());
        let ledger = service.input_ledger_snapshot().0;
        assert!(ledger.complete);
        assert_eq!(ledger.operations.len(), before.operations.len() + 3);
        assert_eq!(
            *ledger.operations.last().unwrap(),
            CompositionOperation::Append {
                text: "k".into(),
                input_style: INPUT_STYLE_ROMAN2KANA,
            }
        );
        server.abort();
    }
}

#[test]
fn lost_snapshot_after_transport_failure_enters_typed_recovery() {
    let (mut service, probe, server) = recovery_rpc_service();
    service.record_successful_append("kana", INPUT_STYLE_ROMAN2KANA);
    let before = service.input_ledger_snapshot().0;
    let denied = service
        .update_composition_snapshot(ClauseSnapshotOperation::Pop, &Candidates::default(), 1)
        .unwrap_err();
    assert!(is_ipc_permission_denied(&denied));
    assert!(!service.recovery_pending());
    probe.unavailable.store(true, Ordering::Release);
    // If reconnect reaches a different live owner, ReplaceComposition is
    // denied. Do not treat that as a lost-snapshot reason to restart it.
    let denied = service
        .update_composition_snapshot(ClauseSnapshotOperation::Pop, &Candidates::default(), 1)
        .unwrap_err();
    assert!(is_ipc_permission_denied(&denied));
    assert!(!service.recovery_pending());
    assert_eq!(service.input_ledger_snapshot().0, before);
    probe.deny.store(false, Ordering::Release);
    let error = service
        .update_composition_snapshot(ClauseSnapshotOperation::Pop, &Candidates::default(), 1)
        .unwrap_err();
    assert!(requires_ipc_recovery(&error));
    assert!(service.recovery_pending());
    assert_eq!(service.input_ledger_snapshot().0, before);
    service.complete_restart_for_test();
    assert!(service
        .recover_composition_if_needed("kana", "かな")
        .unwrap()
        .is_some());
    assert!(!service.recovery_pending());
    probe.unavailable.store(false, Ordering::Release);
    assert!(service.append_text("k".into()).is_ok());
    server.abort();
}

#[test]
fn clear_attempt_invalidates_context_dedup_in_all_client_clones() {
    let mut service = IPCService::recovery_for_test(false);
    let other_clone = service.clone();
    let mut context = crate::tsf::text_service::SurroundingTextContextState::default();
    context.remember(
        other_clone.context_cache_key(),
        "same preceding text",
        "right",
    );
    assert!(!context.should_send(service.context_cache_key(), "same preceding text", "right"));
    // The fake channel cannot succeed; even an ambiguous/failed release
    // must not leave a successful SetContext entry eligible for dedup.
    let _ = service.clear_text();
    assert!(context.should_send(
        other_clone.context_cache_key(),
        "same preceding text",
        "right"
    ));
}

#[test]
fn timeout_cancels_and_drops_inflight_rpc_future() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime should initialize");
    let dropped = Arc::new(AtomicBool::new(false));
    let error = runtime
        .block_on(await_rpc_with_deadline(
            "fault_never_responds",
            Duration::from_millis(5),
            NeverResponds {
                dropped: dropped.clone(),
            },
        ))
        .expect_err("hung RPC should hit its deadline");

    assert!(error.downcast_ref::<IpcDeadlineExceeded>().is_some());
    assert!(dropped.load(Ordering::Acquire));
}

#[test]
fn response_arriving_after_cancel_cannot_complete_old_request() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime should initialize");
    let late_delivery_failed = runtime.block_on(async {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let late_sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            sender.send(()).is_err()
        });

        let result = await_rpc_with_deadline(
            "fault_late_response",
            Duration::from_millis(5),
            async move {
                receiver
                    .await
                    .map_err(|_| tonic::Status::cancelled("receiver dropped"))
            },
        )
        .await;
        assert!(result.is_err());
        // The response receiver was part of the cancelled RPC future.
        // A late response has no route back into client state.
        late_sender.await.expect("late sender task should finish")
    });

    assert!(late_delivery_failed);
}

#[test]
fn server_restart_recovery_ignores_stale_generation_completion() {
    assert!(recovery_generation_is_current(7, 7));
    assert!(!recovery_generation_is_current(7, 8));
}

#[test]
fn explicit_recovery_marks_pending_and_advances_generation() {
    let recovery = ServerRecoveryState::default();

    IPCService::mark_recovery_pending(&recovery);

    assert!(recovery.pending.load(Ordering::Acquire));
    assert_eq!(recovery.generation.load(Ordering::Acquire), 1);
}

#[test]
fn recovery_waits_for_the_requested_restart_generation() {
    assert!(!restart_generation_ready(0, 0));
    assert!(!restart_generation_ready(8, 7));
    assert!(restart_generation_ready(8, 8));
    assert!(restart_generation_ready(8, 9));
}

#[test]
fn failed_launcher_request_is_retried_on_later_input() {
    assert!(restart_request_needed(true, false, false));
    assert!(!restart_request_needed(true, false, true));
    assert!(!restart_request_needed(true, true, false));
    assert!(!restart_request_needed(false, false, false));
}

#[test]
fn mixed_input_ledger_preserves_order_and_style() {
    let mut ledger = InputLedger {
        complete: true,
        ..InputLedger::default()
    };
    append_input_segment(&mut ledger, "k", INPUT_STYLE_ROMAN2KANA);
    append_input_segment(&mut ledger, "あ", INPUT_STYLE_DIRECT);
    append_input_segment(&mut ledger, "a", INPUT_STYLE_ROMAN2KANA);

    assert_eq!(
        ledger.operations,
        vec![
            CompositionOperation::Append {
                text: "k".to_string(),
                input_style: INPUT_STYLE_ROMAN2KANA,
            },
            CompositionOperation::Append {
                text: "あ".to_string(),
                input_style: INPUT_STYLE_DIRECT,
            },
            CompositionOperation::Append {
                text: "a".to_string(),
                input_style: INPUT_STYLE_ROMAN2KANA,
            },
        ]
    );
}

#[test]
fn input_ledger_records_successful_mutations_in_order() {
    let mut ledger = InputLedger {
        complete: true,
        ..InputLedger::default()
    };
    append_input_segment(&mut ledger, "ka", INPUT_STYLE_ROMAN2KANA);
    move_input_cursor(&mut ledger, -1);
    append_input_segment(&mut ledger, "あ", INPUT_STYLE_DIRECT);
    pop_input_segment_character(&mut ledger);

    assert_eq!(
        ledger.operations,
        vec![
            CompositionOperation::Append {
                text: "ka".to_string(),
                input_style: INPUT_STYLE_ROMAN2KANA,
            },
            CompositionOperation::MoveCursor(-1),
            CompositionOperation::Append {
                text: "あ".to_string(),
                input_style: INPUT_STYLE_DIRECT,
            },
            CompositionOperation::Remove,
        ]
    );
}

#[test]
fn input_ledger_preserves_full_i32_cursor_offsets() {
    let mut ledger = InputLedger {
        complete: true,
        ..InputLedger::default()
    };

    for offset in [125, 126, 127, 128, 129, 1024, -125, i32::MIN] {
        move_input_cursor(&mut ledger, offset);
    }

    assert_eq!(
        ledger.operations,
        vec![
            CompositionOperation::MoveCursor(125),
            CompositionOperation::MoveCursor(126),
            CompositionOperation::MoveCursor(127),
            CompositionOperation::MoveCursor(128),
            CompositionOperation::MoveCursor(129),
            CompositionOperation::MoveCursor(1024),
            CompositionOperation::MoveCursor(-125),
            CompositionOperation::MoveCursor(i32::MIN),
        ]
    );
}

#[test]
fn snapshot_operations_have_distinct_proto_values() {
    assert_eq!(
        ClauseSnapshotOperation::Clear.proto_value(),
        shared::proto::CompositionSnapshotOperation::Clear as i32
    );
    assert_eq!(
        ClauseSnapshotOperation::Push.proto_value(),
        shared::proto::CompositionSnapshotOperation::Push as i32
    );
    assert_eq!(
        ClauseSnapshotOperation::Pop.proto_value(),
        shared::proto::CompositionSnapshotOperation::Pop as i32
    );
}

#[test]
fn server_restart_connection_gap_preserves_client_composition() {
    let error = preserve_recovery_error(anyhow::anyhow!(
        "named pipe is briefly absent while launcher restarts server"
    ));

    assert!(is_non_destructive_ipc_error(&error));
    assert!(error.to_string().contains("recovery is still pending"));
}

#[test]
fn deadline_never_uses_immediate_retry_policy() {
    let error = anyhow::Error::new(IpcDeadlineExceeded {
        operation: "append_text",
        deadline: Duration::from_secs(2),
    });

    assert!(!IPCService::should_reconnect_rpc_error(&error));
}

#[test]
fn pending_recovery_never_uses_immediate_retry_policy() {
    let error = preserve_recovery_error(anyhow::anyhow!(
        "server response requires absolute-state reconstruction"
    ));

    assert!(requires_ipc_recovery(&error));
    assert!(!IPCService::should_reconnect_rpc_error(&error));
}

#[test]
fn grpc_deadline_status_never_replays_non_idempotent_rpc() {
    let error = anyhow::Error::new(tonic::Status::deadline_exceeded("server timed out"));

    assert!(is_non_destructive_ipc_error(&error));
    assert!(!IPCService::should_reconnect_rpc_error(&error));
}

#[test]
fn server_session_change_ignores_initial_observation() {
    assert!(!IPCService::server_session_changed(None, 42));
}

#[test]
fn server_session_change_detects_known_session_change() {
    assert!(IPCService::server_session_changed(Some(42), 43));
}

#[test]
fn server_session_change_ignores_zero_session_id() {
    assert!(!IPCService::server_session_changed(Some(42), 0));
}

#[test]
fn server_session_change_ignores_same_session() {
    assert!(!IPCService::server_session_changed(Some(42), 42));
}

#[test]
fn reconnect_retry_is_enabled_for_transport_like_status() {
    let error = anyhow::Error::new(tonic::Status::unavailable("pipe closed"));

    assert!(IPCService::should_reconnect_rpc_error(&error));
}

#[test]
fn reconnect_retry_is_disabled_for_invalid_request_status() {
    let error = anyhow::Error::new(tonic::Status::invalid_argument("offset out of range"));

    assert!(!IPCService::should_reconnect_rpc_error(&error));
    assert!(is_non_destructive_ipc_error(&error));
    assert!(!requires_ipc_recovery(&error));
}

#[test]
fn reconnect_retry_is_enabled_for_non_status_error() {
    let error = anyhow::anyhow!("named pipe disconnected");

    assert!(IPCService::should_reconnect_rpc_error(&error));
}

#[test]
fn prepare_future_clauses_retry_accepts_unchanged_composition() {
    let candidates = Candidates {
        context_epoch: 0,
        explicit_selection: None,
        texts: vec!["いい加減".to_string()],
        sub_texts: vec!["統一".to_string()],
        hiragana: "いいかげんとういつ".to_string(),
        corresponding_count: vec![7],
        candidate_ids: vec![1],
        canonical_raw_input: None,
    };
    let refreshed = Candidates {
        candidate_ids: vec![2],
        ..candidates.clone()
    };

    assert!(IPCService::prepare_future_clauses_reconnect_state_is_valid(
        &candidates,
        &refreshed
    ));
}

#[test]
fn prepare_future_clauses_retry_rejects_reset_server_state() {
    let previous = Candidates {
        context_epoch: 0,
        explicit_selection: None,
        texts: vec!["いい加減".to_string()],
        sub_texts: vec!["統一".to_string()],
        hiragana: "いいかげんとういつ".to_string(),
        corresponding_count: vec![7],
        candidate_ids: vec![1],
        canonical_raw_input: None,
    };

    assert!(
        !IPCService::prepare_future_clauses_reconnect_state_is_valid(
            &previous,
            &Candidates::default()
        )
    );
}

#[test]
fn non_idempotent_edit_attempt_completes_without_recovery_on_success() {
    let candidates = Candidates {
        context_epoch: 0,
        explicit_selection: None,
        texts: vec!["か".to_string()],
        sub_texts: vec![String::new()],
        hiragana: "か".to_string(),
        corresponding_count: vec![1],
        candidate_ids: vec![1],
        canonical_raw_input: None,
    };

    let attempt =
        IPCService::classify_non_idempotent_edit_attempt("remove_text", Ok(candidates.clone()))
            .expect("successful edit should not require recovery");

    match attempt {
        NonIdempotentEditAttempt::Completed(value) => assert_eq!(value, candidates),
        NonIdempotentEditAttempt::ReconnectAndRefresh(_) => {
            panic!("successful edit must not be classified as reconnect recovery")
        }
    }
}

#[test]
fn non_idempotent_edit_attempt_refreshes_after_reconnectable_error() {
    let error = anyhow::Error::new(tonic::Status::unavailable("pipe closed"));

    let attempt =
        IPCService::classify_non_idempotent_edit_attempt::<Candidates>("remove_text", Err(error))
            .expect("reconnectable edit error should recover by refreshing");

    assert!(matches!(
        attempt,
        NonIdempotentEditAttempt::ReconnectAndRefresh(_)
    ));
}

#[test]
fn non_idempotent_edit_attempt_returns_non_reconnectable_error() {
    let error = anyhow::Error::new(tonic::Status::invalid_argument("offset out of range"));

    let attempt =
        IPCService::classify_non_idempotent_edit_attempt::<Candidates>("move_cursor", Err(error));

    assert!(attempt.is_err());
}

#[test]
fn ambiguous_non_idempotent_refresh_invalidates_input_ledger() {
    let mut ledger = InputLedger {
        operations: vec![
            CompositionOperation::Append {
                text: "かな".to_string(),
                input_style: 0,
            },
            CompositionOperation::MoveCursor(-1),
        ],
        complete: true,
    };

    mark_input_ledger_incomplete(&mut ledger);

    assert!(ledger.operations.is_empty());
    assert!(!ledger.complete);
}

#[test]
fn move_to_last_recovery_uses_current_suffix_after_ledger_invalidation() {
    let mut ledger = InputLedger {
        operations: vec![CompositionOperation::Append {
            text: "aruteidonagaibunsyou".to_string(),
            input_style: INPUT_STYLE_ROMAN2KANA,
        }],
        complete: true,
    };

    mark_input_ledger_incomplete(&mut ledger);
    let recovery_ledger = if ledger.complete {
        ledger
    } else {
        fallback_input_ledger("bunsyou", "ぶんしょう")
    };

    assert_eq!(
        recovery_ledger.operations,
        vec![CompositionOperation::Append {
            text: "bunsyou".to_string(),
            input_style: INPUT_STYLE_ROMAN2KANA,
        }]
    );
    assert!(recovery_ledger.complete);
}

#[test]
fn fallback_input_ledger_preserves_pending_romaji_state() {
    let ledger = fallback_input_ledger("k", "k");

    assert_eq!(
        ledger.operations,
        vec![CompositionOperation::Append {
            text: "k".to_string(),
            input_style: INPUT_STYLE_ROMAN2KANA,
        }]
    );
    assert!(ledger.complete);
}

#[test]
fn fallback_input_ledger_uses_direct_reading_without_raw_input() {
    let ledger = fallback_input_ledger("", "かな");

    assert_eq!(
        ledger.operations,
        vec![CompositionOperation::Append {
            text: "かな".to_string(),
            input_style: INPUT_STYLE_DIRECT,
        }]
    );
    assert!(ledger.complete);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitProbeFailure {
    None,
    Unavailable,
    DeadlineExceeded,
    PermissionDenied,
}

#[derive(Clone)]
struct CommitClearProbe {
    commit_requests: Arc<AtomicUsize>,
    clear_requests: Arc<AtomicUsize>,
    last_clear_text_flag: Arc<AtomicBool>,
    report_text_cleared: Arc<AtomicBool>,
    failure_mode: Arc<std::sync::Mutex<CommitProbeFailure>>,
}

impl tonic::server::NamedService for CommitClearProbe {
    const NAME: &'static str = "azookey.AzookeyService";
}

impl tonic::server::UnaryService<shared::proto::CommitLearningCandidatesRequest>
    for CommitClearProbe
{
    type Response = shared::proto::CommitLearningCandidatesResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;

    fn call(
        &mut self,
        request: tonic::Request<shared::proto::CommitLearningCandidatesRequest>,
    ) -> Self::Future {
        self.commit_requests.fetch_add(1, Ordering::Relaxed);
        let request = request.into_inner();
        self.last_clear_text_flag
            .store(request.clear_text, Ordering::Release);
        let failure_mode = *self.failure_mode.lock().unwrap();
        let text_cleared = request.clear_text && self.report_text_cleared.load(Ordering::Acquire);
        let committed_count = request.commits.len() as u32;
        Box::pin(async move {
            match failure_mode {
                CommitProbeFailure::None => {}
                CommitProbeFailure::Unavailable => {
                    return Err(tonic::Status::unavailable("simulated learning failure"));
                }
                CommitProbeFailure::DeadlineExceeded => {
                    return Err(tonic::Status::deadline_exceeded("simulated timeout"));
                }
                CommitProbeFailure::PermissionDenied => {
                    return Err(tonic::Status::permission_denied("another live owner"));
                }
            }
            Ok(tonic::Response::new(
                shared::proto::CommitLearningCandidatesResponse {
                    server_session_id: 9,
                    committed_count,
                    text_cleared,
                },
            ))
        })
    }
}

impl tonic::server::UnaryService<shared::proto::ClearTextRequest> for CommitClearProbe {
    type Response = shared::proto::ClearTextResponse;
    type Future = BoxFuture<tonic::Response<Self::Response>, tonic::Status>;

    fn call(&mut self, _: tonic::Request<shared::proto::ClearTextRequest>) -> Self::Future {
        self.clear_requests.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            Ok(tonic::Response::new(shared::proto::ClearTextResponse {
                server_session_id: 9,
            }))
        })
    }
}

impl Service<http::Request<tonic::body::BoxBody>> for CommitClearProbe {
    type Response = http::Response<tonic::body::BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::BoxBody>) -> Self::Future {
        let path = request.uri().path().to_string();
        let probe = self.clone();
        Box::pin(async move {
            match path.rsplit('/').next().unwrap() {
                "CommitLearningCandidates" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                        shared::proto::CommitLearningCandidatesResponse,
                        shared::proto::CommitLearningCandidatesRequest,
                    >::default());
                    Ok(grpc.unary(probe, request).await)
                }
                "ClearText" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                        shared::proto::ClearTextResponse,
                        shared::proto::ClearTextRequest,
                    >::default());
                    Ok(grpc.unary(probe, request).await)
                }
                _ => panic!("unexpected commit-clear probe RPC: {path}"),
            }
        })
    }
}

#[test]
fn commit_learning_candidates_and_clear_text_combines_rpcs_and_falls_back_safely() {
    let mut service = IPCService::recovery_for_test(false);
    let probe = CommitClearProbe {
        commit_requests: Arc::default(),
        clear_requests: Arc::default(),
        last_clear_text_flag: Arc::new(AtomicBool::new(false)),
        report_text_cleared: Arc::new(AtomicBool::new(true)),
        failure_mode: Arc::new(std::sync::Mutex::new(CommitProbeFailure::None)),
    };
    let (channel, server) =
        super::test_support::spawn_local_grpc_server(service.runtime.as_ref(), probe.clone());
    service.attach_test_server_channel(channel);

    // 1. Combined RPC succeeds with text_cleared=true: skips separate ClearText,
    // bumps context_epoch, and clears input_ledger.
    service.record_successful_append("ka", INPUT_STYLE_ROMAN2KANA);
    let epoch_before = service.candidate_context_epoch();
    service
        .commit_learning_candidates_and_clear_text(&[(42, 1)])
        .unwrap();
    assert_eq!(probe.commit_requests.load(Ordering::Relaxed), 1);
    assert_eq!(probe.clear_requests.load(Ordering::Relaxed), 0);
    assert!(probe.last_clear_text_flag.load(Ordering::Acquire));
    assert_eq!(service.candidate_context_epoch(), epoch_before + 1);
    assert!(service.input_ledger_snapshot().0.operations.is_empty());

    // 2. Older server ignoring clear_text (text_cleared=false): falls back to ClearText.
    probe.report_text_cleared.store(false, Ordering::Release);
    service.record_successful_append("na", INPUT_STYLE_ROMAN2KANA);
    let epoch_before = service.candidate_context_epoch();
    service
        .commit_learning_candidates_and_clear_text(&[(43, 1)])
        .unwrap();
    assert_eq!(probe.commit_requests.load(Ordering::Relaxed), 2);
    assert_eq!(probe.clear_requests.load(Ordering::Relaxed), 1);
    assert_eq!(service.candidate_context_epoch(), epoch_before + 1);
    assert!(service.input_ledger_snapshot().0.operations.is_empty());

    // 3. Transport failure (Unavailable): never replays learning, falls back to ClearText.
    *probe.failure_mode.lock().unwrap() = CommitProbeFailure::Unavailable;
    service.record_successful_append("ha", INPUT_STYLE_ROMAN2KANA);
    let epoch_before = service.candidate_context_epoch();
    service
        .commit_learning_candidates_and_clear_text(&[(44, 1)])
        .unwrap();
    assert_eq!(probe.commit_requests.load(Ordering::Relaxed), 3);
    assert_eq!(probe.clear_requests.load(Ordering::Relaxed), 2);
    assert_eq!(service.candidate_context_epoch(), epoch_before + 1);
    assert!(service.input_ledger_snapshot().0.operations.is_empty());

    // 4. PermissionDenied: returns error directly without sending ClearText or bumping epoch.
    *probe.failure_mode.lock().unwrap() = CommitProbeFailure::PermissionDenied;
    service.record_successful_append("ma", INPUT_STYLE_ROMAN2KANA);
    let epoch_before = service.candidate_context_epoch();
    let denied = service
        .commit_learning_candidates_and_clear_text(&[(45, 1)])
        .unwrap_err();
    assert!(is_ipc_permission_denied(&denied));
    assert_eq!(probe.commit_requests.load(Ordering::Relaxed), 4);
    assert_eq!(probe.clear_requests.load(Ordering::Relaxed), 2);
    assert_eq!(service.candidate_context_epoch(), epoch_before);
    assert!(!service.input_ledger_snapshot().0.operations.is_empty());

    // 5. DeadlineExceeded: clear the ambiguous composition without restarting or replaying learning.
    *probe.failure_mode.lock().unwrap() = CommitProbeFailure::DeadlineExceeded;
    let epoch_before = service.candidate_context_epoch();
    service
        .commit_learning_candidates_and_clear_text(&[(46, 1)])
        .unwrap();
    assert_eq!(probe.commit_requests.load(Ordering::Relaxed), 5);
    assert_eq!(probe.clear_requests.load(Ordering::Relaxed), 3);
    assert!(!service.recovery_pending());
    assert_eq!(service.recovery.generation.load(Ordering::Acquire), 0);
    assert_eq!(service.candidate_context_epoch(), epoch_before + 1);
    assert!(service.input_ledger_snapshot().0.operations.is_empty());

    // 6. Empty commits: sends only ClearText.
    *probe.failure_mode.lock().unwrap() = CommitProbeFailure::None;
    service
        .commit_learning_candidates_and_clear_text(&[])
        .unwrap();
    assert_eq!(probe.commit_requests.load(Ordering::Relaxed), 5);
    assert_eq!(probe.clear_requests.load(Ordering::Relaxed), 4);

    server.abort();
}
