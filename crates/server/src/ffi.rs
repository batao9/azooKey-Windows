use crate::crash_trace::{AzookeyServerCrashTraceEnabled, AzookeyServerCrashTraceFromSwift};
use crate::logging::{
    add_elapsed_ms, elapsed_ms, log_event, performance_instant, should_log_performance,
    AzookeyServerLogEnabled, AzookeyServerLogFlushFromSwift, AzookeyServerLogFromSwift,
    AzookeyServerLogLevelEnabled, AzookeyServerPerformanceLogEnabled,
    AzookeyServerPerformanceLogFromSwift, ServerLogLevel,
};
use shared::proto::Suggestion;
use std::{
    collections::HashSet,
    ffi::{c_char, c_int, c_void, CStr, CString},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

static VERIFIED_MODEL: std::sync::OnceLock<Option<shared::zenzai::VerifiedModel>> =
    std::sync::OnceLock::new();
static HAS_ACTIVE_COMPOSITION: AtomicBool = AtomicBool::new(false);

pub(crate) struct RawComposingText {
    pub(crate) text: String,
    pub(crate) cursor: i32,
}

pub(crate) struct ComposedText {
    pub(crate) hiragana: Option<String>,
    pub(crate) suggestions: Vec<Suggestion>,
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

pub(crate) fn set_request_id(request_id: u64) {
    unsafe {
        SetRequestId(request_id);
    }
}

pub(crate) fn register_server_log_callbacks() {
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

pub(crate) fn cstring_from_input(scope: &str, value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|error| format!("[{scope}] CString::new failed: {error}"))
}

fn ffi_text_result(scope: &str, result: *mut c_char) -> Result<String, String> {
    let result = unsafe { OwnedFfiString::from_raw(scope, result)? };
    Ok(result.to_string_lossy())
}

pub(crate) fn initialize(path: &str) -> Result<(), String> {
    let path = cstring_from_input("Initialize.path", path)?;
    // The launcher has already selected the DLLs and model path. Revalidate
    // and retain the verified handle for v3.2-small on both CPU and GPU so
    // the file cannot be swapped before llama opens it.
    let backend = std::env::var("AZOOKEY_RUNTIME_BACKEND").unwrap_or_default();
    let model_env = std::env::var_os("AZOOKEY_RUNTIME_MODEL").map(std::path::PathBuf::from);
    let (use_zenzai, verified) = shared::zenzai::validate_server_runtime_env(
        &backend,
        model_env.as_deref(),
        shared::zenzai::open_verified,
    );
    if let Some(verified) = verified {
        let _ = VERIFIED_MODEL.set(Some(verified));
    }
    unsafe {
        Initialize(path.as_ptr(), use_zenzai);
        if GetConfigApplyStatus() != 1 {
            return Err("Swift engine initialization failed: bundled dictionary/config preparation did not succeed".to_string());
        }
    }
    Ok(())
}

pub(crate) fn add_text(input: &str) -> Result<RawComposingText, String> {
    let input = cstring_from_input("AppendText.input", input)?;

    unsafe {
        let mut cursor: c_int = 0;
        let result = AppendText(input.as_ptr(), &mut cursor);
        let text = ffi_text_result("AppendText", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

pub(crate) fn add_text_direct(input: &str) -> Result<RawComposingText, String> {
    let input = cstring_from_input("AppendTextDirect.input", input)?;

    unsafe {
        let mut cursor: c_int = 0;
        let result = AppendTextDirect(input.as_ptr(), &mut cursor);
        let text = ffi_text_result("AppendTextDirect", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

pub(crate) fn infer_reconversion_readings(surface: &str) -> Result<Vec<String>, String> {
    let surface = cstring_from_input("InferReconversionReadings.surface", surface)?;
    let result = unsafe { InferReconversionReadings(surface.as_ptr()) };
    if result.is_null() {
        return Ok(Vec::new());
    }
    let result = unsafe { OwnedFfiString::from_raw("InferReconversionReadings", result)? };
    decode_reconversion_readings(&result.to_string_lossy())
}

pub(crate) fn decode_reconversion_readings(encoded: &str) -> Result<Vec<String>, String> {
    let readings: Vec<String> = serde_json::from_str(encoded)
        .map_err(|error| format!("InferReconversionReadings returned invalid JSON: {error}"))?;
    if readings.iter().any(String::is_empty) {
        return Err("InferReconversionReadings returned an empty reading".to_string());
    }
    Ok(readings)
}

pub(crate) fn move_cursor(offset: i32) -> Result<RawComposingText, String> {
    unsafe {
        let mut cursor: c_int = 0;
        let result = MoveCursor(offset, &mut cursor);
        let text = ffi_text_result("MoveCursor", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

pub(crate) fn get_cursor_position() -> i32 {
    unsafe { GetCursorPosition() }
}

pub(crate) fn get_raw_input() -> Result<String, String> {
    unsafe { ffi_text_result("GetRawInput", GetRawInput()) }
}

pub(crate) struct RawClauseBoundaryAdjustment {
    pub(crate) text: String,
    pub(crate) applied: bool,
    pub(crate) adjusted_input_count: i32,
    pub(crate) cursor_offset: i32,
}

pub(crate) fn hiragana_boundary_fallback(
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

pub(crate) fn adjust_clause_boundary(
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

pub(crate) fn rollback_clause_boundary(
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

pub(crate) fn remove_text() -> Result<RawComposingText, String> {
    unsafe {
        let mut cursor: c_int = 0;
        let result = RemoveText(&mut cursor);
        let text = ffi_text_result("RemoveText", result)?;

        Ok(RawComposingText { text, cursor })
    }
}

pub(crate) fn clear_text() {
    unsafe {
        ClearText();
    }
}

pub(crate) fn swift_commit_learning_candidate(candidate_id: u64, commit_kind: i32) -> bool {
    unsafe { CommitLearningCandidate(candidate_id, commit_kind as c_int) }
}

pub(crate) fn swift_commit_learning_candidates(
    commits: &[shared::proto::LearningCandidateCommit],
) -> usize {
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

pub(crate) fn swift_flush_learning_selection_overrides() {
    unsafe { FlushLearningSelectionOverrides() };
}

pub(crate) fn swift_reset_learning_memory() -> bool {
    unsafe { ResetLearningMemory() }
}

pub(crate) fn warmup() -> bool {
    unsafe { Warmup() }
}

pub(crate) fn query_active_composition_state() -> bool {
    unsafe { HasActiveComposition() }
}

pub(crate) fn has_active_composition() -> bool {
    HAS_ACTIVE_COMPOSITION.load(Ordering::Relaxed)
}

pub(crate) fn update_active_composition_state(text: &str) {
    HAS_ACTIVE_COMPOSITION.store(!text.is_empty(), Ordering::Relaxed);
}

pub(crate) fn get_composed_text(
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

pub(crate) fn get_reconversion_composed_text(request_id: u64) -> Result<ComposedText, String> {
    get_composed_text_from_ffi(false, None, true, request_id, false)
}

pub(crate) fn get_composed_text_from_ffi(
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

pub(crate) fn shrink_text(offset: i32) -> Result<RawComposingText, String> {
    unsafe {
        let result = ShrinkText(offset);
        let text = ffi_text_result("ShrinkText", result)?;

        Ok(RawComposingText { text, cursor: 0 })
    }
}

pub(crate) fn set_active_composition(active: bool) {
    HAS_ACTIVE_COMPOSITION.store(active, Ordering::Relaxed);
}

pub(crate) fn set_context_empty() {
    unsafe { SetContext(c"".as_ptr()) };
}

pub(crate) fn set_surrounding_context(context: &CStr, right_context: &CStr) {
    unsafe { SetSurroundingContext(context.as_ptr(), right_context.as_ptr()) };
}

pub(crate) fn reset_text_for_recovery() {
    unsafe { ResetTextForRecovery() };
}

pub(crate) fn clear_composing_text_snapshots() {
    unsafe { ClearComposingTextSnapshots() };
}

pub(crate) fn push_composing_text_snapshot(selected_candidate_id: u64) {
    unsafe { PushComposingTextSnapshot(selected_candidate_id) };
}

pub(crate) fn pop_composing_text_snapshot(selected_candidate_id: u64) {
    unsafe { PopComposingTextSnapshot(selected_candidate_id) };
}

pub(crate) fn pin_learning_candidate(selected_candidate_id: u64) -> bool {
    unsafe { PinLearningCandidate(selected_candidate_id) }
}

pub(crate) fn select_jev_candidate(json: &CStr) -> c_int {
    unsafe { SelectJevCandidate(json.as_ptr()) }
}

pub(crate) fn load_config() {
    unsafe { LoadConfig() };
}

pub(crate) fn get_config_apply_status() -> i32 {
    unsafe { GetConfigApplyStatus() }
}

pub(crate) fn take_dictionary_model_preparation() -> Option<(usize, u64)> {
    let mut generation = 0;
    let pointer = unsafe { TakeDictionaryModelPreparation(&mut generation) };
    if pointer.is_null() {
        None
    } else {
        Some((pointer as usize, generation))
    }
}

pub(crate) fn run_dictionary_model_preparation(address: usize) -> i32 {
    unsafe { RunDictionaryModelPreparation(address as *mut c_void) }
}

pub(crate) fn finish_dictionary_model_preparation(generation: u64, succeeded: bool) -> i32 {
    unsafe { FinishDictionaryModelPreparation(generation, succeeded) }
}
