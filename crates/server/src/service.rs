use crate::ffi::{
    self, add_text, add_text_direct, adjust_clause_boundary, clear_text, cstring_from_input,
    get_composed_text, get_composed_text_from_ffi, get_cursor_position, get_raw_input,
    get_reconversion_composed_text, hiragana_boundary_fallback, infer_reconversion_readings,
    move_cursor, query_active_composition_state, remove_text, rollback_clause_boundary,
    set_request_id, shrink_text, swift_commit_learning_candidate, swift_commit_learning_candidates,
    swift_reset_learning_memory, update_active_composition_state, ComposedText, RawComposingText,
};
use crate::logging::{
    elapsed_ms, log_event, log_performance_event, reload_server_logging_from_settings,
    request_id_or_next, server_session_id, ServerLogLevel, ServerRequestGuard,
};
use azookey_server::{CompositionOwner, PipeClient};
use shared::proto::azookey_service_server::AzookeyService;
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
use std::{
    collections::HashSet,
    ffi::CString,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};
use tonic::{Request, Response, Status};

static JEV_CONVERSION_ENABLED: AtomicBool = AtomicBool::new(false);
// Bound concurrent OpenAI requests so rapid cursor movement cannot accumulate unbounded work.
static JEV_REQUEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const INPUT_STYLE_DIRECT: i32 = 1;
const MAX_RECONVERSION_SURFACE_COUNT: usize = 128;
const MAX_RECONVERSION_READINGS: usize = 4;
pub(crate) const MAX_RECONVERSION_SUGGESTIONS: usize = 100;

pub(crate) fn set_jev_conversion_enabled(enabled: bool) {
    JEV_CONVERSION_ENABLED.store(enabled, Ordering::Relaxed);
}

fn status_from_error(scope: &str, error: String) -> Status {
    log_event(ServerLogLevel::Error, &error);
    Status::internal(format!("{scope} failed"))
}

#[allow(clippy::result_large_err)]
pub(crate) fn validate_shrink_offset(offset: i32) -> Result<i32, Status> {
    if offset < 0 {
        Err(Status::invalid_argument(
            "shrink_text offset must be non-negative",
        ))
    } else {
        Ok(offset)
    }
}

#[allow(clippy::result_large_err)]
pub(crate) fn validate_reconversion_surface(surface: &str) -> Result<usize, Status> {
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

pub(crate) fn merge_reconversion_suggestions(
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
pub(crate) fn retained_prepared_snapshot_count(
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

struct CompositionSnapshotRollback {
    armed: bool,
}

impl CompositionSnapshotRollback {
    fn push(selected_candidate_id: u64) -> Self {
        ffi::push_composing_text_snapshot(selected_candidate_id);
        Self { armed: true }
    }

    fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for CompositionSnapshotRollback {
    fn drop(&mut self) {
        if self.armed {
            ffi::pop_composing_text_snapshot(0);
        }
    }
}

pub(crate) fn valid_jev_request(request: &shared::proto::RerankCandidatesRequest) -> bool {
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
    converter: Option<tokio::runtime::Handle>,
    pub(crate) mutation_lock: Arc<tokio::sync::Mutex<CompositionOwner>>,
    config_update_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) shutdown_requested: Arc<tokio::sync::Notify>,
}

fn release_composition_state() {
    clear_text(); // Also clears snapshots and cached/pinned learning candidates.
    ffi::set_context_empty();
    ffi::set_active_composition(false);
}

fn release_composition_state_for_recovery() {
    ffi::reset_text_for_recovery();
    ffi::set_context_empty();
    ffi::set_active_composition(false);
}

impl MyAzookeyService {
    pub(crate) fn on_current_thread() -> Self {
        Self {
            converter: Some(tokio::runtime::Handle::current()),
            ..Self::default()
        }
    }
}

// Swift state is @MainActor. Dropping the RPC aborts a queued task, while
// synchronous FFI keeps its mutation guard until the call actually returns.
macro_rules! on_converter {
    ($service:ident, $method:ident, $request:ident) => {
        if let Some(handle) = &$service.converter {
            let mut local = $service.clone();
            local.converter = None;
            let mut task = tokio::task::JoinSet::new();
            task.spawn_on(
                async move {
                    PipeClient::authorize_connection(&$request)?;
                    local.$method($request).await
                },
                handle,
            );
            return task
                .join_next()
                .await
                .expect("one converter task")
                .map_err(|_| Status::internal("converter task failed"))?;
        }
    };
}

#[tonic::async_trait]
impl AzookeyService for MyAzookeyService {
    async fn request_shutdown(
        &self,
        request: Request<shared::proto::RequestShutdownRequest>,
    ) -> Result<Response<shared::proto::RequestShutdownResponse>, Status> {
        PipeClient::authorize_management(&request)?;
        if request.get_ref().expected_process_id != std::process::id() {
            return Err(Status::failed_precondition(
                "server process no longer matches",
            ));
        }
        self.shutdown_requested.notify_one();
        Ok(Response::new(shared::proto::RequestShutdownResponse {}))
    }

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
                    let index = ffi::select_jev_candidate(&json);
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
        on_converter!(self, append_text, request);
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
        on_converter!(self, replace_composition, request);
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
        ffi::reset_text_for_recovery();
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
                CompositionOperationKind::SnapshotClear => ffi::clear_composing_text_snapshots(),
                CompositionOperationKind::SnapshotPush => ffi::push_composing_text_snapshot(0),
                CompositionOperationKind::SnapshotPop => {
                    ffi::pop_composing_text_snapshot(0);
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
        on_converter!(self, start_reconversion, request);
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
        on_converter!(self, remove_text, request);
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
        on_converter!(self, move_cursor, request);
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
        on_converter!(self, adjust_clause_boundary, request);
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
        on_converter!(self, update_composition_snapshot, request);
        let mut mutation_guard = self.mutation_lock.lock().await;
        mutation_guard.authorize(&request, true, release_composition_state)?;
        let request = request.into_inner();
        let _request_guard = ServerRequestGuard::begin(true);
        let request_id = request_id_or_next(request.request_id);
        set_request_id(request_id);
        let handler_start = Instant::now();
        let operation = CompositionSnapshotOperation::try_from(request.operation)
            .map_err(|_| Status::invalid_argument("unknown composition snapshot operation"))?;

        match operation {
            CompositionSnapshotOperation::Unspecified => {
                return Err(Status::invalid_argument(
                    "composition snapshot operation is required",
                ));
            }
            CompositionSnapshotOperation::Clear => ffi::clear_composing_text_snapshots(),
            CompositionSnapshotOperation::Push => {
                ffi::push_composing_text_snapshot(request.selected_candidate_id)
            }
            CompositionSnapshotOperation::Pop => {
                ffi::pop_composing_text_snapshot(request.selected_candidate_id)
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
        on_converter!(self, clear_text, request);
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
        ffi::set_active_composition(false);
        Ok(Response::new(ClearTextResponse {
            server_session_id: server_session_id(),
        }))
    }

    async fn shrink_text(
        &self,
        request: Request<ShrinkTextRequest>,
    ) -> Result<Response<ShrinkTextResponse>, Status> {
        on_converter!(self, shrink_text, request);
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
        on_converter!(self, advance_clause, request);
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
        on_converter!(self, prepare_future_clauses, request);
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
                ffi::push_composing_text_snapshot(selected_candidate_id);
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
                ffi::pin_learning_candidate(selected_candidate_id);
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
            ffi::pop_composing_text_snapshot(0);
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
        on_converter!(self, set_context, request);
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
        ffi::set_surrounding_context(&context, &right_context);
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
        on_converter!(self, update_config, request);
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
            ffi::load_config();
            match ffi::get_config_apply_status() {
                1 => None,
                2 => {
                    let Some(prepared_job) = ffi::take_dictionary_model_preparation() else {
                        return Err(Status::internal("dictionary preparation job is missing"));
                    };
                    Some(prepared_job)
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
                let result = tokio::task::spawn_blocking(move || {
                    ffi::run_dictionary_model_preparation(address)
                })
                .await
                .unwrap_or(0);
                let _mutation_guard = mutation_lock.lock().await;
                set_request_id(request_id);
                ffi::finish_dictionary_model_preparation(generation, result == 1)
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
        ffi::set_active_composition(has_active_composition);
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
        on_converter!(self, commit_learning_candidate, request);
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
        on_converter!(self, commit_learning_candidates, request);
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
        on_converter!(self, reset_learning_memory, request);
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
