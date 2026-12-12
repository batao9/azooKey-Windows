use super::{
    CandidateSelection, CandidateWindowRequestScope, CompositionState, DeferredClientAction,
};
use crate::engine::client_action::ClientAction;
use crate::engine::ipc_service::current_input_trace_request_id;
use crate::engine::ipc_service::Candidates;
use crate::engine::ipc_service::IPCService;
use crate::engine::ipc_service::WindowRpcDelivery;
use crate::engine::window_state::CandidateWindowUpdate;
use crate::engine::window_state::CandidateWindowUpdateKind;
use crate::tsf::factory::TextServiceFactory;
use anyhow::Result;
use shared::AppConfig;
use shared::LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX;
use shared::LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN;
use std::time::Instant;

impl TextServiceFactory {
    #[inline]
    pub(super) fn select_candidate(
        candidates: &Candidates,
        desired_index: i32,
    ) -> Option<CandidateSelection> {
        if candidates.texts.is_empty() {
            return None;
        }

        let max_index = candidates.texts.len().saturating_sub(1);
        let index = desired_index.max(0) as usize;
        let index = index.min(max_index);

        Some(CandidateSelection {
            index: index as i32,
            text: candidates.texts.get(index).cloned().unwrap_or_default(),
            sub_text: candidates.sub_texts.get(index).cloned().unwrap_or_default(),
            hiragana: candidates.hiragana.clone(),
            corresponding_count: candidates
                .corresponding_count
                .get(index)
                .copied()
                .unwrap_or(0),
            candidate_id: candidates.candidate_ids.get(index).copied().unwrap_or(0),
        })
    }

    #[inline]
    pub(super) fn select_candidate_for_remove_text_transition(
        candidates: &Candidates,
        desired_index: i32,
        transition: &CompositionState,
    ) -> Option<CandidateSelection> {
        if *transition == CompositionState::None {
            None
        } else {
            Self::select_candidate(candidates, desired_index)
        }
    }

    #[inline]
    pub(super) fn followup_owns_terminal_end(
        actions: &[DeferredClientAction],
        action_index: usize,
    ) -> bool {
        actions.get(action_index + 1).is_some_and(|next| {
            next.transition == CompositionState::None
                && matches!(next.action, ClientAction::EndComposition)
        })
    }

    #[inline]
    pub(super) fn followup_owns_partial_commit_ui(
        actions: &[DeferredClientAction],
        action_index: usize,
    ) -> bool {
        let Some((commit, moves)) = actions
            .get(action_index..)
            .and_then(|tail| tail.split_last())
        else {
            return false;
        };
        !moves.is_empty()
            && matches!(commit.action, ClientAction::ShrinkText(_))
            && moves
                .iter()
                .all(|step| matches!(step.action, ClientAction::MoveClause(-1)))
    }

    #[inline]
    pub(super) fn preceding_action_sent_terminal_ui_cleanup(
        terminal_ui_cleanup_sent_at: Option<usize>,
        action_index: usize,
    ) -> bool {
        action_index.checked_sub(1) == terminal_ui_cleanup_sent_at
    }

    #[inline]
    pub(super) fn followup_owns_terminal_ui_cleanup(
        actions: &[DeferredClientAction],
        action_index: usize,
    ) -> bool {
        actions.get(action_index + 1).is_some_and(|next| {
            next.transition == CompositionState::None
                && matches!(next.action, ClientAction::CommitTextDirect(_))
        })
    }

    #[inline]
    pub(super) fn run_terminal_action_cleanup<T>(
        skip_ui_cleanup: bool,
        terminal_action: impl FnOnce() -> Result<()>,
        hide_candidate_window: impl FnOnce() -> Result<T>,
    ) -> Result<()> {
        let terminal_result = terminal_action();
        if !skip_ui_cleanup {
            if let Err(error) = hide_candidate_window() {
                tracing::warn!(
                    ?error,
                    "Failed to hide the candidate window after terminal composition cleanup"
                );
            }
        }

        // A terminal TSF edit is irreversible once it succeeds. UI cleanup remains
        // best-effort so a transient window RPC failure cannot replay the action
        // over the next composition.
        terminal_result
    }

    #[inline]
    pub(super) fn terminal_ui_cleanup_required_after_failure(
        requested_transition: &CompositionState,
        delegated_to_followup: bool,
    ) -> bool {
        *requested_transition == CompositionState::None || delegated_to_followup
    }

    #[inline]
    pub(super) fn select_navigation_candidate_for_current_preview(
        navigation_candidates: &Candidates,
        current_preview: &str,
        fixed_prefix: &str,
        selection_index: i32,
    ) -> Option<CandidateSelection> {
        let target_clause_preview = current_preview
            .strip_prefix(fixed_prefix)
            .unwrap_or(current_preview);

        if let Some(index) = (0..navigation_candidates.texts.len()).find(|index| {
            let text = navigation_candidates
                .texts
                .get(*index)
                .map(String::as_str)
                .unwrap_or_default();
            let sub_text = navigation_candidates
                .sub_texts
                .get(*index)
                .map(String::as_str)
                .unwrap_or_default();

            target_clause_preview.strip_prefix(text) == Some(sub_text)
        }) {
            return Self::select_candidate(navigation_candidates, index as i32);
        }

        if let Some(index) = navigation_candidates
            .texts
            .iter()
            .enumerate()
            .filter(|(_, text)| !text.is_empty() && target_clause_preview.starts_with(*text))
            .max_by_key(|(index, text)| {
                (
                    navigation_candidates
                        .corresponding_count
                        .get(*index)
                        .copied()
                        .unwrap_or(0),
                    text.len(),
                )
            })
            .map(|(index, _)| index)
        {
            return Self::select_candidate(navigation_candidates, index as i32);
        }

        Self::select_candidate(navigation_candidates, selection_index)
    }

    pub(crate) fn candidate_window_request_scope(&self) -> Result<CandidateWindowRequestScope> {
        let service = self.borrow()?;
        Ok(CandidateWindowRequestScope {
            composition_generation: service.mode_switch_generation,
            candidate_generation: service.candidate_window_sync_state.generation,
        })
    }

    pub(crate) fn candidate_window_request_is_current(
        &self,
        scope: CandidateWindowRequestScope,
    ) -> bool {
        self.borrow().is_ok_and(|service| {
            service.mode_switch_generation == scope.composition_generation
                && service.candidate_window_sync_state.generation == scope.candidate_generation
        })
    }

    pub(crate) fn remember_candidate_window_metadata(
        &self,
        visible: Option<bool>,
        position: Option<shared::proto::WindowPosition>,
        candidate_list_visible: Option<bool>,
    ) -> Result<()> {
        self.borrow_mut()?.candidate_window_sync_state.merge(
            visible,
            position,
            candidate_list_visible,
        );
        Ok(())
    }

    fn finish_candidate_window_request(
        &self,
        ipc: &IPCService,
        scope: CandidateWindowRequestScope,
        delivery: WindowRpcDelivery,
        visible: Option<bool>,
    ) -> Result<()> {
        if !self.candidate_window_request_is_current(scope) {
            return Ok(());
        }
        let mut service = self.borrow_mut()?;
        service
            .candidate_window_sync_state
            .acknowledge(scope.candidate_generation, delivery.candidate_revision());
        if delivery.was_sent() {
            service
                .candidate_window_visibility_state
                .apply_visibility_update(visible);
        }
        let state = service.candidate_window_sync_state;
        drop(service);
        if state.visible && state.candidate_list_visible && state.revision.is_some() {
            if let Err(error) = self.listen_for_candidate_clicks(ipc, scope) {
                tracing::debug!(?error, "Candidate click unavailable");
            }
        }
        Ok(())
    }

    fn listen_for_candidate_clicks(
        &self,
        ipc: &IPCService,
        scope: CandidateWindowRequestScope,
    ) -> Result<()> {
        use windows::core::AsImpl;
        self.ensure_native_replay()?;
        if !self.candidate_window_request_is_current(scope) {
            return Ok(());
        }
        let service = self.borrow()?;
        let Some(revision) = service.candidate_window_sync_state.revision else {
            return Ok(());
        };
        if let (Some(replay), Some(owner)) = (&service.native_replay, service.this.clone()) {
            replay.listen_for_clicks(ipc, revision, move |index| {
                let factory: &TextServiceFactory = unsafe { owner.as_impl() };
                if let Err(error) = factory.apply_candidate_click(scope, revision, index) {
                    tracing::debug!(?error, "Candidate click ignored");
                }
            });
        }
        Ok(())
    }

    fn apply_candidate_click(
        &self,
        scope: CandidateWindowRequestScope,
        revision: crate::engine::window_state::CandidateWindowRevision,
        index: i32,
    ) -> Result<()> {
        use crate::engine::{client_action::SetSelectionType, state::IMEState};
        if self.native_replay_pending()? || IMEState::keyboard_disabled().unwrap_or(true) {
            return Ok(());
        }
        let _dispatch = self.native_dispatch_guard()?;
        let manager = self.borrow()?.thread_mgr()?;
        if !unsafe { manager.IsThreadFocus()? }.as_bool() {
            return Ok(());
        }
        let focused = unsafe { manager.GetFocus()?.GetTop()? };
        if !self.candidate_window_request_is_current(scope) {
            return Ok(());
        }
        {
            let service = self.borrow()?;
            let state = service.candidate_window_sync_state;
            let composition = service.borrow_composition()?;
            if !state.visible
                || !state.candidate_list_visible
                || state.revision != Some(revision)
                || !service
                    .context
                    .as_ref()
                    .is_some_and(|ctx| crate::tsf::has_same_com_identity(ctx, &focused))
                || service.disabled_context_observed
                || composition.tip_composition.is_none()
                || !matches!(
                    composition.state,
                    CompositionState::Composing | CompositionState::Previewing
                )
                || index as usize >= composition.candidates.texts.len()
            {
                return Ok(());
            }
        }
        self.cancel_jev_conversion();
        if !self.candidate_window_request_is_current(scope) {
            return Ok(());
        }
        self.handle_action(
            &[ClientAction::SetSelection(SetSelectionType::Number(index))],
            CompositionState::Previewing,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_candidate_selection_ui(
        &self,
        preview: &str,
        suffix: &str,
        candidates: &Candidates,
        selection_index: i32,
        ipc_service: &mut IPCService,
        reading: Option<&str>,
        reading_vertical_adjustment: Option<i32>,
        replace_candidates: bool,
    ) -> Result<()> {
        if replace_candidates {
            self.borrow_mut()?.candidate_window_sync_state.invalidate();
        }
        let scope = self.candidate_window_request_scope()?;
        self.set_text(preview, suffix)?;
        if !self.candidate_window_request_is_current(scope) {
            return Ok(());
        }
        let revision = self.borrow()?.candidate_window_sync_state.revision;
        let (update, kind) = CandidateWindowUpdate::for_selection(
            &candidates.texts,
            selection_index,
            reading,
            reading_vertical_adjustment,
            revision,
            replace_candidates,
        );
        let delivery = ipc_service.update_candidate_window_scoped(
            update,
            kind,
            || self.candidate_window_request_is_current(scope),
            || {
                if !self.candidate_window_request_is_current(scope) {
                    return None;
                }
                let state = self.borrow().ok()?.candidate_window_sync_state;
                let position = if state.position.is_none() && state.visible {
                    self.candidate_window_position().ok().flatten()
                } else {
                    state.position
                };
                if !self.candidate_window_request_is_current(scope) {
                    return None;
                }
                let _ = self.remember_candidate_window_metadata(None, position, None);
                Some(
                    CandidateWindowUpdate {
                        visible: Some(state.visible),
                        position,
                        candidates: Some(&candidates.texts),
                        selected_index: Some(selection_index),
                        reading: Some(reading.unwrap_or("")),
                        candidate_list_visible: Some(state.candidate_list_visible),
                        reading_vertical_adjustment,
                        ..Default::default()
                    }
                    .to_request(),
                )
            },
        )?;
        self.finish_candidate_window_request(ipc_service, scope, delivery, None)
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_clause_action_ui(
        &self,
        preview: &str,
        suffix: &str,
        candidates: &Candidates,
        selection_index: i32,
        ipc_service: &mut IPCService,
        visible: Option<bool>,
        update_pos: bool,
        reading: Option<&str>,
        candidate_list_visible: Option<bool>,
        reading_vertical_adjustment: Option<i32>,
    ) -> Result<()> {
        self.set_text(preview, suffix)?;
        self.sync_candidate_window_update(
            ipc_service,
            candidates,
            selection_index,
            visible,
            update_pos,
            reading,
            candidate_list_visible,
            reading_vertical_adjustment,
        )?;
        Ok(())
    }

    #[inline]
    pub(super) fn live_conversion_reading<'a>(
        app_config: &AppConfig,
        candidates: &'a Candidates,
        transition: &CompositionState,
    ) -> Option<&'a str> {
        if app_config.general.show_live_conversion_reading
            && *transition != CompositionState::None
            && !candidates.hiragana.is_empty()
        {
            Some(candidates.hiragana.as_str())
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn live_conversion_reading_update<'a>(
        app_config: &AppConfig,
        candidates: &'a Candidates,
        transition: &CompositionState,
    ) -> Option<&'a str> {
        Self::live_conversion_reading(app_config, candidates, transition).or(Some(""))
    }

    #[inline]
    fn live_conversion_reading_vertical_adjustment(app_config: &AppConfig) -> i32 {
        app_config
            .general
            .live_conversion_reading_vertical_adjustment
            .clamp(
                LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
                LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
            )
    }

    #[inline]
    fn live_conversion_reading_vertical_adjustment_update(
        app_config: &AppConfig,
        reading: Option<&str>,
    ) -> Option<i32> {
        reading
            .is_some_and(|value| !value.is_empty())
            .then(|| Self::live_conversion_reading_vertical_adjustment(app_config))
    }

    #[inline]
    pub(super) fn live_conversion_reading_vertical_adjustment_for_update(
        app_config: &AppConfig,
        candidates: &Candidates,
        transition: &CompositionState,
    ) -> Option<i32> {
        Self::live_conversion_reading_vertical_adjustment_update(
            app_config,
            Self::live_conversion_reading(app_config, candidates, transition),
        )
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_candidate_window_update(
        &self,
        ipc_service: &mut IPCService,
        candidates: &Candidates,
        selection_index: i32,
        visible: Option<bool>,
        update_pos: bool,
        reading: Option<&str>,
        candidate_list_visible: Option<bool>,
        reading_vertical_adjustment: Option<i32>,
    ) -> Result<()> {
        self.borrow_mut()?.candidate_window_sync_state.invalidate();
        self.remember_candidate_window_metadata(visible, None, candidate_list_visible)?;
        let scope = self.candidate_window_request_scope()?;
        let reading = if visible == Some(false) && reading.is_none() {
            Some("")
        } else {
            reading
        };
        let trace_request_id = current_input_trace_request_id();
        let total_start = trace_request_id.map(|_| Instant::now());
        let result: Result<()> = (|| {
            let should_update_pos =
                self.should_update_candidate_window_position(update_pos, visible);
            let position = if should_update_pos {
                let position_start = trace_request_id.map(|_| Instant::now());
                let position = if visible == Some(true) {
                    self.candidate_window_position()?
                } else {
                    self.candidate_window_position_for_update()?
                };
                if let (Some(request_id), Some(position_start)) = (trace_request_id, position_start)
                {
                    Self::log_client_performance(
                        request_id,
                        "sync_candidate_window_update",
                        "candidate_window_position",
                        position_start.elapsed(),
                        format!(
                            "status=success;position_present={};candidate_count={}",
                            position.is_some(),
                            candidates.texts.len()
                        ),
                    );
                }
                position
            } else {
                if update_pos {
                    tracing::debug!(
                        "Skip candidate_window_position while candidate window is hidden"
                    );
                }
                None
            };
            if !self.candidate_window_request_is_current(scope) {
                return Ok(());
            }
            self.remember_candidate_window_metadata(None, position, None)?;
            let delivery = ipc_service.update_candidate_window_scoped(
                CandidateWindowUpdate {
                    visible,
                    position,
                    candidates: Some(&candidates.texts),
                    selected_index: Some(selection_index),
                    reading,
                    candidate_list_visible,
                    reading_vertical_adjustment,
                    ..Default::default()
                },
                CandidateWindowUpdateKind::Unconditional,
                || self.candidate_window_request_is_current(scope),
                || None,
            )?;
            self.finish_candidate_window_request(ipc_service, scope, delivery, visible)?;
            Ok(())
        })();

        if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
            let details = match &result {
                Ok(()) => format!(
                    "status=success;update_pos={update_pos};visible={visible:?};candidate_count={};selection_index={selection_index};reading_present={};candidate_list_visible={candidate_list_visible:?};reading_vertical_adjustment={reading_vertical_adjustment:?}",
                    candidates.texts.len(),
                    reading.is_some_and(|value| !value.is_empty())
                ),
                Err(error) => format!(
                    "status=error;update_pos={update_pos};visible={visible:?};candidate_count={};selection_index={selection_index};reading_present={};candidate_list_visible={candidate_list_visible:?};reading_vertical_adjustment={reading_vertical_adjustment:?};error={error:?}",
                    candidates.texts.len(),
                    reading.is_some_and(|value| !value.is_empty())
                ),
            };
            Self::log_client_performance(
                request_id,
                "sync_candidate_window_update",
                "total",
                total_start.elapsed(),
                details,
            );
        }

        result
    }

    #[inline]
    pub(super) fn hide_candidate_window_ui(
        &self,
        ipc_service: &mut IPCService,
    ) -> Result<WindowRpcDelivery> {
        self.borrow_mut()?.candidate_window_sync_state.invalidate();
        self.remember_candidate_window_metadata(Some(false), None, Some(false))?;
        let scope = self.candidate_window_request_scope()?;
        let delivery = ipc_service.update_candidate_window_scoped(
            CandidateWindowUpdate {
                visible: Some(false),
                candidates: Some(&[]),
                selected_index: Some(0),
                reading: Some(""),
                candidate_list_visible: Some(false),
                ..Default::default()
            },
            CandidateWindowUpdateKind::Unconditional,
            || self.candidate_window_request_is_current(scope),
            || None,
        )?;
        if self.candidate_window_request_is_current(scope) {
            self.remember_candidate_window_visibility_if_sent(delivery, Some(false));
        }
        Ok(delivery)
    }

    #[inline]
    fn should_update_candidate_window_position(
        &self,
        update_pos: bool,
        visible: Option<bool>,
    ) -> bool {
        match self.borrow() {
            Ok(text_service) => text_service
                .candidate_window_visibility_state
                .should_update_position(update_pos, visible),
            Err(error) => {
                tracing::warn!(
                    "Assume candidate window position should update after visibility state borrow failed: {error:?}"
                );
                update_pos && visible != Some(false)
            }
        }
    }

    #[inline]
    pub(super) fn delivered_candidate_window_visibility(
        delivery: WindowRpcDelivery,
        visible: Option<bool>,
    ) -> Option<bool> {
        delivery.was_sent().then_some(visible).flatten()
    }

    #[inline]
    pub(crate) fn remember_candidate_window_visibility_if_sent(
        &self,
        delivery: WindowRpcDelivery,
        visible: Option<bool>,
    ) {
        if !delivery.was_sent() {
            if let Ok(mut service) = self.borrow_mut() {
                service.candidate_window_sync_state.revision = None;
            }
        }
        self.remember_candidate_window_visibility(Self::delivered_candidate_window_visibility(
            delivery, visible,
        ));
    }

    #[inline]
    pub(crate) fn remember_candidate_window_visibility(&self, visible: Option<bool>) {
        if visible.is_none() {
            return;
        }

        match self.borrow_mut() {
            Ok(mut text_service) => {
                text_service
                    .candidate_window_visibility_state
                    .apply_visibility_update(visible);
            }
            Err(error) => {
                tracing::warn!("Failed to remember candidate window visibility state: {error:?}");
            }
        }
    }

    #[inline]
    pub(super) fn sync_candidate_window_after_text_update(
        &self,
        ipc_service: &mut IPCService,
        candidates: &Candidates,
        selection_index: i32,
        app_config: &AppConfig,
        transition: &CompositionState,
    ) -> Result<()> {
        if app_config.general.jev_conversion && *transition == CompositionState::Composing {
            self.hide_candidate_window_ui(ipc_service)?;
            return Ok(());
        }
        let reading = Self::live_conversion_reading(app_config, candidates, transition);
        let reading_update = reading.or(Some(""));
        let reading_vertical_adjustment =
            Self::live_conversion_reading_vertical_adjustment_update(app_config, reading);
        let candidate_list_visible = if *transition != CompositionState::None {
            Some(!app_config.general.show_candidate_window_after_space)
        } else {
            Some(false)
        };
        let visible = if *transition == CompositionState::None {
            Some(false)
        } else if !app_config.general.show_candidate_window_after_space || reading.is_some() {
            Some(true)
        } else {
            None
        };
        let update_pos = *transition != CompositionState::None;
        self.sync_candidate_window_update(
            ipc_service,
            candidates,
            selection_index,
            visible,
            update_pos,
            reading_update,
            candidate_list_visible,
            reading_vertical_adjustment,
        )
    }
}
