use crate::logging::{
    flush_server_logs, log_event, now_timestamp_millis, optional_cstr_cow, resolve_log_path,
    should_log, ServerLogLevel,
};
use std::{
    cell::Cell,
    ffi::c_char,
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Memory::{
            CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE,
            MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
        },
    },
};

pub(crate) const SERVER_CRASH_TRACE_FILE_NAME: &str = "server-crash-trace.json";
pub(crate) const SERVER_PREVIOUS_CRASH_TRACE_FILE_NAME: &str = "server-crash-trace.previous.json";
pub(crate) const LAUNCHER_CRASH_TRACE_FILE_NAME: &str = "launcher-crash-trace.json";
pub(crate) const LAUNCHER_PREVIOUS_CRASH_TRACE_FILE_NAME: &str =
    "launcher-crash-trace.previous.json";
pub(crate) const SERVER_CRASH_TRACE_SLOT_BYTES: usize = 4096;

static SERVER_CRASH_TRACE_SINK: OnceLock<Mutex<ServerCrashTraceSink>> = OnceLock::new();
static SERVER_CRASH_TRACE_ENABLED: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_crash_trace_enabled(enabled: bool) {
    SERVER_CRASH_TRACE_ENABLED.store(enabled, Ordering::Relaxed);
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

pub(crate) struct CrashTraceFields<'a> {
    pub(crate) component: &'a str,
    pub(crate) operation: &'a str,
    pub(crate) stage: &'a str,
    pub(crate) state: &'a str,
    pub(crate) details: &'a str,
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
pub(crate) struct ServerCrashTraceSink {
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

    pub(crate) fn write_to_path(
        &mut self,
        path: &Path,
        fields: &CrashTraceFields<'_>,
    ) -> std::io::Result<()> {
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

    pub(crate) fn write_or_open<F>(&mut self, resolve_path: F, fields: &CrashTraceFields<'_>)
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

    pub(crate) fn reset(&mut self) {
        self.mapped = None;
        self.open_failed = false;
    }
}

fn server_crash_trace_sink() -> &'static Mutex<ServerCrashTraceSink> {
    SERVER_CRASH_TRACE_SINK.get_or_init(|| Mutex::new(ServerCrashTraceSink::default()))
}

pub(crate) fn reset_server_crash_trace_sink() {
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

pub(crate) fn crash_trace_is_in_progress(trace: &str) -> bool {
    trace.contains("\"state\":\"begin\"") || trace.contains("\"state\": \"begin\"")
}

pub(crate) fn preserve_crash_trace_if_incomplete(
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

pub(crate) fn log_previous_crash_trace(label: &str, trace: &str) {
    log_event(
        ServerLogLevel::Warn,
        &format!(
            "{label} was still in progress: {}",
            compact_trace_for_log(trace)
        ),
    );
}

pub(crate) fn log_and_consume_previous_crash_trace_if_incomplete(file_name: &str, label: &str) {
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

pub(crate) fn write_crash_trace_file(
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

pub(crate) fn write_server_crash_trace(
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
