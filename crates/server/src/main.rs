#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod logging;
mod crash_trace;
mod ffi;
mod service;
#[cfg(test)]
mod tests;

use azookey_server::TonicNamedPipeServer;
use crash_trace::{
    log_and_consume_previous_crash_trace_if_incomplete, log_previous_crash_trace,
    preserve_crash_trace_if_incomplete, write_crash_trace_file, write_server_crash_trace,
    LAUNCHER_CRASH_TRACE_FILE_NAME, LAUNCHER_PREVIOUS_CRASH_TRACE_FILE_NAME,
    SERVER_CRASH_TRACE_FILE_NAME, SERVER_PREVIOUS_CRASH_TRACE_FILE_NAME,
};
use ffi::{
    initialize, register_server_log_callbacks, set_request_id,
    swift_flush_learning_selection_overrides, warmup,
};
use logging::{
    elapsed_ms, install_panic_hook, log_event, next_request_id,
    reload_server_logging_from_settings, warmup_skip_reason, ServerLogLevel, WARMUP_INTERVAL_SECS,
    WARMUP_RECENT_INPUT_SKIP_MS,
};
use service::MyAzookeyService;
use shared::proto::azookey_service_server::AzookeyServiceServer;
use shared::server_pipe_path;
use std::time::Instant;
use tonic::transport::Server;
use tonic_reflection::server::Builder as ReflectionBuilder;
use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    shared::enable_redirection_guard().map_err(std::io::Error::other)?;
    install_panic_hook();
    let log_paths = reload_server_logging_from_settings();
    if let Some(trace) = preserve_crash_trace_if_incomplete(
        SERVER_CRASH_TRACE_FILE_NAME,
        SERVER_PREVIOUS_CRASH_TRACE_FILE_NAME,
    ) {
        log_previous_crash_trace("previous server crash trace", &trace);
    }
    log_and_consume_previous_crash_trace_if_incomplete(
        LAUNCHER_PREVIOUS_CRASH_TRACE_FILE_NAME,
        "previous launcher startup crash trace",
    );
    write_server_crash_trace("rust", "server_startup", "main", "begin", "");
    if let Some(log_paths) = log_paths {
        log_event(
            ServerLogLevel::Info,
            &format!(
                "AzookeyServer started (log_path={} performance_log_path={})",
                log_paths.server_log.display(),
                log_paths.performance_log.display()
            ),
        );
    }
    register_server_log_callbacks();

    // Keep IME RPC latency predictable when other applications saturate the CPU.
    unsafe {
        match SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) {
            Ok(()) => log_event_lazy!(ServerLogLevel::Info, "process priority set to HIGH"),
            Err(e) => log_event_lazy!(ServerLogLevel::Info, "SetPriorityClass failed: {e}"),
        }
    }

    let current_exe = std::env::current_exe()?;
    let parent_dir = current_exe
        .parent()
        .ok_or_else(|| std::io::Error::other("failed to get executable parent directory"))?;
    let parent_dir_str = parent_dir
        .to_str()
        .ok_or_else(|| std::io::Error::other("executable path is not valid UTF-8"))?;
    initialize(parent_dir_str).map_err(std::io::Error::other)?;

    let service = MyAzookeyService::on_current_thread();
    let shutdown_requested = service.shutdown_requested.clone();

    tokio::spawn(async {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(WARMUP_INTERVAL_SECS));
        interval.tick().await;

        loop {
            interval.tick().await;
            tokio::task::yield_now().await;

            let request_id = next_request_id();
            if let Some(reason) = warmup_skip_reason() {
                let details = reason.details();
                log_event_lazy!(
                    ServerLogLevel::Debug,
                    "request_id={request_id} [warmup] skipped {details}"
                );
                performance_event_lazy!(request_id, "warmup", "skip", 0, "{details}");
                continue;
            }

            log_event_lazy!(
                ServerLogLevel::Debug,
                "request_id={request_id} [warmup] schedule_start interval_secs={WARMUP_INTERVAL_SECS};recent_input_skip_ms={WARMUP_RECENT_INPUT_SKIP_MS}"
            );
            set_request_id(request_id);
            let schedule_start = Instant::now();
            let scheduled = warmup();
            let schedule_elapsed_ms = elapsed_ms(schedule_start);
            if scheduled {
                performance_event_lazy!(
                    request_id,
                    "warmup",
                    "schedule",
                    schedule_elapsed_ms,
                    "status=scheduled"
                );
                log_event_lazy!(
                    ServerLogLevel::Debug,
                    "request_id={request_id} [warmup] scheduled elapsed_ms={schedule_elapsed_ms}"
                );
            } else {
                performance_event_lazy!(
                    request_id,
                    "warmup",
                    "skip",
                    schedule_elapsed_ms,
                    "reason=warmup_in_progress"
                );
                log_event_lazy!(
                    ServerLogLevel::Debug,
                    "request_id={request_id} [warmup] skipped reason=warmup_in_progress elapsed_ms={schedule_elapsed_ms}"
                );
            }
        }
    });

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut rpc = tokio::task::spawn_blocking(move || serve_rpc(service, stopped));
    let result = tokio::select! {
        result = &mut rpc => result,
        _ = wait_for_shutdown_signal(&shutdown_requested) => {
            // Flush on Swift's thread before draining connected clients.
            swift_flush_learning_selection_overrides();
            let _ = stop.send(());
            rpc.await
        }
    };
    swift_flush_learning_selection_overrides();
    result??;
    Ok(())
}

// Keep pipe I/O and independent RPCs progressing during synchronous conversion.
#[tokio::main(flavor = "current_thread")]
async fn serve_rpc(
    service: MyAzookeyService,
    stopped: tokio::sync::oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let reflection_service = ReflectionBuilder::configure()
        .register_encoded_file_descriptor_set(shared::proto::FILE_DESCRIPTOR_SET)
        .build_v1()
        .map_err(std::io::Error::other)?;

    let pipe_path = server_pipe_path()?;
    let incoming = TonicNamedPipeServer::new_with_first_pipe_callback(pipe_path, move || {
        log_event_lazy!(ServerLogLevel::Info, "AzookeyServer listening");
        write_server_crash_trace(
            "rust",
            "server_startup",
            "listening",
            "completed",
            &format!("pipe={pipe_path}"),
        );
        write_crash_trace_file(
            LAUNCHER_CRASH_TRACE_FILE_NAME,
            "rust",
            "server_startup",
            "server_listening",
            "completed",
            &format!("server_pid={};pipe={pipe_path}", std::process::id()),
        );
    })?;

    Server::builder()
        .add_service(AzookeyServiceServer::new(service))
        .add_service(reflection_service)
        .serve_with_incoming_shutdown(incoming, async {
            let _ = stopped.await;
        })
        .await
        .map_err(|error| {
            log_event(
                ServerLogLevel::Error,
                &format!("AzookeyServer terminated with error: {error}"),
            );
            std::io::Error::other(error)
        })
}

async fn wait_for_shutdown_signal(shutdown_requested: &tokio::sync::Notify) {
    let mut ctrl_c = tokio::signal::windows::ctrl_c().ok();
    let mut ctrl_close = tokio::signal::windows::ctrl_close().ok();
    let mut ctrl_logoff = tokio::signal::windows::ctrl_logoff().ok();
    let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown().ok();

    tokio::select! {
        _ = shutdown_requested.notified() => {}
        _ = async {
            match ctrl_c.as_mut() {
                Some(signal) => {
                    let _ = signal.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        } => {}
        _ = async {
            match ctrl_close.as_mut() {
                Some(signal) => {
                    let _ = signal.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        } => {}
        _ = async {
            match ctrl_logoff.as_mut() {
                Some(signal) => {
                    let _ = signal.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        } => {}
        _ = async {
            match ctrl_shutdown.as_mut() {
                Some(signal) => {
                    let _ = signal.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}
