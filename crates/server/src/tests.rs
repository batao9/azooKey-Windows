#[tokio::test]
async fn settings_shutdown_requires_desktop_identity_and_current_process() {
    use azookey_server::PipeClient;
    use shared::proto::{azookey_service_server::AzookeyService, RequestShutdownRequest};
    use tonic::{Code, Request};

    let service = crate::service::MyAzookeyService::default();
    let pid = std::process::id();
    let request = |expected_process_id, management_allowed| {
        let mut request = Request::new(RequestShutdownRequest {
            expected_process_id,
        });
        request
            .extensions_mut()
            .insert(PipeClient::new(management_allowed));
        request
    };

    assert_eq!(
        service
            .request_shutdown(request(pid, false))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        service
            .request_shutdown(request(0, true))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert!(tokio::time::timeout(
        std::time::Duration::ZERO,
        service.shutdown_requested.notified()
    )
    .await
    .is_err());
    service.request_shutdown(request(pid, true)).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::ZERO,
        service.shutdown_requested.notified(),
    )
    .await
    .expect("request for the running server must signal shutdown");
}

#[tokio::test]
async fn jev_denied_request_never_waits_for_composition_lock() {
    use shared::proto::azookey_service_server::AzookeyService;
    let service = crate::service::MyAzookeyService::default();
    let _guard = service.mutation_lock.lock().await;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        service.rerank_candidates(tonic::Request::new(
            shared::proto::RerankCandidatesRequest {
                reading: "きしゃ".into(),
                candidates: vec!["記者".into(), "汽車".into()],
                allow_remote: true,
                ..Default::default()
            },
        )),
    )
    .await
    .expect("reranking must not acquire the composition lock")
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unauthenticated);
}

#[test]
fn jev_requires_explicit_permission_and_bounded_snapshot() {
    let mut request = shared::proto::RerankCandidatesRequest {
        reading: "きしゃ".into(),
        context: String::new(),
        candidates: vec!["記者".into(), "汽車".into()],
        allow_remote: false,
        request_id: 1,
    };
    assert!(!crate::service::valid_jev_request(&request));
    request.allow_remote = true;
    assert!(crate::service::valid_jev_request(&request));
    request.candidates.resize(33, "貴社".into());
    assert!(!crate::service::valid_jev_request(&request));
    request.candidates.truncate(2);
    request.context = "あ".repeat(2049);
    assert!(!crate::service::valid_jev_request(&request));
}

use crate::ffi::{decode_reconversion_readings, hiragana_boundary_fallback};
use crate::logging::resolve_log_path_from_roots;
use crate::service::{
    merge_reconversion_suggestions, retained_prepared_snapshot_count,
    validate_reconversion_surface, validate_shrink_offset, MyAzookeyService,
    MAX_RECONVERSION_SUGGESTIONS,
};
use shared::proto::Suggestion;
use std::{ffi::OsStr, path::Path};

#[tokio::test]
async fn unsupported_reconversion_does_not_claim_or_release_composition() {
    use azookey_server::{PipeClient, TonicNamedPipeServer};
    use futures_core::Stream;
    use shared::proto::{
        azookey_service_server::AzookeyService, ClearTextRequest, SetContextRequest,
        StartReconversionRequest,
    };
    use std::sync::Arc;
    use tonic::{transport::server::Connected, Code, Request};

    fn request<T>(body: T, client: &Arc<PipeClient>) -> Request<T> {
        let mut request = Request::new(body);
        request.extensions_mut().insert(Arc::clone(client));
        request
    }

    let path = format!(
        r"\\.\pipe\LOCAL\azookey_reconversion_owner_test_{}_{}",
        std::process::id(),
        crate::logging::next_request_id()
    );
    let mut incoming = Box::pin(TonicNamedPipeServer::new(&path).unwrap());
    let _first_pipe = ipc_transport::open_named_pipe_client(&path).unwrap();
    let first_transport = std::future::poll_fn(|cx| incoming.as_mut().poll_next(cx))
        .await
        .unwrap()
        .unwrap();
    let _second_pipe = ipc_transport::open_named_pipe_client(&path).unwrap();
    let second_transport = std::future::poll_fn(|cx| incoming.as_mut().poll_next(cx))
        .await
        .unwrap()
        .unwrap();
    let first = first_transport.connect_info();
    let second = second_transport.connect_info();
    let service = MyAzookeyService::default();
    {
        let _guard = service.mutation_lock.lock().await;
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            service.rerank_candidates(request(
                shared::proto::RerankCandidatesRequest::default(),
                &first,
            )),
        )
        .await
        .expect("authenticated reranking must not acquire the composition lock")
        .expect("desktop pipe identity must be allowed")
        .into_inner();
        assert_eq!(reply.selected_index, None);
    }
    // Unassigned CJK: reading inference is unsupported without needing a
    // dictionary or model fixture. No candidate generation is performed.
    let unsupported = StartReconversionRequest {
        surface: "\u{2fa1f}".into(),
        ..Default::default()
    };
    let skipped = service
        .start_reconversion(request(unsupported.clone(), &first))
        .await
        .unwrap()
        .into_inner();
    assert!(!skipped.applied);
    service
        .clear_text(request(ClearTextRequest::default(), &second))
        .await
        .expect("a no-op must not block a different connection");

    service
        .set_context(request(SetContextRequest::default(), &first))
        .await
        .unwrap();
    let skipped = service
        .start_reconversion(request(unsupported, &first))
        .await
        .unwrap()
        .into_inner();
    assert!(!skipped.applied);
    assert_eq!(
        service
            .clear_text(request(ClearTextRequest::default(), &second))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied,
        "a no-op must preserve the existing owner"
    );
    service
        .clear_text(request(ClearTextRequest::default(), &first))
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelled_replay_does_not_claim_the_next_composition() {
    use azookey_server::PipeClient;
    use shared::proto::{
        azookey_service_server::AzookeyService, AppendTextRequest, ReplaceCompositionRequest,
    };
    use tonic::Request;

    let service = MyAzookeyService::on_current_thread();
    let owner = PipeClient::new(true);
    let next = PipeClient::new(true);
    let mut replay = Request::new(ReplaceCompositionRequest::default());
    replay.extensions_mut().insert(owner.clone());
    let mut handshake = Request::new(AppendTextRequest::default());
    handshake.extensions_mut().insert(next.clone());

    let guard = service.mutation_lock.lock().await;
    let mut pending = service.replace_composition(replay);
    tokio::select! {
        biased;
        _ = &mut pending => panic!("replay must wait for the mutation lock"),
        _ = tokio::task::yield_now() => {}
    }
    service
        .append_text(handshake)
        .await
        .expect("handshake is independent");
    drop(pending);
    drop(guard);
    tokio::task::yield_now().await;
    let mut request = Request::new(());
    request.extensions_mut().insert(next);
    service
        .mutation_lock
        .lock()
        .await
        .authorize(&request, true, || panic!("nothing to release"))
        .unwrap();
    assert_eq!(std::sync::Arc::strong_count(&owner), 1);
}

#[tokio::test]
async fn mutation_lock_keeps_replace_transaction_exclusive() {
    let service = MyAzookeyService::default();
    let first = service.mutation_lock.lock().await;

    let second = tokio::time::timeout(
        std::time::Duration::from_millis(5),
        service.mutation_lock.lock(),
    )
    .await;
    assert!(second.is_err(), "second mutation must wait for first");

    drop(first);
    let _second = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        service.mutation_lock.lock(),
    )
    .await
    .expect("lock should become available");
}

#[test]
fn shrink_offset_accepts_long_compositions_without_narrowing() {
    for offset in [127, 128, 129, 1024, i32::MAX] {
        assert_eq!(
            validate_shrink_offset(offset).expect("non-negative offset"),
            offset
        );
    }
}

#[test]
fn shrink_offset_rejects_negative_values_before_swift_ffi() {
    let status = validate_shrink_offset(-1).expect_err("negative offset must fail");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

#[test]
fn reconversion_surface_bounds_are_checked_before_swift_ffi() {
    assert_eq!(validate_reconversion_surface("日本語").unwrap(), 3);
    assert!(validate_reconversion_surface("").is_err());
    assert!(validate_reconversion_surface(&"あ".repeat(129)).is_err());
}

#[test]
fn reconversion_reading_transport_preserves_embedded_newlines() {
    let readings = decode_reconversion_readings(r#"["キョウ\nニホン","コンニチ"]"#)
        .expect("valid reading JSON");

    assert_eq!(readings, ["キョウ\nニホン", "コンニチ"]);
    assert!(decode_reconversion_readings(r#"["valid",""]"#).is_err());
    assert!(decode_reconversion_readings("not-json").is_err());
}

#[test]
fn reconversion_merges_ambiguous_readings_while_preserving_the_surface() {
    let groups = vec![
        vec![
            Suggestion {
                text: "感じ".to_string(),
                corresponding_count: 9,
                candidate_id: 42,
                ..Suggestion::default()
            },
            Suggestion {
                text: "漢字".to_string(),
                ..Suggestion::default()
            },
        ],
        vec![
            Suggestion {
                text: "幹事".to_string(),
                candidate_id: 84,
                ..Suggestion::default()
            },
            Suggestion {
                text: "感じ".to_string(),
                ..Suggestion::default()
            },
        ],
    ];

    let suggestions = merge_reconversion_suggestions("漢字", "かんじ", &groups);
    let texts = suggestions
        .iter()
        .map(|suggestion| suggestion.text.as_str())
        .collect::<Vec<_>>();

    assert_eq!(texts, ["漢字", "感じ", "幹事"]);
    assert!(suggestions
        .iter()
        .all(|suggestion| suggestion.corresponding_count == 3));
    assert!(suggestions
        .iter()
        .all(|suggestion| suggestion.candidate_id == 0));
}

#[test]
fn reconversion_candidate_merge_is_bounded() {
    let group = (0..(MAX_RECONVERSION_SUGGESTIONS + 20))
        .map(|index| Suggestion {
            text: format!("候補{index}"),
            ..Suggestion::default()
        })
        .collect::<Vec<_>>();

    let suggestions = merge_reconversion_suggestions("元表記", "もとひょうき", &[group]);

    assert_eq!(suggestions.len(), MAX_RECONVERSION_SUGGESTIONS);
    assert_eq!(suggestions[0].text, "元表記");
}

#[test]
fn incomplete_move_to_last_preparation_rolls_back_all_server_snapshots() {
    assert_eq!(retained_prepared_snapshot_count(true, true, false, 16), 0);
    assert_eq!(retained_prepared_snapshot_count(false, true, true, 4), 0);
    assert_eq!(retained_prepared_snapshot_count(true, false, true, 4), 0);
    assert_eq!(retained_prepared_snapshot_count(true, true, true, 4), 4);
}

#[test]
fn boundary_fallback_materializes_the_exact_hiragana_cursor_prefix() {
    let fallback =
        hiragana_boundary_fallback("あるていどながい", 4, 6).expect("valid non-empty boundary");

    assert_eq!(fallback.hiragana.as_deref(), Some("あるていどながい"));
    assert_eq!(fallback.suggestions.len(), 1);
    assert_eq!(fallback.suggestions[0].text, "あるてい");
    assert_eq!(fallback.suggestions[0].subtext, "どながい");
    assert_eq!(fallback.suggestions[0].corresponding_count, 6);
    assert_eq!(fallback.suggestions[0].candidate_id, 0);
}

#[test]
fn boundary_fallback_rejects_empty_or_out_of_range_prefixes() {
    assert!(hiragana_boundary_fallback("ある", 0, 0).is_none());
    assert!(hiragana_boundary_fallback("ある", 3, 3).is_none());
    assert!(hiragana_boundary_fallback("ある", -1, 0).is_none());
}

#[test]
fn server_logs_use_app_data() {
    let path = resolve_log_path_from_roots(
        Some(OsStr::new("/users/test/roaming")),
        Path::new("/users/test/temp"),
        "server.log",
    );

    assert_eq!(
        path,
        Path::new("/users/test/roaming/Azookey/logs/server.log")
    );
}

#[test]
fn server_logs_fall_back_to_temp_instead_of_install_directory() {
    let install_directory = Path::new("/program-files/Azookey");
    let path = resolve_log_path_from_roots(
        Some(OsStr::new("")),
        Path::new("/users/test/temp"),
        "server.log",
    );

    assert_eq!(path, Path::new("/users/test/temp/Azookey/logs/server.log"));
    assert!(!path.starts_with(install_directory));
}

#[test]
fn crash_trace_sink_overwrites_in_place_as_valid_json_without_stale_tail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("logs").join("server-crash-trace.json");
    let mut sink = crate::crash_trace::ServerCrashTraceSink::default();

    sink.write_to_path(
        &path,
        &crate::crash_trace::CrashTraceFields {
            component: "swift",
            operation: "GetComposedText",
            stage: "requestCandidates",
            state: "begin",
            details: &"long_detail=1234567890;".repeat(20),
        },
    )
    .expect("begin trace write should succeed");

    let begin_text = std::fs::read_to_string(&path).expect("begin trace should be readable");
    assert_eq!(
        begin_text.len(),
        crate::crash_trace::SERVER_CRASH_TRACE_SLOT_BYTES
    );
    assert!(crate::crash_trace::crash_trace_is_in_progress(&begin_text));
    let begin_json: serde_json::Value =
        serde_json::from_str(&begin_text).expect("begin trace must be valid JSON");
    assert_eq!(begin_json["state"], "begin");

    sink.write_to_path(
        &path,
        &crate::crash_trace::CrashTraceFields {
            component: "swift",
            operation: "GetComposedText",
            stage: "requestCandidates",
            state: "completed",
            details: "ok",
        },
    )
    .expect("completed trace write should succeed");

    let completed_text =
        std::fs::read_to_string(&path).expect("completed trace should be readable");
    assert_eq!(
        completed_text.len(),
        crate::crash_trace::SERVER_CRASH_TRACE_SLOT_BYTES
    );
    assert!(!crate::crash_trace::crash_trace_is_in_progress(
        &completed_text
    ));
    let completed_json: serde_json::Value =
        serde_json::from_str(&completed_text).expect("completed trace must be valid JSON");
    assert_eq!(completed_json["state"], "completed");
    assert_eq!(completed_json["details"], "ok");

    sink.reset();
}

#[test]
fn crash_trace_sink_truncates_oversized_details_to_valid_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("server-crash-trace.json");
    let mut sink = crate::crash_trace::ServerCrashTraceSink::default();
    let oversized = "あ\"".repeat(2000);

    sink.write_to_path(
        &path,
        &crate::crash_trace::CrashTraceFields {
            component: "swift",
            operation: "GetComposedText",
            stage: "requestCandidates",
            state: "begin",
            details: &oversized,
        },
    )
    .expect("oversized trace write should succeed");

    let text = std::fs::read_to_string(&path).expect("trace should be readable");
    assert_eq!(
        text.len(),
        crate::crash_trace::SERVER_CRASH_TRACE_SLOT_BYTES
    );
    assert!(crate::crash_trace::crash_trace_is_in_progress(&text));
    let json: serde_json::Value =
        serde_json::from_str(&text).expect("truncated trace must remain valid JSON");
    assert_eq!(json["state"], "begin");
    assert!(json["details"].as_str().is_some_and(|s| !s.is_empty()));

    sink.reset();
}

#[test]
fn server_log_level_from_bytes_matches_all_levels_case_insensitively() {
    use crate::logging::{server_log_level_from_bytes, ServerLogLevel};

    assert_eq!(server_log_level_from_bytes(b"off"), ServerLogLevel::Off);
    assert_eq!(server_log_level_from_bytes(b"ERROR"), ServerLogLevel::Error);
    assert_eq!(server_log_level_from_bytes(b"warn"), ServerLogLevel::Warn);
    assert_eq!(
        server_log_level_from_bytes(b"WARNING"),
        ServerLogLevel::Warn
    );
    assert_eq!(server_log_level_from_bytes(b"Info"), ServerLogLevel::Info);
    assert_eq!(server_log_level_from_bytes(b"debug"), ServerLogLevel::Debug);
    assert_eq!(server_log_level_from_bytes(b""), ServerLogLevel::Warn);
}

#[test]
fn crash_trace_sink_handles_concurrent_writers_and_poisoned_mutex_recovery() {
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = Arc::new(dir.path().join("server-crash-trace.json"));
    let sink = Arc::new(Mutex::new(
        crate::crash_trace::ServerCrashTraceSink::default(),
    ));

    let mut handles = Vec::new();
    for worker in 0..4 {
        let sink = Arc::clone(&sink);
        let path = Arc::clone(&path);
        handles.push(std::thread::spawn(move || {
            for iter in 0..25 {
                let details = format!("worker={worker};iter={iter}");
                let fields = crate::crash_trace::CrashTraceFields {
                    component: "swift",
                    operation: if worker % 2 == 0 {
                        "GetComposedText"
                    } else {
                        "Warmup"
                    },
                    stage: "requestCandidates",
                    state: if iter % 2 == 0 { "begin" } else { "completed" },
                    details: &details,
                };
                let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.write_or_open(|| (*path).clone(), &fields);
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker should not panic");
    }

    // Simulate a poisoned mutex while the crash trace file is mapped.
    let sink_for_panic = Arc::clone(&sink);
    let _ = std::thread::spawn(move || {
        let _guard = sink_for_panic.lock().unwrap();
        panic!("simulated crash inside sink lock");
    })
    .join();
    assert!(sink.is_poisoned());

    {
        let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.write_or_open(
            || (*path).clone(),
            &crate::crash_trace::CrashTraceFields {
                component: "rust",
                operation: "panic",
                stage: "panic_hook",
                state: "error",
                details: "recovered",
            },
        );
    }

    let text = std::fs::read_to_string(&*path).expect("trace should be readable");
    let json: serde_json::Value =
        serde_json::from_str(&text).expect("final trace must be valid JSON");
    assert_eq!(json["state"], "error");
    assert_eq!(json["details"], "recovered");

    sink.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .reset();
}

#[test]
fn crash_trace_sink_latches_open_failure_until_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Using an existing directory path as the trace file path forces OpenOptions to fail.
    let bad_path = dir.path().join("as_dir");
    std::fs::create_dir(&bad_path).expect("create dir");
    let mut sink = crate::crash_trace::ServerCrashTraceSink::default();
    let fields = crate::crash_trace::CrashTraceFields {
        component: "swift",
        operation: "GetComposedText",
        stage: "requestCandidates",
        state: "begin",
        details: "test",
    };

    let mut resolve_calls = 0usize;
    sink.write_or_open(
        || {
            resolve_calls += 1;
            bad_path.clone()
        },
        &fields,
    );
    sink.write_or_open(
        || {
            resolve_calls += 1;
            bad_path.clone()
        },
        &fields,
    );
    assert_eq!(
        resolve_calls, 1,
        "latched open failure must skip repeated hot-path retries"
    );

    sink.reset();
    let good_path = dir.path().join("server-crash-trace.json");
    sink.write_or_open(
        || {
            resolve_calls += 1;
            good_path.clone()
        },
        &fields,
    );
    assert_eq!(resolve_calls, 2);
    let text = std::fs::read_to_string(&good_path).expect("trace after reset should succeed");
    assert!(crate::crash_trace::crash_trace_is_in_progress(&text));
    sink.reset();
}
