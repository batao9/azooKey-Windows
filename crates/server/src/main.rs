#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use azookey_server::{CompositionOwner, PipeClient, TonicNamedPipeServer};
use tonic::{transport::Server, Request, Response, Status};
use tonic_reflection::server::Builder as ReflectionBuilder;
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Memory::{
                CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE,
                MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
            },
            Threading::{GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS},
        },
    },
};

use shared::proto::azookey_service_server::{AzookeyService, AzookeyServiceServer};
use shared::proto::{
    AdjustClauseBoundaryRequest, AdjustClauseBoundaryResponse, AdvanceClauseRequest,
    AdvanceClauseResponse, AppendTextRequest, AppendTextResponse, ClearTextRequest,
    ClearTextResponse, ComposingText, CompositionOperationKind, CompositionSnapshotOperation,
    MoveCursorRequest, MoveCursorResponse, PerformanceLogRequest, PerformanceLogResponse,
    PrepareFutureClausesRequest, PrepareFutureClausesResponse, PreparedClauseAdvance,
    RemoveTextRequest, RemoveTextResponse, ReplaceCompositionRequest, ReplaceCompositionResponse,
    ShrinkTextRequest, ShrinkTextResponse, StartReconversionRequest, StartReconversionResponse,
    Suggestion, UpdateCompositionSnapshotRequest, UpdateCompositionSnapshotResponse,
};
use shared::{server_pipe_path, AppConfig};

use std::{
    backtrace::Backtrace,
    borrow::Cow,
    cell::Cell,
    collections::HashSet,
    ffi::{c_char, c_int, c_void, CStr, CString, OsStr},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const USE_ZENZAI: bool = true;
static JEV_CONVERSION_ENABLED: AtomicBool = AtomicBool::new(false);
// Do not queue obsolete cloud work or hold the composition mutation lock.
static JEV_REQUEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const INPUT_STYLE_DIRECT: i32 = 1;
const SERVER_LOG_FILE_NAME: &str = "server.log";
const SERVER_PERFORMANCE_LOG_FILE_NAME: &str = "server-performance.tsv";
const SERVER_CRASH_TRACE_FILE_NAME: &str = "server-crash-trace.json";
const SERVER_PREVIOUS_CRASH_TRACE_FILE_NAME: &str = "server-crash-trace.previous.json";
const LAUNCHER_CRASH_TRACE_FILE_NAME: &str = "launcher-crash-trace.json";
const LAUNCHER_PREVIOUS_CRASH_TRACE_FILE_NAME: &str = "launcher-crash-trace.previous.json";
const SERVER_PERFORMANCE_LOG_HEADER: &str =
    "timestamp_ms\trequest_id\tcomponent\toperation\tstage\telapsed_ms\tdetails";
const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const LOG_FLUSH_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const WARMUP_INTERVAL_SECS: u64 = 30;
const WARMUP_RECENT_INPUT_SKIP_MS: u64 = 2_000;
const MAX_RECONVERSION_SURFACE_COUNT: usize = 128;
const MAX_RECONVERSION_READINGS: usize = 4;
const MAX_RECONVERSION_SUGGESTIONS: usize = 100;

const SERVER_CRASH_TRACE_SLOT_BYTES: usize = 4096;
static SERVER_LOG_WORKER: OnceLock<ServerLogWorker> = OnceLock::new();
static SERVER_CRASH_TRACE_SINK: OnceLock<Mutex<ServerCrashTraceSink>> = OnceLock::new();
static SERVER_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static SERVER_PERFORMANCE_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static SERVER_LOG_LEVEL: AtomicU8 = AtomicU8::new(ServerLogLevel::Warn as u8);
static SERVER_CRASH_TRACE_ENABLED: AtomicBool = AtomicBool::new(true);
static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(1);
const SERVER_GENERATED_REQUEST_ID_PREFIX: u64 = 1 << 63;
static SERVER_SESSION_ID: OnceLock<u64> = OnceLock::new();
static HAS_ACTIVE_COMPOSITION: AtomicBool = AtomicBool::new(false);
static SERVER_REQUESTS_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static LAST_INPUT_REQUEST_FINISHED_MS: AtomicU64 = AtomicU64::new(0);
static MONOTONIC_START: OnceLock<Instant> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum ServerLogLevel {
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
struct LogPaths {
    server_log: PathBuf,
    performance_log: PathBuf,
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

fn should_log(level: ServerLogLevel) -> bool {
    if level == ServerLogLevel::Off {
        return false;
    }

    SERVER_LOG_ENABLED.load(Ordering::Relaxed)
        && level <= ServerLogLevel::from_u8(SERVER_LOG_LEVEL.load(Ordering::Relaxed))
}

fn should_log_performance() -> bool {
    SERVER_PERFORMANCE_LOG_ENABLED.load(Ordering::Relaxed)
        && ServerLogLevel::from_u8(SERVER_LOG_LEVEL.load(Ordering::Relaxed))
            >= ServerLogLevel::Debug
}

macro_rules! log_event_lazy {
    ($level:expr, $($arg:tt)*) => {{
        let level = $level;
        if should_log(level) {
            log_event(level, &format!($($arg)*));
        }
    }};
}

macro_rules! performance_event_lazy {
    ($request_id:expr, $operation:expr, $stage:expr, $elapsed_ms:expr, $($arg:tt)*) => {{
        if should_log_performance() {
            log_performance_event(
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

struct RawComposingText {
    text: String,
    cursor: i32,
}

struct ComposedText {
    hiragana: Option<String>,
    suggestions: Vec<Suggestion>,
}

#[derive(Debug, Clone)]
#[repr(C)]
struct FFICandidate {
    text: *mut c_char,
    subtext: *mut c_char,
    hiragana: *mut c_char,
    corresponding_count: c_int,
    candidate_id: u64,
}

unsafe extern "C" {
    fn Initialize(path: *const c_char, use_zenzai: bool);
    fn SetContext(context: *const c_char);
    fn SetSurroundingContext(context: *const c_char, right_context: *const c_char);
    fn AppendText(input: *const c_char, cursorPtr: *mut c_int) -> *mut c_char;
    fn AppendTextDirect(input: *const c_char, cursorPtr: *mut c_int) -> *mut c_char;
    fn RemoveText(cursorPtr: *mut c_int) -> *mut c_char;
    fn MoveCursor(offset: c_int, cursorPtr: *mut c_int) -> *mut c_char;
    fn GetCursorPosition() -> c_int;
    fn GetRawInput() -> *mut c_char;
    fn AdjustClauseBoundary(
        currentInputCount: c_int,
        direction: c_int,
        expectedRawInput: *const c_char,
        appliedPtr: *mut c_int,
        adjustedInputCountPtr: *mut c_int,
        cursorOffsetPtr: *mut c_int,
    ) -> *mut c_char;
    fn ClearComposingTextSnapshots();
    fn PushComposingTextSnapshot(selectedCandidateId: u64);
    fn PopComposingTextSnapshot(selectedCandidateId: u64);
    fn PinLearningCandidate(candidateId: u64) -> bool;
    fn ShrinkText(offset: c_int) -> *mut c_char;
    fn ClearText();
    fn ResetTextForRecovery();
    fn Warmup() -> bool;
    fn HasActiveComposition() -> bool;
    fn InferReconversionReadings(surface: *const c_char) -> *mut c_char;
    fn SelectJevCandidate(json: *const c_char) -> c_int;
    fn GetComposedText(lengthPtr: *mut c_int) -> *mut *mut FFICandidate;
    fn GetComposedTextForReconversion(lengthPtr: *mut c_int) -> *mut *mut FFICandidate;
    fn RefreshComposedTextForInputCount(
        requiredInputCount: c_int,
        lengthPtr: *mut c_int,
    ) -> *mut *mut FFICandidate;
    fn GetComposedTextForCursorPrefix(
        requiredInputCount: c_int,
        lengthPtr: *mut c_int,
    ) -> *mut *mut FFICandidate;
    fn FreeCString(ptr: *mut c_char);
    fn FreeCandidateList(ptr: *mut *mut FFICandidate, length: c_int);
    fn CommitLearningCandidate(candidateId: u64, commitKind: c_int) -> bool;
    fn CommitLearningCandidates(
        candidateIds: *const u64,
        commitKinds: *const c_int,
        count: c_int,
    ) -> c_int;
    fn FlushLearningSelectionOverrides();
    fn ResetLearningMemory() -> bool;
    fn LoadConfig();
    fn GetConfigApplyStatus() -> i32;
    fn TakeDictionaryModelPreparation(generation: *mut u64) -> *mut c_void;
    fn RunDictionaryModelPreparation(job: *mut c_void) -> i32;
    fn FinishDictionaryModelPreparation(generation: u64, succeeded: bool) -> i32;
    fn SetRequestId(request_id: u64);
    fn SetServerLogCallbacks(
        log_enabled: extern "C" fn() -> bool,
        log_level_enabled: extern "C" fn(*const c_char) -> bool,
        performance_log_enabled: extern "C" fn() -> bool,
        write_log: extern "C" fn(*const c_char, *const c_char),
        write_performance_log: extern "C" fn(u64, *const c_char, *const c_char, u64, *const c_char),
        flush_log: extern "C" fn(),
        crash_trace_enabled: extern "C" fn() -> bool,
        write_crash_trace: extern "C" fn(
            *const c_char,
            *const c_char,
            *const c_char,
            *const c_char,
        ),
    );
}

struct OwnedFfiString {
    ptr: *mut c_char,
}

impl OwnedFfiString {
    unsafe fn from_raw(scope: &str, ptr: *mut c_char) -> Result<Self, String> {
        if ptr.is_null() {
            return Err(format!("[{scope}] Swift FFI returned null pointer"));
        }

        Ok(Self { ptr })
    }

    fn to_string_lossy(&self) -> String {
        unsafe { CStr::from_ptr(self.ptr as *const c_char) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for OwnedFfiString {
    fn drop(&mut self) {
        unsafe {
            FreeCString(self.ptr);
        }
    }
}

struct OwnedFfiCandidates {
    ptr: *mut *mut FFICandidate,
    length: c_int,
}

impl OwnedFfiCandidates {
    unsafe fn from_raw(
        scope: &str,
        ptr: *mut *mut FFICandidate,
        length: c_int,
    ) -> Result<Self, String> {
        if length < 0 {
            if !ptr.is_null() {
                FreeCandidateList(ptr, 0);
            }
            return Err(format!("[{scope}] invalid negative length: {length}"));
        }

        if length > 0 && ptr.is_null() {
            return Err(format!(
                "[{scope}] null candidate list pointer (length={length})"
            ));
        }

        Ok(Self { ptr, length })
    }

    fn len(&self) -> usize {
        self.length as usize
    }

    unsafe fn candidate_ptr(&self, index: usize) -> *mut FFICandidate {
        *self.ptr.add(index)
    }

    fn free_with_performance(mut self, request_id: u64, operation: &str) {
        let ptr = self.ptr;
        let length = self.length;
        self.ptr = std::ptr::null_mut();
        self.length = 0;

        let free_start = Instant::now();
        unsafe {
            FreeCandidateList(ptr, length);
        }
        performance_event_lazy!(
            request_id,
            operation,
            "free_candidate_list",
            elapsed_ms(free_start),
            "candidate_count={}",
            length.max(0)
        );
    }
}

impl Drop for OwnedFfiCandidates {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                FreeCandidateList(self.ptr, self.length);
            }
        }
    }
}

fn next_request_id() -> u64 {
    SERVER_GENERATED_REQUEST_ID_PREFIX | REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

fn request_id_or_next(request_id: u64) -> u64 {
    if request_id == 0 {
        next_request_id()
    } else {
        request_id
    }
}

fn server_session_id() -> u64 {
    *SERVER_SESSION_ID.get_or_init(|| {
        let session_id = (u64::from(std::process::id()) << 32) ^ (now_timestamp_millis() as u64);
        session_id.max(1)
    })
}

fn set_request_id(request_id: u64) {
    unsafe {
        SetRequestId(request_id);
    }
}

fn register_server_log_callbacks() {
    unsafe {
        SetServerLogCallbacks(
            AzookeyServerLogEnabled,
            AzookeyServerLogLevelEnabled,
            AzookeyServerPerformanceLogEnabled,
            AzookeyServerLogFromSwift,
            AzookeyServerPerformanceLogFromSwift,
            AzookeyServerLogFlushFromSwift,
            AzookeyServerCrashTraceEnabled,
            AzookeyServerCrashTraceFromSwift,
        );
    }
}

fn elapsed_ms(start: Instant) -> u128 {
    start.elapsed().as_millis()
}

fn performance_instant(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}

fn add_elapsed_ms(total: &mut u128, start: Option<Instant>) {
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

struct ServerRequestGuard {
    is_input_request: bool,
}

impl ServerRequestGuard {
    fn begin(is_input_request: bool) -> Self {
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

enum WarmupSkipReason {
    ActiveComposition,
    RequestInFlight { in_flight: u64 },
    RecentInput { elapsed_ms: u64 },
}

impl WarmupSkipReason {
    fn details(&self) -> String {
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

fn warmup_skip_reason() -> Option<WarmupSkipReason> {
    if has_active_composition() {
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

fn now_timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn resolve_log_path(file_name: &str) -> PathBuf {
    resolve_log_path_from_roots(
        std::env::var_os("APPDATA").as_deref(),
        &std::env::temp_dir(),
        file_name,
    )
}

fn resolve_log_path_from_roots(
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
    JEV_CONVERSION_ENABLED.store(config.general.jev_conversion, Ordering::Relaxed);
    let level = server_log_level_from_str(&config.debug.server_log_level);
    SERVER_LOG_LEVEL.store(level as u8, Ordering::Relaxed);
    SERVER_CRASH_TRACE_ENABLED.store(config.debug.server_crash_trace_enabled, Ordering::Relaxed);
    reset_server_crash_trace_sink();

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

fn reload_server_logging_from_settings() -> Option<LogPaths> {
    let config = AppConfig::read().unwrap_or_default();
    configure_server_logging(&config)
}

fn flush_server_logs() {
    let (ack_tx, ack_rx) = mpsc::channel();
    send_server_log_command(ServerLogCommand::Flush(ack_tx));
    if let Err(error) = ack_rx.recv_timeout(LOG_FLUSH_ACK_TIMEOUT) {
        eprintln!("Timed out flushing server logs: {error}");
    }
}

fn log_event(level: ServerLogLevel, message: &str) {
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

fn crash_trace_enabled() -> bool {
    SERVER_CRASH_TRACE_ENABLED.load(Ordering::Relaxed)
}

fn json_escape_into(out: &mut Vec<u8>, value: &str, max_bytes: Option<usize>) {
    let limit = max_bytes.unwrap_or(usize::MAX);
    let mut written = 0usize;
    let mut encoded = [0u8; 4];
    for ch in value.chars() {
        let slice: &[u8] = match ch {
            '"' => b"\\\"",
            '\\' => b"\\\\",
            '\n' => b"\\n",
            '\r' => b"\\r",
            '\t' => b"\\t",
            ch if ch.is_control() => b" ",
            ch => ch.encode_utf8(&mut encoded).as_bytes(),
        };
        if written.saturating_add(slice.len()) > limit {
            break;
        }
        out.extend_from_slice(slice);
        written += slice.len();
    }
}

struct CrashTraceFields<'a> {
    component: &'a str,
    operation: &'a str,
    stage: &'a str,
    state: &'a str,
    details: &'a str,
}

fn format_crash_trace_json(
    out: &mut Vec<u8>,
    max_bytes: Option<usize>,
    timestamp_ms: u128,
    process_id: u32,
    fields: &CrashTraceFields<'_>,
) {
    const DETAILS_SUFFIX: &[u8] = b"\"\n}\n";
    out.clear();
    let _ = write!(
        out,
        "{{\n  \"timestamp_ms\": {timestamp_ms},\n  \"process_id\": {process_id},\n  \"component\": \""
    );
    json_escape_into(out, fields.component, None);
    out.extend_from_slice(b"\",\n  \"operation\": \"");
    json_escape_into(out, fields.operation, None);
    out.extend_from_slice(b"\",\n  \"stage\": \"");
    json_escape_into(out, fields.stage, None);
    out.extend_from_slice(b"\",\n  \"state\": \"");
    json_escape_into(out, fields.state, None);
    out.extend_from_slice(b"\",\n  \"details\": \"");
    let details_budget = max_bytes.map(|limit| {
        limit
            .saturating_sub(out.len())
            .saturating_sub(DETAILS_SUFFIX.len())
    });
    json_escape_into(out, fields.details, details_budget);
    out.extend_from_slice(DETAILS_SUFFIX);
}

struct MappedCrashTrace {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    mapping: HANDLE,
    _file: File,
    len: usize,
    last_written_len: usize,
}

unsafe impl Send for MappedCrashTrace {}

impl MappedCrashTrace {
    fn open(path: &Path, len: usize) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.set_len(len as u64)?;

        let mapping = unsafe {
            CreateFileMappingW(
                HANDLE(file.as_raw_handle()),
                None,
                PAGE_READWRITE,
                0,
                u32::try_from(len).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "crash trace slot exceeds u32",
                    )
                })?,
                PCWSTR::null(),
            )
            .map_err(|error| std::io::Error::other(format!("CreateFileMappingW failed: {error}")))?
        };

        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, len) };
        if view.Value.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return Err(error);
        }

        let slice = unsafe { std::slice::from_raw_parts_mut(view.Value.cast::<u8>(), len) };
        if len > 0 {
            slice[..len - 1].fill(b' ');
            slice[len - 1] = b'\n';
        }

        Ok(Self {
            view,
            mapping,
            _file: file,
            len,
            last_written_len: 0,
        })
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        if self.len == 0 {
            return;
        }
        let writable = self.len.saturating_sub(1);
        let copy_len = bytes.len().min(writable);
        let slice =
            unsafe { std::slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), self.len) };
        slice[..copy_len].copy_from_slice(&bytes[..copy_len]);
        if copy_len < self.last_written_len {
            slice[copy_len..self.last_written_len].fill(b' ');
        }
        slice[self.len - 1] = b'\n';
        self.last_written_len = copy_len;
    }
}

impl Drop for MappedCrashTrace {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

thread_local! {
    static IN_CRASH_TRACE_WRITE: Cell<bool> = const { Cell::new(false) };
}

struct CrashTraceReentrancyGuard;

impl CrashTraceReentrancyGuard {
    fn try_enter() -> Option<Self> {
        IN_CRASH_TRACE_WRITE.with(|active| {
            if active.replace(true) {
                None
            } else {
                Some(Self)
            }
        })
    }
}

impl Drop for CrashTraceReentrancyGuard {
    fn drop(&mut self) {
        IN_CRASH_TRACE_WRITE.with(|active| active.set(false));
    }
}

#[derive(Default)]
struct ServerCrashTraceSink {
    mapped: Option<MappedCrashTrace>,
    open_failed: bool,
    buffer: Vec<u8>,
}

impl ServerCrashTraceSink {
    fn write_formatted(&mut self, fields: &CrashTraceFields<'_>) {
        format_crash_trace_json(
            &mut self.buffer,
            Some(SERVER_CRASH_TRACE_SLOT_BYTES - 1),
            now_timestamp_millis(),
            std::process::id(),
            fields,
        );
        if let Some(mapped) = self.mapped.as_mut() {
            mapped.write_bytes(&self.buffer);
        }
    }

    fn write_to_path(&mut self, path: &Path, fields: &CrashTraceFields<'_>) -> std::io::Result<()> {
        if self.mapped.is_none() {
            if self.open_failed {
                return Err(std::io::Error::other("crash trace mapping unavailable"));
            }
            match MappedCrashTrace::open(path, SERVER_CRASH_TRACE_SLOT_BYTES) {
                Ok(mapped) => self.mapped = Some(mapped),
                Err(error) => {
                    self.open_failed = true;
                    return Err(error);
                }
            }
        }
        self.write_formatted(fields);
        Ok(())
    }

    fn write_or_open<F>(&mut self, resolve_path: F, fields: &CrashTraceFields<'_>)
    where
        F: FnOnce() -> PathBuf,
    {
        if self.mapped.is_some() {
            self.write_formatted(fields);
            return;
        }
        if self.open_failed {
            return;
        }
        let path = resolve_path();
        if let Err(error) = self.write_to_path(&path, fields) {
            eprintln!("Failed to map server crash trace: {error}");
        }
    }

    fn reset(&mut self) {
        self.mapped = None;
        self.open_failed = false;
    }
}

fn server_crash_trace_sink() -> &'static Mutex<ServerCrashTraceSink> {
    SERVER_CRASH_TRACE_SINK.get_or_init(|| Mutex::new(ServerCrashTraceSink::default()))
}

fn reset_server_crash_trace_sink() {
    if let Some(sink) = SERVER_CRASH_TRACE_SINK.get() {
        let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.reset();
    }
}

fn compact_trace_for_log(trace: &str) -> String {
    let compact = trace.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_TRACE_LOG_CHARS: usize = 512;
    if compact.chars().count() <= MAX_TRACE_LOG_CHARS {
        return compact;
    }
    compact.chars().take(MAX_TRACE_LOG_CHARS).collect()
}

fn crash_trace_is_in_progress(trace: &str) -> bool {
    trace.contains("\"state\":\"begin\"") || trace.contains("\"state\": \"begin\"")
}

fn preserve_crash_trace_if_incomplete(
    source_file_name: &str,
    previous_file_name: &str,
) -> Option<String> {
    if !crash_trace_enabled() {
        return None;
    }

    let source_path = resolve_log_path(source_file_name);
    let Ok(trace) = fs::read_to_string(&source_path) else {
        return None;
    };
    if !crash_trace_is_in_progress(&trace) {
        return None;
    }

    let previous_path = resolve_log_path(previous_file_name);
    if let Some(parent) = previous_path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            eprintln!("Failed to create previous crash trace directory: {error}");
            return Some(trace);
        }
    }
    if let Err(error) = fs::write(&previous_path, trace.as_bytes()) {
        eprintln!("Failed to preserve previous crash trace: {error}");
    }
    Some(trace)
}

fn log_previous_crash_trace(label: &str, trace: &str) {
    log_event(
        ServerLogLevel::Warn,
        &format!(
            "{label} was still in progress: {}",
            compact_trace_for_log(trace)
        ),
    );
}

fn log_and_consume_previous_crash_trace_if_incomplete(file_name: &str, label: &str) {
    if !crash_trace_enabled() {
        return;
    }

    let path = resolve_log_path(file_name);
    let Ok(trace) = fs::read_to_string(&path) else {
        return;
    };
    if crash_trace_is_in_progress(&trace) {
        let should_consume = should_log(ServerLogLevel::Warn);
        log_previous_crash_trace(label, &trace);
        if should_consume {
            flush_server_logs();
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    log_event(
                        ServerLogLevel::Warn,
                        &format!("failed to clear consumed {label}: {error}"),
                    );
                    flush_server_logs();
                }
            }
        }
    }
}

fn write_crash_trace_file(
    file_name: &str,
    component: &str,
    operation: &str,
    stage: &str,
    state: &str,
    details: &str,
) {
    if !crash_trace_enabled() {
        return;
    }

    let path = resolve_log_path(file_name);
    if let Some(parent) = path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            eprintln!("Failed to create crash trace directory: {error}");
            return;
        }
    }

    let fields = CrashTraceFields {
        component,
        operation,
        stage,
        state,
        details,
    };
    let mut trace = Vec::with_capacity(512);
    format_crash_trace_json(
        &mut trace,
        None,
        now_timestamp_millis(),
        std::process::id(),
        &fields,
    );

    match File::create(path).and_then(|mut file| {
        file.write_all(&trace)?;
        file.flush()
    }) {
        Ok(()) => {}
        Err(error) => eprintln!("Failed to write crash trace: {error}"),
    }
}

fn write_server_crash_trace(
    component: &str,
    operation: &str,
    stage: &str,
    state: &str,
    details: &str,
) {
    if !crash_trace_enabled() {
        return;
    }
    let Some(_reentrancy_guard) = CrashTraceReentrancyGuard::try_enter() else {
        return;
    };

    let fields = CrashTraceFields {
        component,
        operation,
        stage,
        state,
        details,
    };
    let mut sink = server_crash_trace_sink()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !crash_trace_enabled() {
        sink.reset();
        return;
    }
    sink.write_or_open(|| resolve_log_path(SERVER_CRASH_TRACE_FILE_NAME), &fields);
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

fn log_performance_event(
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

fn optional_cstr_cow<'a>(ptr: *const c_char) -> Cow<'a, str> {
    if ptr.is_null() {
        return Cow::Borrowed("");
    }

    unsafe { CStr::from_ptr(ptr) }.to_string_lossy()
}

fn server_log_level_from_bytes(bytes: &[u8]) -> ServerLogLevel {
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

#[no_mangle]
pub extern "C" fn AzookeyServerCrashTraceEnabled() -> bool {
    crash_trace_enabled()
}

#[no_mangle]
pub extern "C" fn AzookeyServerCrashTraceFromSwift(
    operation: *const c_char,
    stage: *const c_char,
    state: *const c_char,
    details: *const c_char,
) {
    if !crash_trace_enabled() {
        return;
    }

    write_server_crash_trace(
        "swift",
        &optional_cstr_cow(operation),
        &optional_cstr_cow(stage),
        &optional_cstr_cow(state),
        &optional_cstr_cow(details),
    );
}

fn install_panic_hook() {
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
        write_server_crash_trace(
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

fn cstring_from_input(scope: &str, value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|error| format!("[{scope}] CString::new failed: {error}"))
}

fn ffi_text_result(scope: &str, result: *mut c_char) -> Result<String, String> {
    let result = unsafe { OwnedFfiString::from_raw(scope, result)? };
    Ok(result.to_string_lossy())
}

fn status_from_error(scope: &str, error: String) -> Status {
    log_event(ServerLogLevel::Error, &error);
    Status::internal(format!("{scope} failed"))
}

#[allow(clippy::result_large_err)]
fn validate_shrink_offset(offset: i32) -> Result<i32, Status> {
    if offset < 0 {
        Err(Status::invalid_argument(
            "shrink_text offset must be non-negative",
        ))
    } else {
        Ok(offset)
    }
}

#[allow(clippy::result_large_err)]
fn validate_reconversion_surface(surface: &str) -> Result<usize, Status> {
    let surface_count = surface.chars().count();
    if surface_count == 0 || surface_count > MAX_RECONVERSION_SURFACE_COUNT {
        Err(Status::invalid_argument(
            "reconversion surface must contain between 1 and 128 characters",
        ))
    } else {
        Ok(surface_count)
    }
}

fn reconversion_surface_rank(suggestions: &[Suggestion], surface: &str) -> Option<usize> {
    suggestions
        .iter()
        .position(|suggestion| suggestion.text == surface)
}

fn merge_reconversion_suggestions(
    surface: &str,
    hiragana: &str,
    suggestion_groups: &[Vec<Suggestion>],
) -> Vec<Suggestion> {
    let corresponding_count = i32::try_from(hiragana.chars().count()).unwrap_or(i32::MAX);
    let mut merged = Vec::with_capacity(MAX_RECONVERSION_SUGGESTIONS);
    let mut seen_texts = HashSet::with_capacity(MAX_RECONVERSION_SUGGESTIONS);
    seen_texts.insert(surface.to_string());
    merged.push(Suggestion {
        text: surface.to_string(),
        subtext: String::new(),
        corresponding_count,
        candidate_id: 0,
    });

    let max_group_len = suggestion_groups.iter().map(Vec::len).max().unwrap_or(0);
    'rank: for rank in 0..max_group_len {
        for group in suggestion_groups {
            let Some(suggestion) = group.get(rank) else {
                continue;
            };
            if !seen_texts.insert(suggestion.text.clone()) {
                continue;
            }
            let mut suggestion = suggestion.clone();
            suggestion.corresponding_count = corresponding_count;
            // Candidate identifiers are scoped to the converter's current state. Candidate
            // groups from alternate readings are no longer valid for learning after the
            // chosen reading is restored, so reconversion candidates are deliberately neutral.
            suggestion.candidate_id = 0;
            merged.push(suggestion);
            if merged.len() == MAX_RECONVERSION_SUGGESTIONS {
                break 'rank;
            }
        }
    }
    merged
}

#[inline]
fn retained_prepared_snapshot_count(
    request_succeeded: bool,
    leave_at_last: bool,
    completed: bool,
    advance_count: usize,
) -> usize {
    if request_succeeded && leave_at_last && completed {
        advance_count
    } else {
        0
    }
}

fn initialize(path: &str) -> Result<(), String> {
    let path = cstring_from_input("Initialize.path", path)?;
    unsafe {
        Initialize(path.as_ptr(), USE_ZENZAI);
        if GetConfigApplyStatus() != 1 {
            return Err("Swift engine initialization failed: bundled dictionary/config preparation did not succeed".to_string());
        }
    }
    Ok(())
}

fn add_text(input: &str) -> Result<RawComposingText, String> {
    let input = cstring_from_input("AppendText.input", input)?;

    unsafe {
        let mut cursor: c_int = 0;
        let result = AppendText(input.as_ptr(), &mut cursor);
        let text = ffi_text_result("AppendText", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

fn add_text_direct(input: &str) -> Result<RawComposingText, String> {
    let input = cstring_from_input("AppendTextDirect.input", input)?;

    unsafe {
        let mut cursor: c_int = 0;
        let result = AppendTextDirect(input.as_ptr(), &mut cursor);
        let text = ffi_text_result("AppendTextDirect", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

fn infer_reconversion_readings(surface: &str) -> Result<Vec<String>, String> {
    let surface = cstring_from_input("InferReconversionReadings.surface", surface)?;
    let result = unsafe { InferReconversionReadings(surface.as_ptr()) };
    if result.is_null() {
        return Ok(Vec::new());
    }
    let result = unsafe { OwnedFfiString::from_raw("InferReconversionReadings", result)? };
    decode_reconversion_readings(&result.to_string_lossy())
}

fn decode_reconversion_readings(encoded: &str) -> Result<Vec<String>, String> {
    let readings: Vec<String> = serde_json::from_str(encoded)
        .map_err(|error| format!("InferReconversionReadings returned invalid JSON: {error}"))?;
    if readings.iter().any(String::is_empty) {
        return Err("InferReconversionReadings returned an empty reading".to_string());
    }
    Ok(readings)
}

fn move_cursor(offset: i32) -> Result<RawComposingText, String> {
    unsafe {
        let mut cursor: c_int = 0;
        let result = MoveCursor(offset, &mut cursor);
        let text = ffi_text_result("MoveCursor", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

fn get_cursor_position() -> i32 {
    unsafe { GetCursorPosition() }
}

fn get_raw_input() -> Result<String, String> {
    unsafe { ffi_text_result("GetRawInput", GetRawInput()) }
}

struct RawClauseBoundaryAdjustment {
    text: String,
    applied: bool,
    adjusted_input_count: i32,
    cursor_offset: i32,
}

fn hiragana_boundary_fallback(
    hiragana: &str,
    cursor: i32,
    corresponding_count: i32,
) -> Option<ComposedText> {
    let cursor = usize::try_from(cursor).ok()?;
    let mut prefix = String::new();
    let mut suffix = String::new();
    for (index, character) in hiragana.chars().enumerate() {
        if index < cursor {
            prefix.push(character);
        } else {
            suffix.push(character);
        }
    }
    if prefix.is_empty() || cursor > hiragana.chars().count() {
        return None;
    }

    Some(ComposedText {
        hiragana: Some(hiragana.to_string()),
        suggestions: vec![Suggestion {
            text: prefix,
            subtext: suffix,
            corresponding_count,
            candidate_id: 0,
        }],
    })
}

fn adjust_clause_boundary(
    current_input_count: i32,
    direction: i32,
    expected_raw_input: &str,
) -> Result<RawClauseBoundaryAdjustment, String> {
    let expected_raw_input =
        cstring_from_input("AdjustClauseBoundary.expectedRawInput", expected_raw_input)?;
    unsafe {
        let mut applied: c_int = 0;
        let mut adjusted_input_count: c_int = current_input_count;
        let mut cursor_offset: c_int = 0;
        let result = AdjustClauseBoundary(
            current_input_count,
            direction,
            expected_raw_input.as_ptr(),
            &mut applied,
            &mut adjusted_input_count,
            &mut cursor_offset,
        );
        let text = ffi_text_result("AdjustClauseBoundary", result)?;

        Ok(RawClauseBoundaryAdjustment {
            text,
            applied: applied != 0,
            adjusted_input_count,
            cursor_offset,
        })
    }
}

fn rollback_clause_boundary(
    adjusted_input_count: i32,
    original_input_count: i32,
    direction: i32,
    expected_raw_input: &str,
) -> Result<(), String> {
    let rollback = adjust_clause_boundary(adjusted_input_count, -direction, expected_raw_input)?;
    if rollback.applied && rollback.adjusted_input_count == original_input_count {
        Ok(())
    } else {
        Err(format!(
            "AdjustClauseBoundary rollback failed: applied={} adjusted_input_count={} expected_input_count={original_input_count}",
            rollback.applied, rollback.adjusted_input_count
        ))
    }
}

fn remove_text() -> Result<RawComposingText, String> {
    unsafe {
        let mut cursor: c_int = 0;
        let result = RemoveText(&mut cursor);
        let text = ffi_text_result("RemoveText", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

fn clear_text() {
    unsafe {
        ClearText();
    }
}

fn swift_commit_learning_candidate(candidate_id: u64, commit_kind: i32) -> bool {
    unsafe { CommitLearningCandidate(candidate_id, commit_kind as c_int) }
}

fn swift_commit_learning_candidates(commits: &[shared::proto::LearningCandidateCommit]) -> usize {
    let Ok(count) = c_int::try_from(commits.len()) else {
        return 0;
    };
    let candidate_ids = commits
        .iter()
        .map(|commit| commit.candidate_id)
        .collect::<Vec<_>>();
    let commit_kinds = commits
        .iter()
        .map(|commit| commit.commit_kind as c_int)
        .collect::<Vec<_>>();
    let committed =
        unsafe { CommitLearningCandidates(candidate_ids.as_ptr(), commit_kinds.as_ptr(), count) };
    usize::try_from(committed).unwrap_or_default()
}

fn swift_flush_learning_selection_overrides() {
    unsafe { FlushLearningSelectionOverrides() };
}

fn swift_reset_learning_memory() -> bool {
    unsafe { ResetLearningMemory() }
}

fn warmup() -> bool {
    unsafe { Warmup() }
}

fn query_active_composition_state() -> bool {
    unsafe { HasActiveComposition() }
}

fn has_active_composition() -> bool {
    HAS_ACTIVE_COMPOSITION.load(Ordering::Relaxed)
}

fn update_active_composition_state(text: &str) {
    HAS_ACTIVE_COMPOSITION.store(!text.is_empty(), Ordering::Relaxed);
}

fn get_composed_text(
    use_cursor_prefix: bool,
    required_cursor_prefix_input_count: Option<i32>,
    request_id: u64,
) -> Result<ComposedText, String> {
    get_composed_text_from_ffi(
        use_cursor_prefix,
        required_cursor_prefix_input_count,
        false,
        request_id,
        false,
    )
}

fn get_reconversion_composed_text(request_id: u64) -> Result<ComposedText, String> {
    get_composed_text_from_ffi(false, None, true, request_id, false)
}

fn get_composed_text_from_ffi(
    use_cursor_prefix: bool,
    required_cursor_prefix_input_count: Option<i32>,
    reconversion: bool,
    request_id: u64,
    context_refresh: bool,
) -> Result<ComposedText, String> {
    let mut length: c_int = 0;
    let operation = if reconversion {
        "get_composed_text_for_reconversion"
    } else if use_cursor_prefix {
        "get_composed_text_for_cursor_prefix"
    } else {
        "get_composed_text"
    };
    let ffi_call_start = Instant::now();
    let result = unsafe {
        if context_refresh {
            RefreshComposedTextForInputCount(
                required_cursor_prefix_input_count.unwrap_or(-1),
                &mut length,
            )
        } else if reconversion {
            GetComposedTextForReconversion(&mut length)
        } else if use_cursor_prefix {
            GetComposedTextForCursorPrefix(
                required_cursor_prefix_input_count.unwrap_or(-1),
                &mut length,
            )
        } else {
            GetComposedText(&mut length)
        }
    };
    let call_name = if reconversion {
        "GetComposedTextForReconversion"
    } else if use_cursor_prefix {
        "GetComposedTextForCursorPrefix"
    } else {
        "GetComposedText"
    };
    let candidates = unsafe { OwnedFfiCandidates::from_raw(call_name, result, length)? };
    let length = candidates.len();
    performance_event_lazy!(
        request_id,
        operation,
        "ffi_call",
        elapsed_ms(ffi_call_start),
        "candidate_count={length};use_cursor_prefix={use_cursor_prefix};reconversion={reconversion}"
    );

    let mut suggestions = Vec::with_capacity(length);
    let mut hiragana = None;
    let mut seen_texts = HashSet::with_capacity(length);
    let performance_enabled = should_log_performance();
    let mut cstr_decode_ms = 0;
    let mut dedup_ms = 0;
    let mut duplicate_count = 0usize;
    log_event_lazy!(
        ServerLogLevel::Debug,
        "[{call_name}] candidate_count={length}"
    );

    for index in 0..length {
        let candidate_ptr = unsafe { candidates.candidate_ptr(index) };
        if candidate_ptr.is_null() {
            log_event(
                ServerLogLevel::Warn,
                &format!("[{call_name}] candidate[{index}] is null and skipped"),
            );
            continue;
        }

        let candidate = unsafe { (*candidate_ptr).clone() };
        if candidate.text.is_null() || candidate.subtext.is_null() {
            log_event(
                ServerLogLevel::Warn,
                &format!(
                    "[{call_name}] candidate[{index}] has null text/subtext pointer and was skipped"
                ),
            );
            continue;
        }

        if hiragana.is_none() && !candidate.hiragana.is_null() {
            let decode_start = performance_instant(performance_enabled);
            hiragana = Some(
                unsafe { CStr::from_ptr(candidate.hiragana) }
                    .to_string_lossy()
                    .into_owned(),
            );
            add_elapsed_ms(&mut cstr_decode_ms, decode_start);
        }

        let text_decode_start = performance_instant(performance_enabled);
        let text = unsafe { CStr::from_ptr(candidate.text) }
            .to_string_lossy()
            .into_owned();
        add_elapsed_ms(&mut cstr_decode_ms, text_decode_start);

        let dedup_start = performance_instant(performance_enabled);
        if !seen_texts.insert(text.clone()) {
            duplicate_count += 1;
            add_elapsed_ms(&mut dedup_ms, dedup_start);
            continue;
        }
        add_elapsed_ms(&mut dedup_ms, dedup_start);

        let subtext_decode_start = performance_instant(performance_enabled);
        let subtext = unsafe { CStr::from_ptr(candidate.subtext) }
            .to_string_lossy()
            .into_owned();
        add_elapsed_ms(&mut cstr_decode_ms, subtext_decode_start);
        let corresponding_count = candidate.corresponding_count;

        let suggestion = Suggestion {
            text,
            subtext,
            corresponding_count,
            candidate_id: candidate.candidate_id,
        };

        suggestions.push(suggestion);
    }
    performance_event_lazy!(
        request_id,
        operation,
        "cstr_decode",
        cstr_decode_ms,
        "candidate_count={length};unique_candidate_count={};duplicate_count={duplicate_count}",
        suggestions.len()
    );
    performance_event_lazy!(
        request_id,
        operation,
        "dedup",
        dedup_ms,
        "candidate_count={length};unique_candidate_count={};duplicate_count={duplicate_count}",
        suggestions.len()
    );
    candidates.free_with_performance(request_id, operation);

    Ok(ComposedText {
        hiragana,
        suggestions,
    })
}

fn shrink_text(offset: i32) -> Result<RawComposingText, String> {
    unsafe {
        let result = ShrinkText(offset);
        let text = ffi_text_result("ShrinkText", result)?;

        Ok(RawComposingText { text, cursor: 0 })
    }
}

struct CompositionSnapshotRollback {
    armed: bool,
}

impl CompositionSnapshotRollback {
    fn push(selected_candidate_id: u64) -> Self {
        unsafe {
            PushComposingTextSnapshot(selected_candidate_id);
        }
        Self { armed: true }
    }

    fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for CompositionSnapshotRollback {
    fn drop(&mut self) {
        if self.armed {
            unsafe {
                PopComposingTextSnapshot(0);
            }
        }
    }
}

fn valid_jev_request(request: &shared::proto::RerankCandidatesRequest) -> bool {
    request.allow_remote
        && !request.reading.is_empty()
        && request.reading.chars().count() <= 256
        && request.context.chars().count() <= 2048
        && (2..=32).contains(&request.candidates.len())
        && request
            .candidates
            .iter()
            .all(|text| !text.is_empty() && text.chars().count() <= 512)
}

#[derive(Debug, Clone, Default)]
pub struct MyAzookeyService {
    mutation_lock: Arc<tokio::sync::Mutex<CompositionOwner>>,
    config_update_lock: Arc<tokio::sync::Mutex<()>>,
}

fn release_composition_state() {
    clear_text(); // Also clears snapshots and cached/pinned learning candidates.
    unsafe { SetContext(c"".as_ptr()) };
    HAS_ACTIVE_COMPOSITION.store(false, Ordering::Relaxed);
}

fn release_composition_state_for_recovery() {
    unsafe {
        ResetTextForRecovery();
        SetContext(c"".as_ptr());
    }
    HAS_ACTIVE_COMPOSITION.store(false, Ordering::Relaxed);
}

#[tonic::async_trait]
impl AzookeyService for MyAzookeyService {
    async fn rerank_candidates(
        &self,
        request: Request<shared::proto::RerankCandidatesRequest>,
    ) -> Result<Response<shared::proto::RerankCandidatesResponse>, Status> {
        // Credential-backed requests require the same desktop trust boundary as
        // management RPCs; composition access alone is insufficient.
        PipeClient::authorize_management(&request)?;
        let request = request.into_inner();
        let request_id = request_id_or_next(request.request_id);
        let start = Instant::now();
        let candidate_count = request.candidates.len();
        let mut selected_index = None;
        if JEV_CONVERSION_ENABLED.load(Ordering::Relaxed) && valid_jev_request(&request) {
            if let Ok(permit) = JEV_REQUEST_SLOTS.try_acquire() {
                // The snapshot and API call are independent of Swift's global KKC state.
                selected_index = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    if !JEV_CONVERSION_ENABLED.load(Ordering::Relaxed) {
                        return None;
                    }
                    let api_key = shared::jev_credentials::read_jev_api_key()?;
                    let payload = serde_json::json!({
                        "apiKey": api_key,
                        "reading": request.reading,
                        "context": request.context,
                        "candidates": request.candidates,
                    });
                    let json = CString::new(payload.to_string()).ok()?;
                    let index = unsafe { SelectJevCandidate(json.as_ptr()) };
                    (index >= 0 && (index as usize) < candidate_count).then_some(index as u32)
                })
                .await
                .unwrap_or(None);
            }
        }
        performance_event_lazy!(
            request_id,
            "jev_rerank",
            "total",
            elapsed_ms(start),
            "candidate_count={candidate_count};fallback={}",
            selected_index.is_none()
        );
        Ok(Response::new(shared::proto::RerankCandidatesResponse {
            selected_index,
        }))
    }

    async fn append_text(
        &self,
        request: Request<AppendTextRequest>,
    ) -> Result<Response<AppendTextResponse>, Status> {
        // Connection initialization is not a composition read or claim.
        if request.get_ref().text_to_append.is_empty() {
            PipeClient::authorize_connection(&request)?;
            return Ok(Response::new(AppendTextResponse {
                composing_text: Some(ComposingText::default()),
                server_session_id: server_session_id(),
                raw_input: None,
            }));
        }
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let input_style = request.input_style;
        let input = request.text_to_append;
        let input_len = input.chars().count();
        let append_start = Instant::now();
        let composing_text = if input_style == INPUT_STYLE_DIRECT {
            add_text_direct(&input).map_err(|error| status_from_error("append_text", error))?
        } else {
            add_text(&input).map_err(|error| status_from_error("append_text", error))?
        };
        performance_event_lazy!(
            request_id,
            "append_text",
            "swift_append_text",
            elapsed_ms(append_start),
            "input_len={input_len};input_style={input_style}"
        );
        let get_composed_start = Instant::now();
        let composed_text = get_composed_text(false, None, request_id)
            .map_err(|error| status_from_error("append_text", error))?;
        performance_event_lazy!(
            request_id,
            "append_text",
            "swift_get_composed_text",
            elapsed_ms(get_composed_start),
            "suggestions={};hiragana_len={}",
            composed_text.suggestions.len(),
            composed_text
                .hiragana
                .as_ref()
                .unwrap_or(&composing_text.text)
                .chars()
                .count()
        );
        update_active_composition_state(&composing_text.text);
        performance_event_lazy!(
            request_id,
            "append_text",
            "total",
            elapsed_ms(handler_start),
            "status=success;cursor={};hiragana_len={};suggestions={}",
            composing_text.cursor,
            composing_text.text.chars().count(),
            composed_text.suggestions.len()
        );

        Ok(Response::new(AppendTextResponse {
            composing_text: Some(ComposingText {
                hiragana: composed_text.hiragana.unwrap_or(composing_text.text),
                suggestions: composed_text.suggestions,
            }),
            server_session_id: server_session_id(),
            raw_input: get_raw_input().ok(),
        }))
    }

    async fn replace_composition(
        &self,
        request: Request<ReplaceCompositionRequest>,
    ) -> Result<Response<ReplaceCompositionResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state_for_recovery)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();

        // This is an absolute-state operation: clear the old converter state and
        // replay the complete client-observed mutation log. It is safe to repeat after a
        // timeout whose server-side completion is unknown.
        unsafe { ResetTextForRecovery() };
        let mut composing_text = RawComposingText {
            text: String::new(),
            cursor: 0,
        };
        for operation in &request.operations {
            match CompositionOperationKind::try_from(operation.kind)
                .map_err(|_| Status::invalid_argument("unknown composition operation"))?
            {
                CompositionOperationKind::Append => {
                    composing_text = if operation.input_style == INPUT_STYLE_DIRECT {
                        add_text_direct(&operation.text)
                            .map_err(|error| status_from_error("replace_composition", error))?
                    } else {
                        add_text(&operation.text)
                            .map_err(|error| status_from_error("replace_composition", error))?
                    };
                }
                CompositionOperationKind::Remove => {
                    composing_text = remove_text()
                        .map_err(|error| status_from_error("replace_composition", error))?;
                }
                CompositionOperationKind::MoveCursor => {
                    composing_text = move_cursor(operation.cursor_offset)
                        .map_err(|error| status_from_error("replace_composition", error))?;
                }
                CompositionOperationKind::Shrink => {
                    let offset = validate_shrink_offset(operation.cursor_offset)?;
                    composing_text = shrink_text(offset)
                        .map_err(|error| status_from_error("replace_composition", error))?;
                }
                CompositionOperationKind::SnapshotClear => unsafe { ClearComposingTextSnapshots() },
                CompositionOperationKind::SnapshotPush => unsafe { PushComposingTextSnapshot(0) },
                CompositionOperationKind::SnapshotPop => {
                    unsafe { PopComposingTextSnapshot(0) };
                    composing_text = move_cursor(0)
                        .map_err(|error| status_from_error("replace_composition", error))?;
                }
            }
        }
        if request.operations.is_empty() {
            // An absolute empty state is an ended composition, not a replay
            // of an active one. Apply a deferred settings choice at this idle
            // boundary as an explicit ClearText would.
            clear_text();
        }

        let composed_text = if composing_text.text.is_empty() {
            ComposedText {
                hiragana: Some(String::new()),
                suggestions: Vec::new(),
            }
        } else {
            get_composed_text(false, None, request_id)
                .map_err(|error| status_from_error("replace_composition", error))?
        };
        update_active_composition_state(&composing_text.text);
        performance_event_lazy!(
            request_id,
            "replace_composition",
            "total",
            elapsed_ms(handler_start),
            "status=success;operations={};hiragana_len={};suggestions={}",
            request.operations.len(),
            composing_text.text.chars().count(),
            composed_text.suggestions.len()
        );

        Ok(Response::new(ReplaceCompositionResponse {
            composing_text: Some(ComposingText {
                hiragana: composed_text.hiragana.unwrap_or(composing_text.text),
                suggestions: composed_text.suggestions,
            }),
            server_session_id: server_session_id(),
            raw_input: get_raw_input().ok(),
        }))
    }

    async fn start_reconversion(
        &self,
        request: Request<StartReconversionRequest>,
    ) -> Result<Response<StartReconversionResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, false, release_composition_state)?;
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.get_ref().request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let surface = &request.get_ref().surface;
        let surface_len = validate_reconversion_surface(surface)?;

        let mut readings = infer_reconversion_readings(surface)
            .map_err(|error| status_from_error("start_reconversion", error))?;
        readings.truncate(MAX_RECONVERSION_READINGS);
        if readings.is_empty() {
            performance_event_lazy!(
                request_id,
                "start_reconversion",
                "total",
                elapsed_ms(handler_start),
                "status=unsupported;surface_len={surface_len}"
            );
            return Ok(Response::new(StartReconversionResponse {
                composing_text: None,
                server_session_id: server_session_id(),
                selection_index: 0,
                applied: false,
            }));
        }

        // Reading inference is non-mutating. Only replace the converter state after it
        // succeeds, so unsupported text cannot disturb an existing composition.
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let surface = request.into_inner().surface;
        let mut chosen_index = 0;
        let mut best_surface_rank = usize::MAX;
        let mut conversions = Vec::with_capacity(readings.len());
        let mut last_composing_text = None;
        // A supported reconversion starts a new logical composition. Select
        // the prepared dictionary once before the internal candidate trials.
        clear_text();
        for (reading_index, reading) in readings.iter().enumerate() {
            clear_text();
            let composing = match add_text_direct(reading) {
                Ok(text) => text,
                Err(error) => {
                    clear_text();
                    update_active_composition_state("");
                    return Err(status_from_error("start_reconversion", error));
                }
            };
            let composed = match get_reconversion_composed_text(request_id) {
                Ok(text) => text,
                Err(error) => {
                    clear_text();
                    update_active_composition_state("");
                    return Err(status_from_error("start_reconversion", error));
                }
            };
            let surface_rank =
                reconversion_surface_rank(&composed.suggestions, &surface).unwrap_or(usize::MAX);
            if surface_rank < best_surface_rank {
                best_surface_rank = surface_rank;
                chosen_index = reading_index;
            }
            last_composing_text = Some(composing);
            conversions.push((reading.clone(), composed));
        }

        let chosen_reading = readings[chosen_index].clone();
        let last_index = conversions.len() - 1;
        let (composing_text, mut composed_text) = if chosen_index == last_index {
            let (_, composed) = conversions.pop().expect("readings are non-empty");
            (
                last_composing_text.expect("readings are non-empty"),
                composed,
            )
        } else {
            clear_text();
            let composing = add_text_direct(&chosen_reading).map_err(|error| {
                clear_text();
                update_active_composition_state("");
                status_from_error("start_reconversion", error)
            })?;
            let composed = get_reconversion_composed_text(request_id).map_err(|error| {
                clear_text();
                update_active_composition_state("");
                status_from_error("start_reconversion", error)
            })?;
            (composing, composed)
        };
        let hiragana = composed_text
            .hiragana
            .clone()
            .unwrap_or_else(|| composing_text.text.clone());
        let mut suggestion_groups = vec![std::mem::take(&mut composed_text.suggestions)];
        suggestion_groups.extend(
            conversions
                .into_iter()
                .enumerate()
                .filter(|(index, _)| *index != chosen_index)
                .map(|(_, (_, composed))| composed.suggestions),
        );
        composed_text.suggestions =
            merge_reconversion_suggestions(&surface, &hiragana, &suggestion_groups);
        let selection_index = 0;
        update_active_composition_state(&composing_text.text);
        performance_event_lazy!(
            request_id,
            "start_reconversion",
            "total",
            elapsed_ms(handler_start),
            "status=success;surface_len={surface_len};reading_count={};chosen_reading_len={};surface_rank={best_surface_rank};suggestions={};selection_index={selection_index}",
            readings.len(),
            chosen_reading.chars().count(),
            composed_text.suggestions.len()
        );

        Ok(Response::new(StartReconversionResponse {
            composing_text: Some(ComposingText {
                hiragana,
                suggestions: composed_text.suggestions,
            }),
            server_session_id: server_session_id(),
            selection_index,
            applied: true,
        }))
    }

    async fn remove_text(
        &self,
        request: Request<RemoveTextRequest>,
    ) -> Result<Response<RemoveTextResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();

        let remove_start = Instant::now();
        let composing_text =
            remove_text().map_err(|error| status_from_error("remove_text", error))?;
        let raw_input = get_raw_input().map_err(|error| status_from_error("remove_text", error))?;
        performance_event_lazy!(
            request_id,
            "remove_text",
            "swift_remove_text",
            elapsed_ms(remove_start),
            "hiragana_len={}",
            composing_text.text.chars().count()
        );
        let get_composed_start = Instant::now();
        let composed_text = get_composed_text(false, None, request_id)
            .map_err(|error| status_from_error("remove_text", error))?;
        performance_event_lazy!(
            request_id,
            "remove_text",
            "swift_get_composed_text",
            elapsed_ms(get_composed_start),
            "suggestions={}",
            composed_text.suggestions.len()
        );
        update_active_composition_state(&composing_text.text);
        performance_event_lazy!(
            request_id,
            "remove_text",
            "total",
            elapsed_ms(handler_start),
            "status=success;cursor={};hiragana_len={};suggestions={}",
            composing_text.cursor,
            composing_text.text.chars().count(),
            composed_text.suggestions.len()
        );

        Ok(Response::new(RemoveTextResponse {
            composing_text: Some(ComposingText {
                hiragana: composed_text.hiragana.unwrap_or(composing_text.text),
                suggestions: composed_text.suggestions,
            }),
            server_session_id: server_session_id(),
            raw_input: Some(raw_input),
        }))
    }

    async fn move_cursor(
        &self,
        request: Request<MoveCursorRequest>,
    ) -> Result<Response<MoveCursorResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let raw_offset = request.offset;
        if request.required_input_count.is_some() && raw_offset != 0 {
            return Err(Status::invalid_argument(
                "context refresh cannot move the cursor",
            ));
        }

        let use_cursor_prefix = raw_offset == 0;
        let move_start = Instant::now();
        let composing_text =
            move_cursor(raw_offset).map_err(|error| status_from_error("move_cursor", error))?;
        performance_event_lazy!(
            request_id,
            "move_cursor",
            "swift_move_cursor",
            elapsed_ms(move_start),
            "offset={raw_offset};hiragana_len={}",
            composing_text.text.chars().count()
        );
        let get_composed_start = Instant::now();
        let composed_text = if let Some(boundary) = request.required_input_count {
            get_composed_text_from_ffi(true, Some(boundary), false, request_id, true)
        } else {
            get_composed_text(use_cursor_prefix, None, request_id)
        }
        .map_err(|error| status_from_error("move_cursor", error))?;
        let raw_input = use_cursor_prefix
            .then(get_raw_input)
            .transpose()
            .map_err(|error| status_from_error("move_cursor", error))?;
        performance_event_lazy!(
            request_id,
            "move_cursor",
            "swift_get_composed_text",
            elapsed_ms(get_composed_start),
            "use_cursor_prefix={use_cursor_prefix};suggestions={}",
            composed_text.suggestions.len()
        );
        update_active_composition_state(&composing_text.text);
        performance_event_lazy!(
            request_id,
            "move_cursor",
            "total",
            elapsed_ms(handler_start),
            "status=success;offset={raw_offset};cursor={};hiragana_len={};suggestions={};use_cursor_prefix={use_cursor_prefix}",
            composing_text.cursor,
            composing_text.text.chars().count(),
            composed_text.suggestions.len()
        );

        Ok(Response::new(MoveCursorResponse {
            composing_text: Some(ComposingText {
                hiragana: composed_text.hiragana.unwrap_or(composing_text.text),
                suggestions: composed_text.suggestions,
            }),
            server_session_id: server_session_id(),
            raw_input,
        }))
    }

    async fn adjust_clause_boundary(
        &self,
        request: Request<AdjustClauseBoundaryRequest>,
    ) -> Result<Response<AdjustClauseBoundaryResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let current_input_count = validate_shrink_offset(request.current_input_count)?;
        let expected_raw_input = request.expected_raw_input;
        let expected_input_count = expected_raw_input.chars().count();
        if current_input_count as usize > expected_input_count {
            return Err(Status::invalid_argument(
                "adjust_clause_boundary boundary exceeds expected raw input",
            ));
        }
        let direction = match request.direction {
            -1 | 1 => request.direction,
            _ => {
                return Err(Status::invalid_argument(
                    "adjust_clause_boundary direction must be -1 or 1",
                ));
            }
        };

        let adjust_start = Instant::now();
        let adjustment =
            adjust_clause_boundary(current_input_count, direction, &expected_raw_input)
                .map_err(|error| status_from_error("adjust_clause_boundary", error))?;
        performance_event_lazy!(
            request_id,
            "adjust_clause_boundary",
            "swift_adjust_boundary",
            elapsed_ms(adjust_start),
            "current_input_count={current_input_count};expected_input_count={};direction={direction};applied={};adjusted_input_count={};cursor_offset={}",
            expected_input_count,
            adjustment.applied,
            adjustment.adjusted_input_count,
            adjustment.cursor_offset
        );

        if !adjustment.applied {
            performance_event_lazy!(
                request_id,
                "adjust_clause_boundary",
                "total",
                elapsed_ms(handler_start),
                "status=skipped;current_input_count={current_input_count};expected_input_count={};direction={direction}",
                expected_input_count
            );
            return Ok(Response::new(AdjustClauseBoundaryResponse {
                composing_text: None,
                applied: false,
                adjusted_input_count: current_input_count,
                cursor_offset: 0,
                server_session_id: server_session_id(),
            }));
        }

        let get_composed_start = Instant::now();
        let mut composed_text =
            match get_composed_text(true, Some(adjustment.adjusted_input_count), request_id) {
                Ok(composed_text) => composed_text,
                Err(error) => {
                    rollback_clause_boundary(
                        adjustment.adjusted_input_count,
                        current_input_count,
                        direction,
                        &expected_raw_input,
                    )
                    .map_err(|rollback_error| {
                        status_from_error(
                            "adjust_clause_boundary",
                            format!("{error}; {rollback_error}"),
                        )
                    })?;
                    return Err(status_from_error("adjust_clause_boundary", error));
                }
            };
        performance_event_lazy!(
            request_id,
            "adjust_clause_boundary",
            "swift_get_composed_text",
            elapsed_ms(get_composed_start),
            "suggestions={}",
            composed_text.suggestions.len()
        );

        if !composed_text
            .suggestions
            .iter()
            .any(|candidate| candidate.corresponding_count == adjustment.adjusted_input_count)
        {
            let cursor = get_cursor_position();
            if let Some(fallback) = hiragana_boundary_fallback(
                &adjustment.text,
                cursor,
                adjustment.adjusted_input_count,
            ) {
                composed_text = fallback;
                performance_event_lazy!(
                    request_id,
                    "adjust_clause_boundary",
                    "candidate_fallback",
                    0,
                    "status=hiragana;current_input_count={current_input_count};expected_input_count={};direction={direction};adjusted_input_count={};cursor={cursor}",
                    expected_input_count,
                    adjustment.adjusted_input_count
                );
            } else {
                rollback_clause_boundary(
                    adjustment.adjusted_input_count,
                    current_input_count,
                    direction,
                    &expected_raw_input,
                )
                .map_err(|error| status_from_error("adjust_clause_boundary", error))?;
                return Err(Status::internal(
                    "adjust_clause_boundary could not materialize the adjusted boundary",
                ));
            }
        }

        update_active_composition_state(&adjustment.text);
        performance_event_lazy!(
            request_id,
            "adjust_clause_boundary",
            "total",
            elapsed_ms(handler_start),
            "status=success;current_input_count={current_input_count};expected_input_count={};direction={direction};adjusted_input_count={};cursor_offset={};suggestions={}",
            expected_input_count,
            adjustment.adjusted_input_count,
            adjustment.cursor_offset,
            composed_text.suggestions.len()
        );
        Ok(Response::new(AdjustClauseBoundaryResponse {
            composing_text: Some(ComposingText {
                hiragana: composed_text.hiragana.unwrap_or(adjustment.text),
                suggestions: composed_text.suggestions,
            }),
            applied: true,
            adjusted_input_count: adjustment.adjusted_input_count,
            cursor_offset: adjustment.cursor_offset,
            server_session_id: server_session_id(),
        }))
    }

    async fn update_composition_snapshot(
        &self,
        request: Request<UpdateCompositionSnapshotRequest>,
    ) -> Result<Response<UpdateCompositionSnapshotResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let operation = CompositionSnapshotOperation::try_from(request.operation)
            .map_err(|_| Status::invalid_argument("unknown composition snapshot operation"))?;

        unsafe {
            match operation {
                CompositionSnapshotOperation::Unspecified => {
                    return Err(Status::invalid_argument(
                        "composition snapshot operation is required",
                    ));
                }
                CompositionSnapshotOperation::Clear => ClearComposingTextSnapshots(),
                CompositionSnapshotOperation::Push => {
                    PushComposingTextSnapshot(request.selected_candidate_id)
                }
                CompositionSnapshotOperation::Pop => {
                    PopComposingTextSnapshot(request.selected_candidate_id)
                }
            }
        }
        performance_event_lazy!(
            request_id,
            "update_composition_snapshot",
            "total",
            elapsed_ms(handler_start),
            "status=success;operation={operation:?}"
        );

        Ok(Response::new(UpdateCompositionSnapshotResponse {
            server_session_id: server_session_id(),
        }))
    }

    async fn clear_text(
        &self,
        request: Request<ClearTextRequest>,
    ) -> Result<Response<ClearTextResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, false, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let clear_start = Instant::now();
        release_composition_state();
        mutation_guard.release();
        performance_event_lazy!(
            request_id,
            "clear_text",
            "swift_clear_text",
            elapsed_ms(clear_start),
            "status=success"
        );
        performance_event_lazy!(
            request_id,
            "clear_text",
            "total",
            elapsed_ms(handler_start),
            "status=success"
        );
        HAS_ACTIVE_COMPOSITION.store(false, Ordering::Relaxed);
        Ok(Response::new(ClearTextResponse {
            server_session_id: server_session_id(),
        }))
    }

    async fn shrink_text(
        &self,
        request: Request<ShrinkTextRequest>,
    ) -> Result<Response<ShrinkTextResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let raw_offset = validate_shrink_offset(request.offset)?;

        let shrink_start = Instant::now();
        let composing_text =
            shrink_text(raw_offset).map_err(|error| status_from_error("shrink_text", error))?;
        performance_event_lazy!(
            request_id,
            "shrink_text",
            "swift_shrink_text",
            elapsed_ms(shrink_start),
            "offset={raw_offset};hiragana_len={}",
            composing_text.text.chars().count()
        );
        let get_composed_start = Instant::now();
        let composed_text = get_composed_text(false, None, request_id)
            .map_err(|error| status_from_error("shrink_text", error))?;
        performance_event_lazy!(
            request_id,
            "shrink_text",
            "swift_get_composed_text",
            elapsed_ms(get_composed_start),
            "suggestions={}",
            composed_text.suggestions.len()
        );
        update_active_composition_state(&composing_text.text);
        performance_event_lazy!(
            request_id,
            "shrink_text",
            "total",
            elapsed_ms(handler_start),
            "status=success;hiragana_len={};suggestions={}",
            composing_text.text.chars().count(),
            composed_text.suggestions.len()
        );

        Ok(Response::new(ShrinkTextResponse {
            composing_text: Some(ComposingText {
                hiragana: composed_text.hiragana.unwrap_or(composing_text.text),
                suggestions: composed_text.suggestions,
            }),
            server_session_id: server_session_id(),
            raw_input: get_raw_input().ok(),
        }))
    }

    async fn advance_clause(
        &self,
        request: Request<AdvanceClauseRequest>,
    ) -> Result<Response<AdvanceClauseResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let raw_offset = validate_shrink_offset(request.offset)?;

        let snapshot_rollback = CompositionSnapshotRollback::push(request.selected_candidate_id);

        let shrink_start = Instant::now();
        let shrunk_text =
            shrink_text(raw_offset).map_err(|error| status_from_error("advance_clause", error))?;
        let raw_input =
            get_raw_input().map_err(|error| status_from_error("advance_clause", error))?;
        performance_event_lazy!(
            request_id,
            "advance_clause",
            "swift_shrink_text",
            elapsed_ms(shrink_start),
            "offset={raw_offset};candidate_generation=deferred"
        );

        let move_start = Instant::now();
        let navigation_text =
            move_cursor(0).map_err(|error| status_from_error("advance_clause", error))?;
        let navigation_composed = get_composed_text(true, None, request_id)
            .map_err(|error| status_from_error("advance_clause", error))?;
        performance_event_lazy!(
            request_id,
            "advance_clause",
            "swift_move_cursor",
            elapsed_ms(move_start),
            "hiragana_len={};suggestions={}",
            navigation_text.text.chars().count(),
            navigation_composed.suggestions.len()
        );

        update_active_composition_state(&navigation_text.text);
        performance_event_lazy!(
            request_id,
            "advance_clause",
            "total",
            elapsed_ms(handler_start),
            "status=success;offset={raw_offset};navigation_suggestions={}",
            navigation_composed.suggestions.len()
        );

        let navigation_composing_text = ComposingText {
            hiragana: navigation_composed.hiragana.unwrap_or(navigation_text.text),
            suggestions: navigation_composed.suggestions,
        };
        snapshot_rollback.commit();
        Ok(Response::new(AdvanceClauseResponse {
            shrunk_text: Some(ComposingText {
                hiragana: shrunk_text.text,
                suggestions: Vec::new(),
            }),
            navigation_text: Some(navigation_composing_text),
            server_session_id: server_session_id(),
            raw_input,
        }))
    }

    async fn prepare_future_clauses(
        &self,
        request: Request<PrepareFutureClausesRequest>,
    ) -> Result<Response<PrepareFutureClausesResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let mut offset = validate_shrink_offset(request.initial_offset)?;
        let leave_at_last = request.leave_at_last;
        let mut advances = Vec::new();
        let mut snapshot_count = 0usize;
        let mut last_signature = None;
        let mut completed = false;
        let mut selected_candidate_id = request.initial_selected_candidate_id;

        let result = (|| -> Result<(), Box<Status>> {
            for _ in 0..shared::MAX_PREPARED_CLAUSE_ADVANCES {
                unsafe {
                    PushComposingTextSnapshot(selected_candidate_id);
                }
                snapshot_count += 1;

                let shrunk_text = shrink_text(offset).map_err(|error| {
                    Box::new(status_from_error("prepare_future_clauses", error))
                })?;
                let navigation_text = move_cursor(0).map_err(|error| {
                    Box::new(status_from_error("prepare_future_clauses", error))
                })?;
                let navigation_composed =
                    get_composed_text(true, None, request_id).map_err(|error| {
                        Box::new(status_from_error("prepare_future_clauses", error))
                    })?;

                let Some(selected) = navigation_composed.suggestions.first() else {
                    break;
                };
                selected_candidate_id = selected.candidate_id;
                unsafe {
                    PinLearningCandidate(selected_candidate_id);
                }
                let is_last = selected.subtext.is_empty();
                let signature = (
                    navigation_composed
                        .hiragana
                        .as_deref()
                        .unwrap_or(&navigation_text.text)
                        .to_string(),
                    selected.corresponding_count,
                    selected.subtext.clone(),
                );
                if last_signature.as_ref() == Some(&signature) {
                    break;
                }
                last_signature = Some(signature);
                offset = validate_shrink_offset(selected.corresponding_count).map_err(Box::new)?;
                let navigation_composing_text = ComposingText {
                    hiragana: navigation_composed.hiragana.unwrap_or(navigation_text.text),
                    suggestions: navigation_composed.suggestions,
                };
                advances.push(PreparedClauseAdvance {
                    shrunk_text: Some(ComposingText {
                        hiragana: shrunk_text.text,
                        suggestions: Vec::new(),
                    }),
                    navigation_text: Some(navigation_composing_text),
                });
                if is_last {
                    completed = true;
                    break;
                }
            }
            Ok(())
        })();

        let retained_snapshot_count = retained_prepared_snapshot_count(
            result.is_ok(),
            leave_at_last,
            completed,
            advances.len(),
        );
        for _ in retained_snapshot_count..snapshot_count {
            unsafe {
                PopComposingTextSnapshot(0);
            }
        }
        result.map_err(|status| *status)?;

        if leave_at_last && completed {
            if let Some(final_text) = advances
                .last()
                .and_then(|advance| advance.navigation_text.as_ref())
            {
                update_active_composition_state(&final_text.hiragana);
            }
        }

        performance_event_lazy!(
            request_id,
            "prepare_future_clauses",
            "total",
            elapsed_ms(handler_start),
            "status=success;advance_count={};leave_at_last={leave_at_last};completed={completed}",
            advances.len(),
        );
        Ok(Response::new(PrepareFutureClausesResponse {
            advances,
            server_session_id: server_session_id(),
            completed,
        }))
    }

    async fn set_context(
        &self,
        request: Request<shared::proto::SetContextRequest>,
    ) -> Result<Response<shared::proto::SetContextResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(false);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let context = request.context;
        let trimmed_context = context
            .split('\r')
            .rfind(|s| !s.is_empty())
            .unwrap_or_default();
        let original_len = context.chars().count();
        let trimmed_len = trimmed_context.chars().count();

        let context = cstring_from_input("SetContext.context", trimmed_context)
            .map_err(|error| status_from_error("set_context", error))?;
        let right_context = cstring_from_input("SetContext.right_context", &request.right_context)
            .map_err(|error| status_from_error("set_context", error))?;

        let set_context_start = Instant::now();
        unsafe { SetSurroundingContext(context.as_ptr(), right_context.as_ptr()) };
        performance_event_lazy!(
            request_id,
            "set_context",
            "swift_set_context",
            elapsed_ms(set_context_start),
            "original_len={original_len};trimmed_len={trimmed_len}"
        );
        performance_event_lazy!(
            request_id,
            "set_context",
            "total",
            elapsed_ms(handler_start),
            "status=success"
        );
        Ok(Response::new(shared::proto::SetContextResponse {
            server_session_id: server_session_id(),
        }))
    }

    async fn update_config(
        &self,
        request: Request<shared::proto::UpdateConfigRequest>,
    ) -> Result<Response<shared::proto::UpdateConfigResponse>, Status> {
        PipeClient::authorize_management(&request)?;
        let config_guard = self.config_update_lock.clone().lock_owned().await;
        let request = request.into_inner();
        let request_id = request_id_or_next(request.request_id);
        let handler_start = Instant::now();
        let load_config_start = Instant::now();
        let job = {
            let _mutation_guard = self.mutation_lock.lock().await;
            let _request_guard = ServerRequestGuard::begin(false);
            let _log_paths = reload_server_logging_from_settings();
            set_request_id(request_id);
            unsafe { LoadConfig() };
            match unsafe { GetConfigApplyStatus() } {
                1 => None,
                2 => {
                    let mut generation = 0;
                    let pointer = unsafe { TakeDictionaryModelPreparation(&mut generation) };
                    if pointer.is_null() {
                        return Err(Status::internal("dictionary preparation job is missing"));
                    }
                    Some((pointer as usize, generation))
                }
                _ => {
                    return Err(Status::failed_precondition("組み込み辞書を準備できませんでした。インストール済みの辞書データを確認してください。"));
                }
            }
        };
        let prepared = if let Some((address, generation)) = job {
            let mutation_lock = self.mutation_lock.clone();
            // This task owns the config guard and retained Swift job even if
            // the caller disconnects. Preparation never holds the input mutex.
            tokio::spawn(async move {
                let _config_guard = config_guard;
                let result = tokio::task::spawn_blocking(move || unsafe {
                    RunDictionaryModelPreparation(address as *mut c_void)
                })
                .await
                .unwrap_or(0);
                let _mutation_guard = mutation_lock.lock().await;
                set_request_id(request_id);
                unsafe { FinishDictionaryModelPreparation(generation, result == 1) }
            })
            .await
            .map_err(|_| Status::internal("dictionary preparation task failed"))?
        } else {
            drop(config_guard);
            1
        };
        if prepared != 1 {
            return Err(Status::failed_precondition(
                "設定は保存されましたが、変換モデルを準備できませんでした。",
            ));
        }
        let _mutation_guard = self.mutation_lock.lock().await;
        set_request_id(request_id);
        let has_active_composition = query_active_composition_state();
        performance_event_lazy!(
            request_id,
            "update_config",
            "swift_load_config",
            elapsed_ms(load_config_start),
            "active_composition={has_active_composition}"
        );
        HAS_ACTIVE_COMPOSITION.store(has_active_composition, Ordering::Relaxed);
        performance_event_lazy!(
            request_id,
            "update_config",
            "total",
            elapsed_ms(handler_start),
            "status=success;active_composition={has_active_composition}"
        );
        Ok(Response::new(shared::proto::UpdateConfigResponse {
            server_session_id: server_session_id(),
        }))
    }

    async fn commit_learning_candidate(
        &self,
        request: Request<shared::proto::CommitLearningCandidateRequest>,
    ) -> Result<Response<shared::proto::CommitLearningCandidateResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let candidate_id = request.candidate_id;
        let commit_kind = request.commit_kind;

        let commit_start = Instant::now();
        let committed = swift_commit_learning_candidate(candidate_id, commit_kind);
        if !committed {
            log_event(
                ServerLogLevel::Warn,
                &format!(
                    "[commit_learning_candidate] candidate not learned candidate_id={candidate_id};commit_kind={commit_kind}"
                ),
            );
        }
        performance_event_lazy!(
            request_id,
            "commit_learning_candidate",
            "swift_commit_learning_candidate",
            elapsed_ms(commit_start),
            "candidate_id={candidate_id};commit_kind={commit_kind};committed={committed}"
        );
        performance_event_lazy!(
            request_id,
            "commit_learning_candidate",
            "total",
            elapsed_ms(handler_start),
            "status=success;candidate_id={candidate_id};commit_kind={commit_kind};committed={committed}"
        );

        Ok(Response::new(
            shared::proto::CommitLearningCandidateResponse {
                server_session_id: server_session_id(),
            },
        ))
    }

    async fn commit_learning_candidates(
        &self,
        request: Request<shared::proto::CommitLearningCandidatesRequest>,
    ) -> Result<Response<shared::proto::CommitLearningCandidatesResponse>, Status> {
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let requested_count = request.commits.len();

        let commit_start = Instant::now();
        let committed_count = swift_commit_learning_candidates(&request.commits);
        performance_event_lazy!(
            request_id,
            "commit_learning_candidates",
            "swift_commit_learning_candidates",
            elapsed_ms(commit_start),
            "requested_count={requested_count};committed_count={committed_count};clear_text={}",
            request.clear_text
        );
        let text_cleared = if request.clear_text {
            let clear_start = Instant::now();
            release_composition_state();
            mutation_guard.release();
            performance_event_lazy!(
                request_id,
                "commit_learning_candidates",
                "clear_text",
                elapsed_ms(clear_start),
                "status=success"
            );
            true
        } else {
            false
        };
        performance_event_lazy!(
            request_id,
            "commit_learning_candidates",
            "total",
            elapsed_ms(handler_start),
            "status=success;requested_count={requested_count};committed_count={committed_count};text_cleared={text_cleared}"
        );

        Ok(Response::new(
            shared::proto::CommitLearningCandidatesResponse {
                server_session_id: server_session_id(),
                committed_count: u32::try_from(committed_count).unwrap_or(u32::MAX),
                text_cleared,
            },
        ))
    }

    async fn reset_learning_memory(
        &self,
        request: Request<shared::proto::ResetLearningMemoryRequest>,
    ) -> Result<Response<shared::proto::ResetLearningMemoryResponse>, Status> {
        PipeClient::authorize_management(&request)?;
        let _mutation_guard = self.mutation_lock.lock().await;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(false);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();

        let reset_start = Instant::now();
        let reset = swift_reset_learning_memory();
        if !reset {
            log_event(
                ServerLogLevel::Warn,
                "[reset_learning_memory] Swift reset returned false",
            );
        }
        performance_event_lazy!(
            request_id,
            "reset_learning_memory",
            "swift_reset_learning_memory",
            elapsed_ms(reset_start),
            "reset={reset}"
        );
        performance_event_lazy!(
            request_id,
            "reset_learning_memory",
            "total",
            elapsed_ms(handler_start),
            "status=success;reset={reset}"
        );

        Ok(Response::new(shared::proto::ResetLearningMemoryResponse {
            server_session_id: server_session_id(),
            reset,
        }))
    }

    async fn log_performance(
        &self,
        request: Request<PerformanceLogRequest>,
    ) -> Result<Response<PerformanceLogResponse>, Status> {
        PipeClient::authorize_connection(&request)?;
        let _request_guard = ServerRequestGuard::begin(false);
        let request = request.into_inner();
        log_performance_event(
            request.request_id,
            &request.component,
            &request.operation,
            &request.stage,
            u128::from(request.elapsed_ms),
            &request.details,
        );
        Ok(Response::new(PerformanceLogResponse {}))
    }
}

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

    let service = MyAzookeyService::default();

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

    async fn wait_for_shutdown_signal() {
        let mut ctrl_c = tokio::signal::windows::ctrl_c().ok();
        let mut ctrl_close = tokio::signal::windows::ctrl_close().ok();
        let mut ctrl_logoff = tokio::signal::windows::ctrl_logoff().ok();
        let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown().ok();

        tokio::select! {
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
        // Flush pending debounced selection overrides immediately on shutdown signal
        // before waiting for active named-pipe clients to drain. (Abrupt TerminateProcess
        // kills remain bounded by the 500ms debounce window.)
        swift_flush_learning_selection_overrides();
    }

    let serve_result = Server::builder()
        .add_service(AzookeyServiceServer::new(service))
        .add_service(reflection_service)
        .serve_with_incoming_shutdown(incoming, wait_for_shutdown_signal())
        .await;

    swift_flush_learning_selection_overrides();

    serve_result.map_err(|error| {
        log_event(
            ServerLogLevel::Error,
            &format!("AzookeyServer terminated with error: {error}"),
        );
        std::io::Error::other(error)
    })?;

    Ok(())
}

#[cfg(test)]
mod path_tests {
    #[tokio::test]
    async fn jev_denied_request_never_waits_for_composition_lock() {
        use shared::proto::azookey_service_server::AzookeyService;
        let service = super::MyAzookeyService::default();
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
        assert!(!super::valid_jev_request(&request));
        request.allow_remote = true;
        assert!(super::valid_jev_request(&request));
        request.candidates.resize(33, "貴社".into());
        assert!(!super::valid_jev_request(&request));
        request.candidates.truncate(2);
        request.context = "あ".repeat(2049);
        assert!(!super::valid_jev_request(&request));
    }

    use super::{
        decode_reconversion_readings, hiragana_boundary_fallback, merge_reconversion_suggestions,
        resolve_log_path_from_roots, retained_prepared_snapshot_count,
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
        use std::{os::windows::io::IntoRawHandle, sync::Arc};
        use tokio::net::windows::named_pipe::NamedPipeClient;
        use tonic::{transport::server::Connected, Code, Request};

        fn request<T>(body: T, client: &Arc<PipeClient>) -> Request<T> {
            let mut request = Request::new(body);
            request.extensions_mut().insert(Arc::clone(client));
            request
        }

        let path = format!(
            r"\\.\pipe\LOCAL\azookey_reconversion_owner_test_{}_{}",
            std::process::id(),
            super::next_request_id()
        );
        let mut incoming = Box::pin(TonicNamedPipeServer::new(&path).unwrap());
        let first_handle = shared::open_named_pipe_client_handle(&path).unwrap();
        let _first_pipe =
            unsafe { NamedPipeClient::from_raw_handle(first_handle.into_raw_handle()) }.unwrap();
        let first_transport = std::future::poll_fn(|cx| incoming.as_mut().poll_next(cx))
            .await
            .unwrap()
            .unwrap();
        let second_handle = shared::open_named_pipe_client_handle(&path).unwrap();
        let _second_pipe =
            unsafe { NamedPipeClient::from_raw_handle(second_handle.into_raw_handle()) }.unwrap();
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
        let mut sink = super::ServerCrashTraceSink::default();

        sink.write_to_path(
            &path,
            &super::CrashTraceFields {
                component: "swift",
                operation: "GetComposedText",
                stage: "requestCandidates",
                state: "begin",
                details: &"long_detail=1234567890;".repeat(20),
            },
        )
        .expect("begin trace write should succeed");

        let begin_text = std::fs::read_to_string(&path).expect("begin trace should be readable");
        assert_eq!(begin_text.len(), super::SERVER_CRASH_TRACE_SLOT_BYTES);
        assert!(super::crash_trace_is_in_progress(&begin_text));
        let begin_json: serde_json::Value =
            serde_json::from_str(&begin_text).expect("begin trace must be valid JSON");
        assert_eq!(begin_json["state"], "begin");

        sink.write_to_path(
            &path,
            &super::CrashTraceFields {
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
        assert_eq!(completed_text.len(), super::SERVER_CRASH_TRACE_SLOT_BYTES);
        assert!(!super::crash_trace_is_in_progress(&completed_text));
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
        let mut sink = super::ServerCrashTraceSink::default();
        let oversized = "あ\"".repeat(2000);

        sink.write_to_path(
            &path,
            &super::CrashTraceFields {
                component: "swift",
                operation: "GetComposedText",
                stage: "requestCandidates",
                state: "begin",
                details: &oversized,
            },
        )
        .expect("oversized trace write should succeed");

        let text = std::fs::read_to_string(&path).expect("trace should be readable");
        assert_eq!(text.len(), super::SERVER_CRASH_TRACE_SLOT_BYTES);
        assert!(super::crash_trace_is_in_progress(&text));
        let json: serde_json::Value =
            serde_json::from_str(&text).expect("truncated trace must remain valid JSON");
        assert_eq!(json["state"], "begin");
        assert!(json["details"].as_str().is_some_and(|s| !s.is_empty()));

        sink.reset();
    }

    #[test]
    fn server_log_level_from_bytes_matches_all_levels_case_insensitively() {
        use super::{server_log_level_from_bytes, ServerLogLevel};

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
        let sink = Arc::new(Mutex::new(super::ServerCrashTraceSink::default()));

        let mut handles = Vec::new();
        for worker in 0..4 {
            let sink = Arc::clone(&sink);
            let path = Arc::clone(&path);
            handles.push(std::thread::spawn(move || {
                for iter in 0..25 {
                    let details = format!("worker={worker};iter={iter}");
                    let fields = super::CrashTraceFields {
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
                &super::CrashTraceFields {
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
        let mut sink = super::ServerCrashTraceSink::default();
        let fields = super::CrashTraceFields {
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
        assert!(super::crash_trace_is_in_progress(&text));
        sink.reset();
    }
}
