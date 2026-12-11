use shared::AppConfig;
use std::{
    backtrace::Backtrace,
    borrow::Cow,
    ffi::{c_char, CStr, OsStr},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SERVER_LOG_FILE_NAME: &str = "server.log";
const SERVER_PERFORMANCE_LOG_FILE_NAME: &str = "server-performance.tsv";
const SERVER_PERFORMANCE_LOG_HEADER: &str =
    "timestamp_ms\trequest_id\tcomponent\toperation\tstage\telapsed_ms\tdetails";
const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const LOG_FLUSH_ACK_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const WARMUP_INTERVAL_SECS: u64 = 30;
pub(crate) const WARMUP_RECENT_INPUT_SKIP_MS: u64 = 2_000;

static SERVER_LOG_WORKER: OnceLock<ServerLogWorker> = OnceLock::new();
static SERVER_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static SERVER_PERFORMANCE_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static SERVER_LOG_LEVEL: AtomicU8 = AtomicU8::new(ServerLogLevel::Warn as u8);
static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(1);
const SERVER_GENERATED_REQUEST_ID_PREFIX: u64 = 1 << 63;
static SERVER_SESSION_ID: OnceLock<u64> = OnceLock::new();
static SERVER_REQUESTS_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static LAST_INPUT_REQUEST_FINISHED_MS: AtomicU64 = AtomicU64::new(0);
static MONOTONIC_START: OnceLock<Instant> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum ServerLogLevel {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl ServerLogLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Error,
            2 => Self::Warn,
            3 => Self::Info,
            4 => Self::Debug,
            _ => Self::Off,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LogPaths {
    pub(crate) server_log: PathBuf,
    pub(crate) performance_log: PathBuf,
}

#[derive(Default)]
struct ServerLogSinks {
    normal: Option<RotatingLogSink>,
    performance: Option<RotatingLogSink>,
}

impl ServerLogSinks {
    fn flush_all(&mut self) {
        if let Some(sink) = self.normal.as_mut() {
            sink.flush();
        }
        if let Some(sink) = self.performance.as_mut() {
            sink.flush();
        }
    }
}

struct ServerLogWorker {
    sender: mpsc::Sender<ServerLogCommand>,
}

#[derive(Default)]
struct ServerLogConfigureResult {
    normal_enabled: bool,
    performance_enabled: bool,
}

enum ServerLogCommand {
    Configure {
        paths: Option<LogPaths>,
        ack: mpsc::Sender<ServerLogConfigureResult>,
    },
    WriteLog(String),
    WritePerformance(String),
    Flush(mpsc::Sender<()>),
}

struct RotatingLogSink {
    path: PathBuf,
    writer: BufWriter<File>,
    bytes_written: u64,
    header: Option<&'static str>,
    last_flush: Instant,
}

impl RotatingLogSink {
    fn open(path: PathBuf, header: Option<&'static str>) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        rotate_existing_log_if_needed(&path)?;

        let bytes_written = path.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        let needs_header = header.is_some() && bytes_written == 0;
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut sink = Self {
            path,
            writer: BufWriter::new(file),
            bytes_written,
            header,
            last_flush: Instant::now(),
        };

        if needs_header {
            if let Some(header) = sink.header {
                sink.write_raw_line(header)?;
                sink.flush();
            }
        }

        Ok(sink)
    }

    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let line_bytes = line.len() as u64 + 1;
        if self.bytes_written.saturating_add(line_bytes) > LOG_MAX_BYTES {
            self.rotate()?;
        }

        self.write_raw_line(line)?;
        if self.last_flush.elapsed() >= LOG_FLUSH_INTERVAL {
            self.flush();
        }

        Ok(())
    }

    fn write_raw_line(&mut self, line: &str) -> std::io::Result<()> {
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.bytes_written = self.bytes_written.saturating_add(line.len() as u64 + 1);
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.flush();
        let rotated_path = rotated_log_path(&self.path);
        match fs::remove_file(&rotated_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match fs::rename(&self.path, rotated_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.writer = BufWriter::new(file);
        self.bytes_written = 0;
        self.last_flush = Instant::now();

        if let Some(header) = self.header {
            self.write_raw_line(header)?;
        }

        Ok(())
    }

    fn flush(&mut self) {
        let _ = self.writer.flush();
        self.last_flush = Instant::now();
    }
}

fn rotated_log_path(path: &std::path::Path) -> PathBuf {
    let Some(file_name) = path.file_name() else {
        return path.with_extension("1");
    };
    let mut rotated_file_name = file_name.to_os_string();
    rotated_file_name.push(".1");
    path.with_file_name(rotated_file_name)
}

fn rotate_existing_log_if_needed(path: &std::path::Path) -> std::io::Result<()> {
    let Ok(metadata) = path.metadata() else {
        return Ok(());
    };

    if metadata.len() <= LOG_MAX_BYTES {
        return Ok(());
    }

    let rotated_path = rotated_log_path(path);
    match fs::remove_file(&rotated_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::rename(path, rotated_path)
}

fn server_log_worker() -> &'static ServerLogWorker {
    SERVER_LOG_WORKER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("azookey-server-log-writer".to_owned())
            .spawn(move || server_log_worker_loop(receiver))
            .expect("failed to spawn azookey server log writer");
        ServerLogWorker { sender }
    })
}

fn server_log_worker_loop(receiver: mpsc::Receiver<ServerLogCommand>) {
    let mut sinks = ServerLogSinks::default();

    loop {
        match receiver.recv_timeout(LOG_FLUSH_INTERVAL) {
            Ok(command) => handle_server_log_command(&mut sinks, command),
            Err(mpsc::RecvTimeoutError::Timeout) => sinks.flush_all(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                sinks.flush_all();
                break;
            }
        }
    }
}

fn handle_server_log_command(sinks: &mut ServerLogSinks, command: ServerLogCommand) {
    match command {
        ServerLogCommand::Configure { paths, ack } => {
            let result = configure_server_log_sinks(sinks, paths);
            let _ = ack.send(result);
        }
        ServerLogCommand::WriteLog(line) => {
            if let Some(sink) = sinks.normal.as_mut() {
                eprintln!("{line}");
                let _ = sink.write_line(&line);
            }
        }
        ServerLogCommand::WritePerformance(line) => {
            if let Some(sink) = sinks.performance.as_mut() {
                let _ = sink.write_line(&line);
            }
        }
        ServerLogCommand::Flush(ack) => {
            sinks.flush_all();
            let _ = ack.send(());
        }
    }
}

fn configure_server_log_sinks(
    sinks: &mut ServerLogSinks,
    paths: Option<LogPaths>,
) -> ServerLogConfigureResult {
    sinks.flush_all();
    *sinks = ServerLogSinks::default();

    let Some(paths) = paths else {
        return ServerLogConfigureResult::default();
    };

    sinks.normal = match RotatingLogSink::open(paths.server_log, None) {
        Ok(sink) => Some(sink),
        Err(error) => {
            eprintln!("Failed to open server log file: {error}");
            None
        }
    };
    sinks.performance =
        match RotatingLogSink::open(paths.performance_log, Some(SERVER_PERFORMANCE_LOG_HEADER)) {
            Ok(sink) => Some(sink),
            Err(error) => {
                eprintln!("Failed to open server performance log file: {error}");
                None
            }
        };

    ServerLogConfigureResult {
        normal_enabled: sinks.normal.is_some(),
        performance_enabled: sinks.performance.is_some(),
    }
}

fn send_server_log_command(command: ServerLogCommand) {
    if let Err(error) = server_log_worker().sender.send(command) {
        eprintln!("Failed to send server log command: {error}");
    }
}

pub(crate) fn should_log(level: ServerLogLevel) -> bool {
    if level == ServerLogLevel::Off {
        return false;
    }

    SERVER_LOG_ENABLED.load(Ordering::Relaxed)
        && level <= ServerLogLevel::from_u8(SERVER_LOG_LEVEL.load(Ordering::Relaxed))
}

pub(crate) fn should_log_performance() -> bool {
    SERVER_PERFORMANCE_LOG_ENABLED.load(Ordering::Relaxed)
        && ServerLogLevel::from_u8(SERVER_LOG_LEVEL.load(Ordering::Relaxed))
            >= ServerLogLevel::Debug
}

macro_rules! log_event_lazy {
    ($level:expr, $($arg:tt)*) => {{
        let level = $level;
        if crate::logging::should_log(level) {
            crate::logging::log_event(level, &format!($($arg)*));
        }
    }};
}

macro_rules! performance_event_lazy {
    ($request_id:expr, $operation:expr, $stage:expr, $elapsed_ms:expr, $($arg:tt)*) => {{
        if crate::logging::should_log_performance() {
            crate::logging::log_performance_event(
                $request_id,
                "rust",
                $operation,
                $stage,
                $elapsed_ms,
                &format!($($arg)*),
            );
        }
    }};
}

pub(crate) fn next_request_id() -> u64 {
    SERVER_GENERATED_REQUEST_ID_PREFIX | REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn request_id_or_next(request_id: u64) -> u64 {
    if request_id == 0 {
        next_request_id()
    } else {
        request_id
    }
}

pub(crate) fn server_session_id() -> u64 {
    *SERVER_SESSION_ID.get_or_init(|| {
        let session_id = (u64::from(std::process::id()) << 32) ^ (now_timestamp_millis() as u64);
        session_id.max(1)
    })
}

pub(crate) fn elapsed_ms(start: Instant) -> u128 {
    start.elapsed().as_millis()
}

pub(crate) fn performance_instant(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}

pub(crate) fn add_elapsed_ms(total: &mut u128, start: Option<Instant>) {
    if let Some(start) = start {
        *total += elapsed_ms(start);
    }
}

fn monotonic_millis() -> u64 {
    let elapsed = MONOTONIC_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX)
}

fn record_input_request_finished() {
    LAST_INPUT_REQUEST_FINISHED_MS.store(monotonic_millis().max(1), Ordering::Release);
}

pub(crate) struct ServerRequestGuard {
    is_input_request: bool,
}

impl ServerRequestGuard {
    pub(crate) fn begin(is_input_request: bool) -> Self {
        SERVER_REQUESTS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Self { is_input_request }
    }
}

impl Drop for ServerRequestGuard {
    fn drop(&mut self) {
        if self.is_input_request {
            record_input_request_finished();
        }
        SERVER_REQUESTS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) enum WarmupSkipReason {
    ActiveComposition,
    RequestInFlight { in_flight: u64 },
    RecentInput { elapsed_ms: u64 },
}

impl WarmupSkipReason {
    pub(crate) fn details(&self) -> String {
        match self {
            Self::ActiveComposition => "reason=active_composition".to_owned(),
            Self::RequestInFlight { in_flight } => {
                format!("reason=request_in_flight;in_flight={in_flight}")
            }
            Self::RecentInput { elapsed_ms } => format!(
                "reason=recent_input;elapsed_ms={elapsed_ms};skip_ms={WARMUP_RECENT_INPUT_SKIP_MS}"
            ),
        }
    }
}

pub(crate) fn warmup_skip_reason() -> Option<WarmupSkipReason> {
    if crate::ffi::has_active_composition() {
        return Some(WarmupSkipReason::ActiveComposition);
    }

    let in_flight = SERVER_REQUESTS_IN_FLIGHT.load(Ordering::Acquire);
    if in_flight > 0 {
        return Some(WarmupSkipReason::RequestInFlight { in_flight });
    }

    let last_input_finished_ms = LAST_INPUT_REQUEST_FINISHED_MS.load(Ordering::Acquire);
    if last_input_finished_ms > 0 {
        let elapsed_ms = monotonic_millis().saturating_sub(last_input_finished_ms);
        if elapsed_ms < WARMUP_RECENT_INPUT_SKIP_MS {
            return Some(WarmupSkipReason::RecentInput { elapsed_ms });
        }
    }

    None
}

pub(crate) fn now_timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

pub(crate) fn resolve_log_path(file_name: &str) -> PathBuf {
    resolve_log_path_from_roots(
        std::env::var_os("APPDATA").as_deref(),
        &std::env::temp_dir(),
        file_name,
    )
}

pub(crate) fn resolve_log_path_from_roots(
    app_data: Option<&OsStr>,
    temporary_directory: &Path,
    file_name: &str,
) -> PathBuf {
    let root = app_data
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| temporary_directory.to_path_buf());
    root.join("Azookey").join("logs").join(file_name)
}

fn configure_server_logging(config: &AppConfig) -> Option<LogPaths> {
    crate::service::set_jev_conversion_enabled(config.general.jev_conversion);
    let level = server_log_level_from_str(&config.debug.server_log_level);
    SERVER_LOG_LEVEL.store(level as u8, Ordering::Relaxed);
    crate::crash_trace::set_crash_trace_enabled(config.debug.server_crash_trace_enabled);
    crate::crash_trace::reset_server_crash_trace_sink();

    let paths = config.debug.server_log_enabled.then(|| LogPaths {
        server_log: resolve_log_path(SERVER_LOG_FILE_NAME),
        performance_log: resolve_log_path(SERVER_PERFORMANCE_LOG_FILE_NAME),
    });
    let (ack_tx, ack_rx) = mpsc::channel();
    send_server_log_command(ServerLogCommand::Configure {
        paths: paths.clone(),
        ack: ack_tx,
    });

    match ack_rx.recv_timeout(LOG_FLUSH_ACK_TIMEOUT) {
        Ok(result) => {
            SERVER_LOG_ENABLED.store(result.normal_enabled, Ordering::Relaxed);
            SERVER_PERFORMANCE_LOG_ENABLED.store(result.performance_enabled, Ordering::Relaxed);
        }
        Err(error) => {
            SERVER_LOG_ENABLED.store(false, Ordering::Relaxed);
            SERVER_PERFORMANCE_LOG_ENABLED.store(false, Ordering::Relaxed);
            eprintln!("Timed out configuring server logging: {error}");
        }
    }

    paths
}

pub(crate) fn reload_server_logging_from_settings() -> Option<LogPaths> {
    let config = AppConfig::read().unwrap_or_default();
    configure_server_logging(&config)
}

pub(crate) fn flush_server_logs() {
    let (ack_tx, ack_rx) = mpsc::channel();
    send_server_log_command(ServerLogCommand::Flush(ack_tx));
    if let Err(error) = ack_rx.recv_timeout(LOG_FLUSH_ACK_TIMEOUT) {
        eprintln!("Timed out flushing server logs: {error}");
    }
}

pub(crate) fn log_event(level: ServerLogLevel, message: &str) {
    log_event_with_component(None, level, message);
}

fn log_event_with_component(component: Option<&str>, level: ServerLogLevel, message: &str) {
    if !should_log(level) {
        return;
    }

    let level_label = if let Some(component) = component {
        format!("{component}/{}", level.as_str())
    } else {
        level.as_str().to_owned()
    };
    let line = format!("[{}] [{}] {}", now_timestamp_millis(), level_label, message);

    send_server_log_command(ServerLogCommand::WriteLog(line));
}

fn sanitize_performance_field(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '\t' | '\r' | '\n' => ' ',
            _ => ch,
        })
        .collect()
}

pub(crate) fn log_performance_event(
    request_id: u64,
    component: &str,
    operation: &str,
    stage: &str,
    elapsed_ms: u128,
    details: &str,
) {
    if !should_log_performance() {
        return;
    }

    let line = format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
        now_timestamp_millis(),
        request_id,
        sanitize_performance_field(component),
        sanitize_performance_field(operation),
        sanitize_performance_field(stage),
        elapsed_ms,
        sanitize_performance_field(details),
    );

    send_server_log_command(ServerLogCommand::WritePerformance(line));
}

pub(crate) fn optional_cstr_cow<'a>(ptr: *const c_char) -> Cow<'a, str> {
    if ptr.is_null() {
        return Cow::Borrowed("");
    }

    unsafe { CStr::from_ptr(ptr) }.to_string_lossy()
}

pub(crate) fn server_log_level_from_bytes(bytes: &[u8]) -> ServerLogLevel {
    if bytes.eq_ignore_ascii_case(b"OFF") {
        ServerLogLevel::Off
    } else if bytes.eq_ignore_ascii_case(b"ERROR") {
        ServerLogLevel::Error
    } else if bytes.eq_ignore_ascii_case(b"WARN") || bytes.eq_ignore_ascii_case(b"WARNING") {
        ServerLogLevel::Warn
    } else if bytes.eq_ignore_ascii_case(b"INFO") {
        ServerLogLevel::Info
    } else if bytes.eq_ignore_ascii_case(b"DEBUG") {
        ServerLogLevel::Debug
    } else {
        ServerLogLevel::Warn
    }
}

fn server_log_level_from_str(level: &str) -> ServerLogLevel {
    server_log_level_from_bytes(level.as_bytes())
}

fn server_log_level_from_cstr(level: *const c_char) -> ServerLogLevel {
    if level.is_null() {
        return ServerLogLevel::Warn;
    }

    server_log_level_from_bytes(unsafe { CStr::from_ptr(level) }.to_bytes())
}

#[no_mangle]
pub extern "C" fn AzookeyServerLogEnabled() -> bool {
    SERVER_LOG_ENABLED.load(Ordering::Relaxed)
}

#[no_mangle]
pub extern "C" fn AzookeyServerLogLevelEnabled(level: *const c_char) -> bool {
    if !SERVER_LOG_ENABLED.load(Ordering::Relaxed) {
        return false;
    }

    should_log(server_log_level_from_cstr(level))
}

#[no_mangle]
pub extern "C" fn AzookeyServerPerformanceLogEnabled() -> bool {
    should_log_performance()
}

#[no_mangle]
pub extern "C" fn AzookeyServerLogFromSwift(level: *const c_char, message: *const c_char) {
    if !SERVER_LOG_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    let level = server_log_level_from_cstr(level);
    if !should_log(level) {
        return;
    }

    let message = optional_cstr_cow(message);
    log_event_with_component(Some("SWIFT"), level, &message);
}

#[no_mangle]
pub extern "C" fn AzookeyServerPerformanceLogFromSwift(
    request_id: u64,
    operation: *const c_char,
    stage: *const c_char,
    elapsed_ms: u64,
    details: *const c_char,
) {
    if !should_log_performance() {
        return;
    }

    log_performance_event(
        request_id,
        "swift",
        &optional_cstr_cow(operation),
        &optional_cstr_cow(stage),
        elapsed_ms as u128,
        &optional_cstr_cow(details),
    );
}

#[no_mangle]
pub extern "C" fn AzookeyServerLogFlushFromSwift() {
    flush_server_logs();
}

pub(crate) fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let payload = if let Some(message) = panic_info.payload().downcast_ref::<&str>() {
            (*message).to_owned()
        } else if let Some(message) = panic_info.payload().downcast_ref::<String>() {
            message.clone()
        } else {
            "<non-string panic payload>".to_owned()
        };

        let location = panic_info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "<unknown>".to_owned());

        let backtrace = Backtrace::force_capture();
        crate::crash_trace::write_server_crash_trace(
            "rust",
            "panic",
            "panic_hook",
            "error",
            &format!("payload={payload};location={location}"),
        );
        log_event(
            ServerLogLevel::Error,
            &format!("payload={payload}; location={location}; backtrace={backtrace}"),
        );
        flush_server_logs();

        default_hook(panic_info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn performance_log_header_uses_component_column_without_blank_line() {
        assert_eq!(
            SERVER_PERFORMANCE_LOG_HEADER,
            "timestamp_ms\trequest_id\tcomponent\toperation\tstage\telapsed_ms\tdetails"
        );
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let log_path = temp_dir.path().join(SERVER_PERFORMANCE_LOG_FILE_NAME);
        let mut sink =
            RotatingLogSink::open(log_path.clone(), Some(SERVER_PERFORMANCE_LOG_HEADER))
                .expect("open sink");
        sink.write_line("1000\t1\trust\tappend_text\ttotal\t5\tstatus=success")
            .expect("write row");
        sink.flush();

        let contents = fs::read_to_string(&log_path).expect("read log");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], SERVER_PERFORMANCE_LOG_HEADER);
        assert_eq!(
            lines[1],
            "1000\t1\trust\tappend_text\ttotal\t5\tstatus=success"
        );
    }
}
