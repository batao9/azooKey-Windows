use super::{
    idle_mode_switch_request_is_current, language_bar_deferred_action,
    language_bar_toggle_requires_deferred_replay, mode_switch_request_is_current,
    reconversion_shortcut_matches, requires_action_recovery, standard_reconversion_available,
    Composition, CompositionState, DeferredClientAction, DeferredInputEvent, DeferredUserAction,
    KeyEventPhase, ModifierState, PendingLearningCommit, ProcessKeyResult,
    ReconversionKeyTestResult, MAX_RECONVERSION_SURFACE_COUNT, VK_CAPITAL_KEY_CODE,
    VK_CONVERT_KEY_CODE, VK_OEM_SLASH_KEY_CODE, VK_SPACE_KEY_CODE,
};
use crate::engine::client_action::ClientAction;
use crate::engine::input_mode::InputMode;
use crate::engine::ipc_service::client_performance_log_enabled;
use crate::engine::ipc_service::current_input_trace_request_id;
use crate::engine::ipc_service::is_non_destructive_ipc_error;
use crate::engine::ipc_service::ClientInputTraceGuard;
use crate::engine::state::keyboard_disabled_from_context;
use crate::engine::state::AppConfigSnapshot;
use crate::engine::state::IMEState;
use crate::engine::user_action::UserAction;
use crate::tsf::edit_session::is_edit_session_error;
use crate::tsf::edit_session::is_non_destructive_edit_session_error;
use crate::tsf::edit_session::EditSessionFailure;
use crate::tsf::edit_session::SelectedText;
use crate::tsf::factory::TextServiceFactory;
use crate::tsf::has_same_com_identity;
use anyhow::Context;
use anyhow::Result;
use shared::ReconversionKey;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;
use windows::core::AsImpl as _;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::UI::TextServices::ITfComposition;
use windows::Win32::UI::TextServices::ITfContext;
use windows::Win32::UI::TextServices::ITfRange;
use windows::Win32::UI::TextServices::ITfTextInputProcessor;

impl TextServiceFactory {
    pub(super) fn native_dispatch_guard(
        &self,
    ) -> Result<crate::tsf::native_replay::NativeDispatchGuard> {
        Ok(self.borrow()?.native_dispatch.enter())
    }

    pub(super) fn native_replay_pending(&self) -> Result<bool> {
        Ok(self
            .borrow()?
            .native_replay
            .as_ref()
            .is_some_and(|replay| replay.is_pending()))
    }

    pub(super) fn ensure_native_replay(&self) -> Result<()> {
        if self.borrow()?.native_replay.is_some() {
            return Ok(());
        }
        let dispatch = self.borrow()?.native_dispatch.clone();
        let replay = crate::tsf::native_replay::NativeReplay::new(dispatch).map_err(|error| {
            tracing::warn!(?error, "Could not prepare native recovery continuation");
            anyhow::Error::new(EditSessionFailure::CallbackNotCompleted)
        })?;
        self.borrow_mut()?.native_replay = Some(replay);
        Ok(())
    }

    pub(crate) fn refresh_recovered_display_before_actions(
        first_action: Option<&ClientAction>,
        refresh: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        // The frozen continuation prepares the entire old display and new
        // remainder atomically. A preceding recovery repaint would publish a
        // second IMM32 notification that can erase its pending result buffer.
        if first_action
            .is_some_and(|action| matches!(action, ClientAction::CommitPreviewAndAppend { .. }))
        {
            return Ok(());
        }
        refresh()
    }

    pub(super) fn cancel_native_replay(&self) {
        if let Ok(service) = self.borrow() {
            if let Some(replay) = &service.native_replay {
                replay.cancel();
            }
        }
    }

    fn post_native_replay(&self) -> Result<()> {
        let (this, context, composition, generation) = {
            let service = self.borrow()?;
            let composition = service.borrow_composition()?.tip_composition.clone();
            (
                service.this::<ITfTextInputProcessor>()?,
                service.context.clone(),
                composition,
                service.native_preview_commit_generation,
            )
        };
        let (Some(context), Some(composition)) = (context, composition) else {
            return Ok(());
        };
        let callback = move || {
            let factory: &TextServiceFactory = unsafe { this.as_impl() };
            let Ok(_dispatch) = factory.native_dispatch_guard() else {
                return;
            };
            let current = || {
                factory.borrow().ok().is_some_and(|service| {
                    service.native_preview_commit_generation == generation
                        && !service.disabled_context_observed
                        && service
                            .context
                            .as_ref()
                            .is_some_and(|current| has_same_com_identity(current, &context))
                        && service.borrow_composition().ok().is_some_and(|state| {
                            state
                                .tip_composition
                                .as_ref()
                                .is_some_and(|current| has_same_com_identity(current, &composition))
                        })
                })
            };
            if !current() {
                return;
            }
            let blocked = keyboard_disabled_from_context(&context)
                || factory.current_context_has_sensitive_input_scope();
            if !current() {
                return;
            }
            if blocked {
                factory.cancel_composition_for_disabled_context();
                return;
            }
            if let Err(error) = factory.flush_deferred_user_actions() {
                tracing::warn!(
                    ?error,
                    "Deferred native recovery continuation remains queued"
                );
            }
        };
        if let Some(replay) = &self.borrow()?.native_replay {
            replay.post(callback);
        }
        Ok(())
    }

    pub(super) fn log_client_performance(
        request_id: u64,
        operation: &str,
        stage: &str,
        elapsed: Duration,
        details: impl Into<String>,
    ) {
        if !client_performance_log_enabled() {
            return;
        }

        if let Ok(Some(ipc_service)) = IMEState::ipc_service() {
            ipc_service.log_client_performance(
                request_id,
                operation,
                stage,
                elapsed,
                details.into(),
            );
        }
    }

    fn ensure_ipc_service_for_key_event(operation: &str) -> bool {
        match IMEState::ensure_ipc_service() {
            Ok(true) => {
                tracing::debug!(operation, "Initialized IPC service during key event");
                true
            }
            Ok(false) => true,
            Err(error) => {
                tracing::debug!(
                    ?error,
                    operation,
                    "IPC service is unavailable during key event"
                );
                false
            }
        }
    }

    fn matching_idle_reconversion_preset(
        &self,
        key_code: usize,
    ) -> Result<Option<ReconversionKey>> {
        if self.has_deferred_input()? {
            return Ok(None);
        }
        if !matches!(
            key_code,
            VK_CONVERT_KEY_CODE | VK_SPACE_KEY_CODE | VK_OEM_SLASH_KEY_CODE
        ) {
            return Ok(None);
        }
        let composition_state = self.borrow()?.borrow_composition()?.state.clone();
        if composition_state != CompositionState::None {
            return Ok(None);
        }
        let preset = IMEState::app_config_snapshot()?
            .app_config()
            .shortcuts
            .reconversion_key;
        let modifiers = ModifierState {
            shift: self.shift_key_state().for_regular_key(),
            ctrl: Self::is_ctrl_pressed(),
            alt: Self::is_alt_pressed(),
            win: Self::is_win_pressed(),
        };
        Ok(reconversion_shortcut_matches(preset, key_code, modifiers).then_some(preset))
    }

    pub(crate) fn test_reconversion_key(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
    ) -> Result<ReconversionKeyTestResult> {
        if context.is_some_and(keyboard_disabled_from_context) {
            return Ok(ReconversionKeyTestResult::Unrelated);
        }
        let Some(preset) = self.matching_idle_reconversion_preset(wparam.0)? else {
            return Ok(ReconversionKeyTestResult::Unrelated);
        };
        let Some(context) = context else {
            return Ok(ReconversionKeyTestResult::NotHandled);
        };
        // OnTest runs synchronously in the key hot path. Probe only the range
        // shape here; the bounded text is read once in OnKeyDown.
        let has_selection = self.has_nonempty_selection(context)?;
        if has_selection {
            Ok(ReconversionKeyTestResult::Owned)
        } else if preset == ReconversionKey::Space {
            Ok(ReconversionKeyTestResult::MatchedEmpty)
        } else {
            Ok(ReconversionKeyTestResult::NotHandled)
        }
    }

    pub(crate) fn handle_reconversion_key(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
    ) -> Result<Option<bool>> {
        if context.is_some_and(keyboard_disabled_from_context) {
            return Ok(None);
        }
        let Some(preset) = self.matching_idle_reconversion_preset(wparam.0)? else {
            return Ok(None);
        };
        let Some(context) = context else {
            return Ok(Some(false));
        };
        self.start_reconversion_from_selection(context, preset)
    }

    pub(crate) fn handle_standard_reconversion(
        &self,
        context: &ITfContext,
        range: &ITfRange,
    ) -> Result<bool> {
        self.cleanup_observed_disabled_context()?;
        if !self.standard_reconversion_is_enabled() {
            return Ok(false);
        }
        self.start_reconversion_from_range(context, range, ReconversionKey::WinSlash)
            .map(|handled| handled.unwrap_or(false))
    }

    pub(crate) fn standard_reconversion_is_enabled(&self) -> bool {
        let Ok(config_snapshot) = IMEState::app_config_snapshot() else {
            return false;
        };
        let Ok(text_service) = self.borrow() else {
            return false;
        };
        let Ok(composition) = text_service.borrow_composition() else {
            return false;
        };
        standard_reconversion_available(
            config_snapshot.app_config().shortcuts.reconversion_key,
            &composition.state,
        )
    }

    fn start_reconversion_from_selection(
        &self,
        context: &ITfContext,
        preset: ReconversionKey,
    ) -> Result<Option<bool>> {
        self.start_reconversion(context, None, preset)
    }

    fn start_reconversion_from_range(
        &self,
        context: &ITfContext,
        range: &ITfRange,
        preset: ReconversionKey,
    ) -> Result<Option<bool>> {
        self.start_reconversion(context, Some(range), preset)
    }

    fn start_reconversion(
        &self,
        context: &ITfContext,
        range: Option<&ITfRange>,
        preset: ReconversionKey,
    ) -> Result<Option<bool>> {
        self.borrow_mut()?.context = Some(context.clone());
        let selected_text = match range {
            Some(range) => self.reconversion_text_for_range(context, range)?,
            None => self.selected_text(context)?,
        };
        let original = match selected_text {
            SelectedText::Text(original) => original,
            SelectedText::Unsupported => return Ok(Some(true)),
            SelectedText::Empty => {
                return if preset == ReconversionKey::Space {
                    Ok(None)
                } else {
                    Ok(Some(false))
                };
            }
        };

        // A matched shortcut owns the selected text. Unsupported or sensitive text is
        // intentionally left untouched instead of falling back to Space and replacing it.
        if original.chars().count() > MAX_RECONVERSION_SURFACE_COUNT
            || self.current_context_has_sensitive_input_scope()
        {
            return Ok(Some(true));
        }
        // Acquire the configuration snapshot before replacing the selected
        // document range, so a settings read failure remains non-destructive.
        let app_config_snapshot = IMEState::app_config_snapshot()?;
        if !Self::ensure_ipc_service_for_key_event("start_reconversion") {
            return Ok(Some(true));
        }
        let mut ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
        let reconversion = match ipc_service.start_reconversion(&original) {
            Ok(Some(reconversion)) => reconversion,
            Ok(None) => {
                let _ = IMEState::set_ipc_service(ipc_service);
                return Ok(Some(true));
            }
            Err(error) => {
                tracing::warn!(?error, "Failed to start server-side reconversion");
                let _ = IMEState::set_ipc_service(ipc_service);
                return Ok(Some(true));
            }
        };
        let Some(selected) =
            Self::select_candidate(&reconversion.candidates, reconversion.selection_index)
        else {
            let _ = ipc_service.clear_text();
            let _ = IMEState::set_ipc_service(ipc_service);
            return Ok(Some(true));
        };

        let composition_start = match range {
            Some(range) => self.start_composition_on_reconversion_range(context, range, &original),
            None => self.start_composition_on_selected_text(context, &original),
        };
        match composition_start {
            Ok(true) => {}
            Ok(false) => {
                let _ = ipc_service.clear_text();
                let _ = IMEState::set_ipc_service(ipc_service);
                return Ok(Some(true));
            }
            Err(error) => {
                tracing::warn!(?error, "Host rejected reconversion composition start");
                let _ = ipc_service.clear_text();
                let _ = IMEState::set_ipc_service(ipc_service);
                return Ok(Some(true));
            }
        }

        let initialize_result: Result<()> = (|| {
            let text_service = self.borrow()?;
            let mut composition = text_service.borrow_mut_composition()?;
            let tip_composition = composition.tip_composition.take();
            *composition = Composition::default();
            composition.tip_composition = tip_composition;
            composition.preview = selected.text.clone();
            composition.suffix = selected.sub_text.clone();
            composition.raw_input = reconversion.candidates.hiragana.clone();
            composition.raw_hiragana = reconversion.candidates.hiragana.clone();
            composition.corresponding_count = selected.corresponding_count;
            composition.selection_index = selected.index;
            composition.candidates = reconversion.candidates.clone();
            composition.state = CompositionState::Previewing;
            composition.reconversion_original = Some(original.clone());
            Ok(())
        })();
        if let Err(error) = initialize_result {
            tracing::warn!(
                ?error,
                "Failed to initialize reconversion composition state"
            );
            let _ = self.end_composition();
            let _ = ipc_service.clear_text();
            let _ = IMEState::set_ipc_service(ipc_service);
            return Ok(Some(true));
        }

        if let Err(error) = self.set_text(&selected.text, &selected.sub_text) {
            tracing::warn!(?error, "Failed to materialize reconversion candidate");
            let _ = self.set_text(&original, "");
            let _ = self.end_composition();
            if let Ok(text_service) = self.borrow() {
                if let Ok(mut composition) = text_service.borrow_mut_composition() {
                    *composition = Composition::default();
                }
            }
            let _ = ipc_service.clear_text();
            let _ = IMEState::set_ipc_service(ipc_service);
            return Ok(Some(true));
        }
        if let Err(error) = IMEState::set_input_mode(InputMode::Kana) {
            tracing::warn!(?error, "Failed to switch to Kana mode after reconversion");
        }
        if let Err(error) = self.update_lang_bar() {
            tracing::warn!(?error, "Failed to update language bar after reconversion");
        }
        let app_config = app_config_snapshot.app_config();
        if let Err(error) = self.sync_candidate_window_update(
            &mut ipc_service,
            &reconversion.candidates,
            selected.index,
            Some(true),
            true,
            Self::live_conversion_reading_update(
                app_config,
                &reconversion.candidates,
                &CompositionState::Previewing,
            ),
            Some(true),
            Self::live_conversion_reading_vertical_adjustment_for_update(
                app_config,
                &reconversion.candidates,
                &CompositionState::Previewing,
            ),
        ) {
            tracing::warn!(?error, "Failed to show reconversion candidates");
        }
        let _ = IMEState::set_ipc_service(ipc_service);
        Ok(Some(true))
    }

    #[tracing::instrument]
    pub(crate) fn process_key(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
        phase: KeyEventPhase,
    ) -> Result<ProcessKeyResult> {
        let standalone_trace = (current_input_trace_request_id().is_none()
            && client_performance_log_enabled())
        .then(ClientInputTraceGuard::begin);
        let trace_request_id = current_input_trace_request_id().or_else(|| {
            standalone_trace
                .as_ref()
                .map(ClientInputTraceGuard::request_id)
        });
        let total_start = trace_request_id.map(|_| Instant::now());
        let result: Result<ProcessKeyResult> = (|| {
            if phase == KeyEventPhase::Test && context.is_none_or(keyboard_disabled_from_context) {
                return Ok(None);
            }

            let is_ctrl_pressed = Self::is_ctrl_pressed();
            let is_alt_pressed = Self::is_alt_pressed();
            let is_win_pressed = Self::is_win_pressed();
            let shift_key_state = self.shift_key_state();
            let is_shift_pressed = shift_key_state.for_regular_key();
            let is_ctrl_space = is_ctrl_pressed && wparam.0 == 0x20;
            let is_capslock_key = wparam.0 == VK_CAPITAL_KEY_CODE
                || Self::is_translated_capslock_key(wparam.0, lparam);
            let is_eisu = if is_capslock_key {
                let keyboard_layout = Self::current_caps_lock_keyboard_layout();
                Self::is_eisu_shortcut(
                    wparam.0,
                    lparam,
                    shift_key_state.for_eisu_shortcut(),
                    is_ctrl_pressed,
                    is_alt_pressed,
                    keyboard_layout,
                )
            } else {
                false
            };
            let is_ctrl_enter = is_ctrl_pressed && wparam.0 == 0x0D;
            let is_ctrl_down = is_ctrl_pressed && wparam.0 == 0x28;
            let ctrl_conversion_function =
                Self::ctrl_conversion_shortcut_function(wparam.0, is_ctrl_pressed, is_alt_pressed);
            let is_shift_left = is_shift_pressed && wparam.0 == 0x25;
            let is_shift_right = is_shift_pressed && wparam.0 == 0x27;
            let is_shift_key = Self::is_shift_key(wparam);
            let is_alt_backquote = Self::is_alt_backquote(wparam, lparam);
            let config_snapshot_start = trace_request_id.map(|_| Instant::now());
            let config_snapshot = IMEState::app_config_snapshot()?;
            let app_config = config_snapshot.app_config();
            let romaji_lookup = config_snapshot.romaji_lookup();
            if let (Some(request_id), Some(config_snapshot_start)) =
                (trace_request_id, config_snapshot_start)
            {
                Self::log_client_performance(
                    request_id,
                    "process_key",
                    "config_snapshot",
                    config_snapshot_start.elapsed(),
                    format!(
                        "romaji_rows={};max_input_len={};max_multi_char_input_len={};wparam={}",
                        app_config.romaji_table.rows.len(),
                        romaji_lookup.max_input_len,
                        romaji_lookup.max_multi_char_input_len,
                        wparam.0
                    ),
                );
            }

            // Windows-key chords belong to the shell. The configured Win+/ path is
            // intercepted before process_key by the key-event sink.
            if is_win_pressed {
                return Ok(None);
            }

            // check shortcut keys
            if is_ctrl_pressed
                && !is_ctrl_space
                && !is_alt_backquote
                && !is_ctrl_enter
                && !is_ctrl_down
                && ctrl_conversion_function.is_none()
            {
                if phase == KeyEventPhase::Handle {
                    self.clear_temporary_latin_shift_pending_if_needed(!Self::is_shift_key(
                        wparam,
                    ))?;
                }
                return Ok(None);
            }

            if is_ctrl_space || is_alt_backquote || is_eisu {
                let shortcuts = &app_config.shortcuts;

                if is_ctrl_space && !shortcuts.ctrl_space_toggle {
                    if phase == KeyEventPhase::Handle {
                        self.clear_temporary_latin_shift_pending_if_needed(!Self::is_shift_key(
                            wparam,
                        ))?;
                    }
                    return Ok(None);
                }

                if is_alt_backquote && !shortcuts.alt_backquote_toggle {
                    if phase == KeyEventPhase::Handle {
                        self.clear_temporary_latin_shift_pending_if_needed(!Self::is_shift_key(
                            wparam,
                        ))?;
                    }
                    return Ok(None);
                }

                if is_eisu && !shortcuts.eisu_toggle {
                    if phase == KeyEventPhase::Handle {
                        self.clear_temporary_latin_shift_pending_if_needed(!Self::is_shift_key(
                            wparam,
                        ))?;
                    }
                    return Ok(None);
                }
            }

            let mode = IMEState::input_mode()?;
            let has_deferred_input = self.native_replay_pending()? || {
                let text_service = self.borrow()?;
                let composition = text_service.borrow_composition()?;
                !composition.deferred_actions.is_empty() || !composition.deferred_inputs.is_empty()
            };

            if has_deferred_input {
                let composition = self.borrow()?.borrow_composition()?.clone();
                let projection = Self::deferred_projection(&composition, mode);
                if projection.temporary_latin && is_shift_key && !is_shift_left && !is_shift_right {
                    if phase == KeyEventPhase::Handle {
                        self.enqueue_deferred_actions(
                            &composition,
                            vec![DeferredClientAction {
                                action: ClientAction::SetTemporaryLatinShiftPending(true),
                                transition: projection.state,
                            }],
                        )?;
                    }
                    return Ok(Some((
                        Vec::new(),
                        composition.state.clone(),
                        config_snapshot,
                    )));
                }

                let should_clear_shift_pending =
                    composition.temporary_latin_shift_pending && !is_shift_key;

                let action = if is_alt_backquote || is_eisu {
                    UserAction::ToggleInputMode
                } else if is_ctrl_enter {
                    UserAction::CommitFirstClause
                } else if is_ctrl_down {
                    UserAction::CommitAndNextClause
                } else if let Some(function) = ctrl_conversion_function {
                    UserAction::Function(function)
                } else if is_shift_left {
                    UserAction::AdjustClauseBoundary(-1)
                } else if is_shift_right {
                    UserAction::AdjustClauseBoundary(1)
                } else {
                    UserAction::try_from(wparam.0)?
                };

                let deferred_user_action = DeferredUserAction {
                    action,
                    is_shift_pressed,
                    is_shift_key,
                    shift_alphabet_shortcut: Self::is_shift_alphabet_shortcut(
                        wparam,
                        is_shift_pressed,
                    ),
                };

                if !self.process_deferred_user_action(
                    &composition,
                    deferred_user_action,
                    &config_snapshot,
                    false,
                    phase,
                )? {
                    if phase == KeyEventPhase::Handle {
                        self.clear_temporary_latin_shift_pending_if_needed(
                            should_clear_shift_pending,
                        )?;
                    }
                    return Ok(None);
                }
                return Ok(Some((
                    Vec::new(),
                    composition.state.clone(),
                    config_snapshot,
                )));
            }

            let action = if is_alt_backquote || is_eisu {
                Some(UserAction::ToggleInputMode)
            } else if is_ctrl_enter {
                Some(UserAction::CommitFirstClause)
            } else if is_ctrl_down {
                Some(UserAction::CommitAndNextClause)
            } else if let Some(function) = ctrl_conversion_function {
                Some(UserAction::Function(function))
            } else if is_shift_left {
                Some(UserAction::AdjustClauseBoundary(-1))
            } else if is_shift_right {
                Some(UserAction::AdjustClauseBoundary(1))
            } else {
                None
            };

            let (planned, should_clear_shift_pending) = {
                let text_service = self.borrow()?;
                let composition = text_service.borrow_composition()?;
                if composition.temporary_latin && is_shift_key && !is_shift_left && !is_shift_right
                {
                    return Ok(Some((
                        vec![ClientAction::SetTemporaryLatinShiftPending(true)],
                        composition.state.clone(),
                        config_snapshot,
                    )));
                }
                let should_clear_shift_pending =
                    composition.temporary_latin_shift_pending && !is_shift_key;
                let action = match action {
                    Some(action) => action,
                    None => UserAction::try_from(wparam.0)?,
                };
                let deferred_user_action = DeferredUserAction {
                    action,
                    is_shift_pressed,
                    is_shift_key,
                    shift_alphabet_shortcut: Self::is_shift_alphabet_shortcut(
                        wparam,
                        is_shift_pressed,
                    ),
                };
                (
                    Self::plan_deferred_user_action(
                        &composition,
                        &deferred_user_action,
                        &mode,
                        app_config,
                        romaji_lookup,
                    ),
                    should_clear_shift_pending,
                )
            };

            let Some((transition, actions)) = planned else {
                if phase == KeyEventPhase::Handle {
                    self.clear_temporary_latin_shift_pending_if_needed(should_clear_shift_pending)?;
                }
                return Ok(None);
            };

            if phase == KeyEventPhase::Handle
                && !Self::ensure_ipc_service_for_key_event("process_key")
            {
                return Ok(None);
            }

            Ok(Some((actions, transition, config_snapshot)))
        })();

        if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
            let details = match &result {
                Ok(Some((actions, transition, _))) => format!(
                    "status=success;handled=true;actions={};transition={transition:?};wparam={}",
                    actions.len(),
                    wparam.0
                ),
                Ok(None) => format!("status=success;handled=false;wparam={}", wparam.0),
                Err(error) => format!("status=error;wparam={};error={error:?}", wparam.0),
            };
            Self::log_client_performance(
                request_id,
                "process_key",
                "total",
                total_start.elapsed(),
                details,
            );
        }

        result
    }

    #[tracing::instrument]
    pub(crate) fn process_key_up(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
        phase: KeyEventPhase,
    ) -> Result<Option<(Vec<ClientAction>, CompositionState)>> {
        if phase == KeyEventPhase::Test && context.is_none_or(keyboard_disabled_from_context) {
            return Ok(None);
        }
        if !Self::is_shift_key(wparam) {
            return Ok(None);
        }
        let shift_only = !self.borrow()?.shift_key_used_in_chord;

        let has_deferred_input = self.native_replay_pending()? || {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?;
            !composition.deferred_actions.is_empty() || !composition.deferred_inputs.is_empty()
        };

        if has_deferred_input {
            let composition = self.borrow()?.borrow_composition()?.clone();
            let projection = Self::deferred_projection(&composition, IMEState::input_mode()?);
            if !projection.temporary_latin_shift_pending {
                return Ok(None);
            }
            let mut actions = vec![ClientAction::SetTemporaryLatinShiftPending(false)];
            if projection.temporary_latin && shift_only {
                actions.insert(0, ClientAction::SetTemporaryLatin(false));
            }
            if phase == KeyEventPhase::Handle {
                self.enqueue_deferred_actions(
                    &composition,
                    actions
                        .into_iter()
                        .map(|action| DeferredClientAction {
                            action,
                            transition: projection.state.clone(),
                        })
                        .collect(),
                )?;
            }
            return Ok(Some((Vec::new(), composition.state.clone())));
        }

        let (temporary_latin, temporary_latin_shift_pending, state) = {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?;
            (
                composition.temporary_latin,
                composition.temporary_latin_shift_pending,
                composition.state.clone(),
            )
        };

        if !temporary_latin_shift_pending {
            return Ok(None);
        }

        let mut actions = vec![ClientAction::SetTemporaryLatinShiftPending(false)];
        if temporary_latin && shift_only {
            actions.insert(0, ClientAction::SetTemporaryLatin(false));
        }

        if phase == KeyEventPhase::Handle
            && !Self::ensure_ipc_service_for_key_event("process_key_up")
        {
            return Ok(None);
        }

        Ok(Some((actions, state)))
    }

    pub(crate) fn has_deferred_input(&self) -> Result<bool> {
        let text_service = self.borrow()?;
        let composition = text_service.borrow_composition()?;
        Ok(text_service
            .native_replay
            .as_ref()
            .is_some_and(|replay| replay.is_pending())
            || !composition.deferred_actions.is_empty()
            || !composition.deferred_inputs.is_empty())
    }

    pub(crate) fn deferred_input_ready(&self) -> Result<bool> {
        Ok(self.has_deferred_input()?
            && !self.native_replay_pending()?
            && IMEState::ipc_service()?.is_none_or(|ipc_service| {
                !ipc_service.recovery_pending() || ipc_service.recovery_restart_ready()
            }))
    }

    pub(super) fn flush_deferred_user_actions(&self) -> Result<()> {
        let _dispatch = self.native_dispatch_guard()?;
        self.cleanup_observed_disabled_context()?;
        if self.native_replay_pending()? {
            return Ok(());
        }
        if let Some(ipc_service) = IMEState::ipc_service()? {
            ipc_service.ensure_server_restart_requested();
            if ipc_service.recovery_pending() && !ipc_service.recovery_restart_ready() {
                return Ok(());
            }
        }
        self.replay_deferred_user_actions(|actions, transition, config_snapshot| {
            self.handle_action_with_config_snapshot_inner(
                actions,
                transition,
                config_snapshot,
                true,
            )
        })
    }

    pub(super) fn replay_deferred_user_actions(
        &self,
        execute: impl FnMut(&[ClientAction], CompositionState, AppConfigSnapshot) -> Result<()>,
    ) -> Result<()> {
        self.replay_deferred_user_actions_with(|| self.ensure_native_replay(), execute)
    }

    pub(super) fn replay_deferred_user_actions_with<F>(
        &self,
        mut ensure_replay: F,
        mut execute: impl FnMut(&[ClientAction], CompositionState, AppConfigSnapshot) -> Result<()>,
    ) -> Result<()>
    where
        F: FnMut() -> Result<()>,
    {
        if self.native_replay_pending()? {
            return Ok(());
        }
        let mut execute_chunk = |ensure_replay: &mut F,
                                 actions: &[ClientAction],
                                 transition: CompositionState,
                                 config: AppConfigSnapshot|
         -> Result<bool> {
            let has_preview_commit = actions
                .iter()
                .any(|action| matches!(action, ClientAction::CommitPreviewAndAppend { .. }))
                || self
                    .borrow()?
                    .borrow_composition()?
                    .deferred_actions
                    .iter()
                    .any(|entry| {
                        matches!(entry.action, ClientAction::CommitPreviewAndAppend { .. })
                    });
            if has_preview_commit {
                ensure_replay()?;
            }
            let before = self.borrow()?.native_preview_commit_generation;
            let result = execute(actions, transition, config);
            let committed = self.borrow()?.native_preview_commit_generation != before;
            // The boundary may already be committed even when a later UI call
            // failed. Preserve the barrier before propagating that error.
            if committed {
                self.post_native_replay()?;
            }
            result?;
            Ok(committed)
        };
        loop {
            let composition = self.borrow()?.borrow_composition()?.clone();
            if !composition.deferred_actions.is_empty() {
                if execute_chunk(
                    &mut ensure_replay,
                    &[],
                    composition.state.clone(),
                    IMEState::app_config_snapshot()?,
                )? {
                    return Ok(());
                }
                continue;
            }

            let Some(event) = composition.deferred_inputs.front().cloned() else {
                self.borrow()?.borrow_mut_composition()?.deferred_projection = None;
                return Ok(());
            };

            match event {
                DeferredInputEvent::Actions(actions) => {
                    let text_service = self.borrow()?;
                    let mut composition = text_service.borrow_mut_composition()?;
                    composition.deferred_inputs.pop_front();
                    composition.deferred_actions.extend(actions);
                }
                DeferredInputEvent::User { input, fallback } => {
                    // Keep the user event queued until every fallible prerequisite for
                    // replanning has succeeded. A transient configuration or mode lookup
                    // failure must not discard the user's input.
                    let config_snapshot = IMEState::app_config_snapshot()?;
                    let mode = IMEState::input_mode()?;
                    let planned = Self::plan_deferred_user_action(
                        &composition,
                        &input,
                        &mode,
                        config_snapshot.app_config(),
                        config_snapshot.romaji_lookup(),
                    );
                    // This preflight can fail before the executor has a chance
                    // to retain actions. Keep the accepted physical event queued
                    // until its native continuation resources are available.
                    if planned.as_ref().is_some_and(|(_, actions)| {
                        actions.iter().any(|action| {
                            matches!(action, ClientAction::CommitPreviewAndAppend { .. })
                        })
                    }) {
                        ensure_replay()?;
                    }
                    self.borrow()?
                        .borrow_mut_composition()?
                        .deferred_inputs
                        .pop_front();
                    if let Some((transition, actions)) = planned {
                        if execute_chunk(&mut ensure_replay, &actions, transition, config_snapshot)?
                        {
                            return Ok(());
                        }
                    } else {
                        self.borrow()?
                            .borrow_mut_composition()?
                            .deferred_actions
                            .extend(fallback);
                    }
                }
            }
        }
    }

    #[tracing::instrument]
    pub fn handle_key(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<bool> {
        let _dispatch = self.native_dispatch_guard()?;
        self.cancel_jev_conversion();
        let input_trace = client_performance_log_enabled().then(ClientInputTraceGuard::begin);
        let total_start = input_trace.as_ref().map(|_| Instant::now());
        let result: Result<bool> = (|| {
            self.cleanup_observed_disabled_context()?;
            if let Some(context) = context {
                self.borrow_mut()?.context = Some(context.clone());
                let disabled = keyboard_disabled_from_context(context);
                self.set_keyboard_disabled_state(disabled)?;
                if disabled {
                    self.cancel_composition_for_disabled_context();
                    return Ok(false);
                }
            } else {
                self.set_keyboard_disabled_state(true)?;
                return Ok(false);
            };

            // Drain ready work before deciding ownership of the next physical key.
            // OnTest claims that callback even when the projected key is pass-through.
            let replay_ready = self.deferred_input_ready()?;
            let replay_failed = if replay_ready {
                match self.flush_deferred_user_actions() {
                    Ok(()) => false,
                    Err(error)
                        if requires_action_recovery(&error)
                            || is_non_destructive_ipc_error(&error) =>
                    {
                        tracing::warn!(
                            ?error,
                            "Deferred recovery failed; preserving the current key before retrying"
                        );
                        true
                    }
                    Err(error) => return Err(error),
                }
            } else {
                false
            };
            if replay_ready && !replay_failed && !self.has_deferred_input()? {
                // The sink could not probe selection before the queued work was
                // drained. Dispatch reconversion for this same physical key now.
                match self.handle_reconversion_key(context, wparam) {
                    Ok(Some(handled)) => return Ok(handled),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            "Reconversion after deferred replay failed; passing key through"
                        );
                        return Ok(false);
                    }
                }
            }
            if let Some((actions, transition, config_snapshot)) =
                self.process_key(context, wparam, lparam, KeyEventPhase::Handle)?
            {
                if actions.is_empty() {
                    if !replay_failed {
                        self.flush_deferred_user_actions()?;
                    }
                } else {
                    self.handle_action_with_config_snapshot(&actions, transition, config_snapshot)?;
                }
                Ok(true)
            } else {
                Ok(false)
            }
        })();

        if let (Some(input_trace), Some(total_start)) = (input_trace.as_ref(), total_start) {
            let request_id = input_trace.request_id();
            let details = match &result {
                Ok(handled) => format!(
                    "status=success;handled={handled};wparam={};lparam={}",
                    wparam.0, lparam.0
                ),
                Err(error) => format!(
                    "status=error;wparam={};lparam={};error={error:?}",
                    wparam.0, lparam.0
                ),
            };
            Self::log_client_performance(
                request_id,
                "handle_key",
                "total",
                total_start.elapsed(),
                details,
            );
        }

        match result {
            Ok(handled) => Ok(handled),
            Err(error)
                if is_non_destructive_ipc_error(&error)
                    || is_non_destructive_edit_session_error(&error) =>
            {
                tracing::warn!(
                    ?error,
                    "Operation failed without invalidating local composition; preserving it"
                );
                Ok(true)
            }
            Err(error) if is_edit_session_error(&error) => {
                tracing::warn!(
                    ?error,
                    "Edit-session callback failed after possible document mutation; preserving composition for recovery"
                );
                Ok(true)
            }
            Err(error) => {
                tracing::error!("handle_key failed: {error:?}");
                self.recover_after_key_error();
                Ok(false)
            }
        }
    }

    #[tracing::instrument]
    pub fn handle_key_up(
        &self,
        context: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<bool> {
        let _dispatch = self.native_dispatch_guard()?;
        let input_trace = client_performance_log_enabled().then(ClientInputTraceGuard::begin);
        let total_start = input_trace.as_ref().map(|_| Instant::now());
        let result: Result<bool> = (|| {
            self.cleanup_observed_disabled_context()?;
            if let Some(context) = context {
                self.borrow_mut()?.context = Some(context.clone());
                let disabled = keyboard_disabled_from_context(context);
                self.set_keyboard_disabled_state(disabled)?;
                if disabled {
                    self.cancel_composition_for_disabled_context();
                    return Ok(false);
                }
            } else {
                self.set_keyboard_disabled_state(true)?;
                return Ok(false);
            };

            if let Some((actions, transition)) =
                self.process_key_up(context, wparam, lparam, KeyEventPhase::Handle)?
            {
                if actions.is_empty() {
                    self.flush_deferred_user_actions()?;
                } else {
                    self.handle_action(&actions, transition)?;
                }
                return Ok(true);
            }

            Ok(false)
        })();

        if let (Some(input_trace), Some(total_start)) = (input_trace.as_ref(), total_start) {
            let request_id = input_trace.request_id();
            let details = match &result {
                Ok(handled) => format!(
                    "status=success;handled={handled};wparam={};lparam={}",
                    wparam.0, lparam.0
                ),
                Err(error) => format!(
                    "status=error;wparam={};lparam={};error={error:?}",
                    wparam.0, lparam.0
                ),
            };
            Self::log_client_performance(
                request_id,
                "handle_key_up",
                "total",
                total_start.elapsed(),
                details,
            );
        }

        match result {
            Ok(handled) => Ok(handled),
            Err(error)
                if is_non_destructive_ipc_error(&error)
                    || is_non_destructive_edit_session_error(&error) =>
            {
                tracing::warn!(
                    ?error,
                    "Key-up operation failed without invalidating local composition; preserving it"
                );
                Ok(true)
            }
            Err(error) if is_edit_session_error(&error) => {
                tracing::warn!(
                    ?error,
                    "Key-up edit-session callback failed after possible mutation; preserving composition for recovery"
                );
                Ok(true)
            }
            Err(error) => {
                tracing::error!("handle_key_up failed: {error:?}");
                self.recover_after_key_error();
                Ok(false)
            }
        }
    }

    #[tracing::instrument]
    pub fn handle_preserved_eisu_shortcut(&self, context: Option<&ITfContext>) -> Result<bool> {
        let _dispatch = self.native_dispatch_guard()?;
        let result: Result<bool> = (|| {
            self.cleanup_observed_disabled_context()?;
            let Some(context) = context else {
                self.set_keyboard_disabled_state(true)?;
                return Ok(false);
            };

            self.borrow_mut()?.context = Some(context.clone());

            let keyboard_disabled = keyboard_disabled_from_context(context);
            self.set_keyboard_disabled_state(keyboard_disabled)?;
            if keyboard_disabled {
                self.cancel_composition_for_disabled_context();
                return Ok(false);
            }

            let shift_key_state = self.shift_key_state();
            let is_ctrl_pressed = Self::is_ctrl_pressed();
            let is_alt_pressed = Self::is_alt_pressed();
            let keyboard_layout = Self::current_caps_lock_keyboard_layout();
            if !Self::is_eisu_shortcut(
                VK_CAPITAL_KEY_CODE,
                LPARAM(0),
                shift_key_state.for_eisu_shortcut(),
                is_ctrl_pressed,
                is_alt_pressed,
                keyboard_layout,
            ) {
                return Ok(false);
            }

            let config_snapshot = IMEState::app_config_snapshot()?;
            let app_config = config_snapshot.app_config();
            if !app_config.shortcuts.eisu_toggle {
                return Ok(false);
            }

            #[allow(clippy::let_and_return)]
            let (composition, mode) = {
                let text_service = self.borrow()?;
                let composition = text_service.borrow_composition()?.clone();
                let mode = IMEState::input_mode()?;
                (composition, mode)
            };

            let deferred = DeferredUserAction {
                action: UserAction::ToggleInputMode,
                is_shift_pressed: shift_key_state.for_regular_key(),
                is_shift_key: false,
                shift_alphabet_shortcut: false,
            };
            if self.native_replay_pending()?
                || !composition.deferred_actions.is_empty()
                || !composition.deferred_inputs.is_empty()
            {
                if !self.enqueue_deferred_user_action(
                    &composition,
                    deferred,
                    &config_snapshot,
                    false,
                )? {
                    return Ok(false);
                }
                self.flush_deferred_user_actions()?;
                return Ok(true);
            }

            let Some((transition, actions)) = Self::plan_deferred_user_action(
                &composition,
                &deferred,
                &mode,
                app_config,
                config_snapshot.romaji_lookup(),
            ) else {
                return Ok(false);
            };

            if !Self::ensure_ipc_service_for_key_event("handle_preserved_eisu_shortcut") {
                return Ok(false);
            }

            self.handle_action_with_config_snapshot(&actions, transition, config_snapshot)?;
            Ok(true)
        })();

        match result {
            Ok(handled) => Ok(handled),
            Err(error)
                if is_non_destructive_ipc_error(&error)
                    || is_non_destructive_edit_session_error(&error) =>
            {
                tracing::warn!(
                    ?error,
                    "Shortcut operation failed without invalidating local composition; preserving it"
                );
                Ok(true)
            }
            Err(error) if is_edit_session_error(&error) => {
                tracing::warn!(
                    ?error,
                    "Shortcut edit-session callback failed after possible mutation; preserving composition for recovery"
                );
                Ok(true)
            }
            Err(error) => {
                tracing::error!("handle_preserved_eisu_shortcut failed: {error:?}");
                self.recover_after_key_error();
                Ok(false)
            }
        }
    }

    fn recover_after_key_error(&self) {
        self.cancel_composition_for_disabled_context();
    }

    pub(super) fn handle_external_composition_terminated(
        &self,
        terminated: Option<&ITfComposition>,
    ) {
        self.cancel_jev_conversion();
        let is_current = self
            .borrow()
            .ok()
            .and_then(|text_service| {
                text_service
                    .borrow_composition()
                    .ok()
                    .and_then(|composition| composition.tip_composition.clone())
            })
            .zip(terminated.cloned())
            .is_some_and(|(current, terminated)| has_same_com_identity(&current, &terminated));
        if !is_current {
            tracing::debug!("Ignore termination callback for a stale TSF composition");
            return;
        }
        self.cancel_native_replay();

        if let Ok(mut text_service) = self.borrow_mut() {
            text_service.invalidate_mode_switch_requests();
            if let Ok(mut composition) = text_service.borrow_mut_composition() {
                *composition = Composition::default();
            }
        }

        if let Ok(Some(mut ipc_service)) = IMEState::ipc_service() {
            ipc_service.discard_input_ledger();
            if let Ok(delivery) =
                ipc_service.update_candidate_window(Some(false), None, Some(&[]), Some(0), None)
            {
                self.remember_candidate_window_visibility_if_sent(delivery, Some(false));
            }
            let _ = ipc_service.clear_text();
            let _ = IMEState::set_ipc_service(ipc_service);
        }
    }

    pub(crate) fn cleanup_observed_disabled_context(&self) -> Result<()> {
        let observed = {
            let mut text_service = self.borrow_mut()?;
            std::mem::take(&mut text_service.disabled_context_observed)
        };
        if observed {
            self.cancel_composition_for_disabled_context();
        }
        Ok(())
    }

    fn cancel_composition_for_disabled_context(&self) {
        self.cancel_native_replay();
        if let Ok(mut service) = self.borrow_mut() {
            service.invalidate_mode_switch_requests();
        }
        let reconversion_original = self.borrow().ok().and_then(|text_service| {
            text_service
                .borrow_composition()
                .ok()
                .and_then(|composition| composition.reconversion_original.clone())
        });
        if let Some(original) = reconversion_original {
            let _ = self.set_text(&original, "");
            let _ = self.end_composition();
        } else {
            let _ = self.abort_composition();
        }

        if let Ok(text_service) = self.borrow() {
            if let Ok(mut composition) = text_service.borrow_mut_composition() {
                *composition = Composition::default();
            }
        }

        let ipc_service = IMEState::ipc_service().ok().flatten();

        if let Some(mut ipc_service) = ipc_service {
            if let Ok(delivery) =
                ipc_service.update_candidate_window(Some(false), None, Some(&[]), Some(0), None)
            {
                self.remember_candidate_window_visibility_if_sent(delivery, Some(false));
            }
            let _ = ipc_service.clear_text();

            let _ = IMEState::set_ipc_service(ipc_service);
        }
    }

    pub(crate) fn end_composition_for_tsf_event(&self) {
        self.cancel_native_replay();
        self.cancel_jev_conversion();
        // Collect queued learning while the candidate IDs and owner are still
        // valid. Focus loss may terminate a deferred terminal action.
        let mut pending_learning_commits = Vec::new();
        if !IMEState::keyboard_disabled().unwrap_or(true)
            && !self.current_context_has_sensitive_input_scope()
        {
            if let Ok(text_service) = self.borrow() {
                if let Ok(composition) = text_service.borrow_composition() {
                    for deferred in &composition.deferred_actions {
                        if let ClientAction::CommitLearning {
                            scope,
                            kind,
                            was_temporary_latin,
                        } = &deferred.action
                        {
                            pending_learning_commits.extend(
                                Self::collect_learning_candidate_ids(
                                    *scope,
                                    composition.selection_index,
                                    &composition.candidates,
                                    &composition.clause_snapshots,
                                    &composition.future_clause_snapshots,
                                    *was_temporary_latin,
                                )
                                .into_iter()
                                .map(|candidate_id| {
                                    PendingLearningCommit {
                                        candidate_id,
                                        kind: *kind,
                                    }
                                }),
                            );
                        }
                    }
                }
            }
        }
        let mut ipc_service = IMEState::ipc_service().ok().flatten();
        let mut server_cleared = false;
        if !pending_learning_commits.is_empty() {
            if let Some(ipc_service) = ipc_service.as_mut() {
                server_cleared = Self::flush_pending_learning_commits_and_clear_text(
                    ipc_service,
                    &mut pending_learning_commits,
                )
                .is_ok();
            }
        }
        self.end_composition_async_best_effort();

        if let Ok(mut text_service) = self.borrow_mut() {
            text_service.invalidate_mode_switch_requests();
            if let Ok(mut composition) = text_service.borrow_mut_composition() {
                *composition = Composition::default();
            }
        }

        if let Some(mut ipc_service) = ipc_service {
            ipc_service.discard_input_ledger();
            if let Ok(delivery) =
                ipc_service.update_candidate_window(Some(false), None, Some(&[]), Some(0), None)
            {
                self.remember_candidate_window_visibility_if_sent(delivery, Some(false));
            }
            if !server_cleared {
                let _ = ipc_service.clear_text();
            }
            let _ = IMEState::set_ipc_service(ipc_service);
        }
    }

    fn complete_input_mode_switch_best_effort(
        &self,
        generation: u64,
        mode: InputMode,
        position: Option<shared::proto::WindowPosition>,
    ) {
        let Ok(mut text_service) = self.borrow_mut() else {
            tracing::warn!("Failed to complete deferred input mode switch due to borrow conflict");
            return;
        };
        if !text_service.clear_pending_mode_switch(generation) {
            tracing::debug!("Skip superseded deferred input mode switch");
            return;
        }
        text_service.candidate_window_sync_state.invalidate();
        if let Ok(mut composition) = text_service.borrow_mut_composition() {
            *composition = Composition::default();
        }
        drop(text_service);

        if let Err(error) = IMEState::set_input_mode(mode.clone()) {
            tracing::warn!(?error, "Failed to apply deferred input mode switch");
        }
        if let Err(error) = self.update_lang_bar() {
            tracing::warn!(?error, "Failed to update language bar after mode switch");
        }

        let mode_label = match mode {
            InputMode::Latin => "A",
            InputMode::Kana => "あ",
        };
        if let Ok(Some(mut ipc_service)) = IMEState::ipc_service() {
            if let Err(error) = ipc_service.update_candidate_window_with_reading(
                None,
                position,
                None,
                None,
                Some(mode_label),
                Some(""),
                Some(false),
                None,
            ) {
                tracing::warn!(?error, "Failed to update candidate UI after mode switch");
            }
            ipc_service.discard_input_ledger();
            if let Err(error) = ipc_service.clear_text() {
                tracing::warn!(?error, "Failed to clear server text after mode switch");
            }
            if let Err(error) = IMEState::set_ipc_service(ipc_service) {
                tracing::warn!(?error, "Failed to persist IPC state after mode switch");
            }
        }
    }

    fn is_current_mode_switch_request(
        &self,
        generation: u64,
        context: &ITfContext,
        tip_composition: &ITfComposition,
    ) -> bool {
        let Ok(text_service) = self.borrow() else {
            return false;
        };
        let context_matches = text_service
            .context
            .as_ref()
            .is_some_and(|current| has_same_com_identity(current, context));
        let composition_matches = text_service
            .borrow_composition()
            .ok()
            .and_then(|composition| composition.tip_composition.clone())
            .is_some_and(|current| has_same_com_identity(&current, tip_composition));
        mode_switch_request_is_current(
            generation,
            text_service.mode_switch_generation,
            context_matches,
            composition_matches,
        )
    }

    fn is_current_idle_mode_switch_request(&self, generation: u64, context: &ITfContext) -> bool {
        let Ok(text_service) = self.borrow() else {
            return false;
        };
        let context_matches = text_service
            .context
            .as_ref()
            .is_some_and(|current| has_same_com_identity(current, context));
        let composition_is_empty = text_service
            .borrow_composition()
            .is_ok_and(|composition| composition.tip_composition.is_none());
        idle_mode_switch_request_is_current(
            generation,
            text_service.mode_switch_generation,
            context_matches,
            composition_is_empty,
        )
    }

    pub(crate) fn request_input_mode_switch_after_composition(
        &self,
        mode: InputMode,
    ) -> Result<()> {
        self.cleanup_observed_disabled_context()?;
        let (this, context, tip_composition, generation) = {
            let mut text_service = self.borrow_mut()?;
            let tip_composition = text_service.borrow_composition()?.tip_composition.clone();
            let this = text_service.this::<ITfTextInputProcessor>()?;
            let context = text_service.context::<ITfContext>()?;
            let generation = text_service.begin_mode_switch(mode.clone());
            (this, context, tip_composition, generation)
        };

        let Some(tip_composition) = tip_composition else {
            let on_complete = Rc::new({
                let this = this.clone();
                let context = context.clone();
                let mode = mode.clone();
                move |position| {
                    let factory = unsafe { this.as_impl() };
                    if factory.is_current_idle_mode_switch_request(generation, &context) {
                        factory.complete_input_mode_switch_best_effort(
                            generation,
                            mode.clone(),
                            position,
                        );
                    } else {
                        tracing::debug!("Skip stale idle mode-switch completion");
                    }
                }
            });
            let on_terminal = Rc::new({
                let this = this.clone();
                move || {
                    let factory = unsafe { this.as_impl() };
                    if let Ok(mut text_service) = factory.borrow_mut() {
                        text_service.clear_pending_mode_switch(generation);
                    }
                }
            });
            if let Err(error) = self.request_caret_window_position_async(on_complete, on_terminal) {
                tracing::warn!(
                    ?error,
                    "Failed to queue caret lookup for language-bar mode switch"
                );
                let factory = unsafe { this.as_impl() };
                if factory.is_current_idle_mode_switch_request(generation, &context) {
                    factory.complete_input_mode_switch_best_effort(generation, mode, None);
                }
            }
            return Ok(());
        };
        let position = match self.candidate_window_position() {
            Ok(position) => position,
            Err(error) => {
                if let Ok(mut text_service) = self.borrow_mut() {
                    text_service.clear_pending_mode_switch(generation);
                }
                return Err(error);
            }
        };

        let is_current = Rc::new({
            let this = this.clone();
            let context = context.clone();
            let tip_composition = tip_composition.clone();
            move || {
                let factory = unsafe { this.as_impl() };
                factory.is_current_mode_switch_request(generation, &context, &tip_composition)
            }
        });
        let on_success = Rc::new({
            let this = this.clone();
            move || {
                let factory = unsafe { this.as_impl() };
                factory.complete_input_mode_switch_best_effort(generation, mode.clone(), position);
            }
        });
        let on_terminal = Rc::new(move || {
            let factory = unsafe { this.as_impl() };
            if let Ok(mut text_service) = factory.borrow_mut() {
                text_service.clear_pending_mode_switch(generation);
            }
        });
        let result = self.end_composition_async_on_success(is_current, on_success, on_terminal);
        if result.is_err() {
            if let Ok(mut text_service) = self.borrow_mut() {
                text_service.clear_pending_mode_switch(generation);
            }
        }
        result
    }

    pub(crate) fn request_language_bar_input_mode_toggle(&self, mode: InputMode) -> Result<()> {
        let _dispatch = self.native_dispatch_guard()?;
        self.cleanup_observed_disabled_context()?;
        let (composition, replaces_pending_mode_switch) = {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?.clone();
            let replaces_pending_mode_switch = text_service.pending_mode_switch().is_some();
            (composition, replaces_pending_mode_switch)
        };
        if !self.native_replay_pending()?
            && !language_bar_toggle_requires_deferred_replay(&composition)
        {
            return self.request_input_mode_switch_after_composition(mode);
        }

        // A pending asynchronous language-bar request must not overtake queued recovery input.
        // Preserve the absolute target computed from that pending request, and only invalidate
        // the request after the replacement has been queued successfully.
        let config_snapshot = IMEState::app_config_snapshot()?;
        let deferred = DeferredUserAction {
            action: language_bar_deferred_action(&mode, replaces_pending_mode_switch),
            is_shift_pressed: false,
            is_shift_key: false,
            shift_alphabet_shortcut: false,
        };
        if !self.enqueue_deferred_user_action(
            &composition,
            deferred,
            &config_snapshot,
            replaces_pending_mode_switch,
        )? {
            tracing::warn!("Failed to plan deferred language-bar input mode toggle");
            return Ok(());
        }
        self.flush_deferred_user_actions()
    }
}
