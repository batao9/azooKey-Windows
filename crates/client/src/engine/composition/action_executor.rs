use super::{
    deferred_action_suffix, requires_action_recovery, requires_server_resynchronization,
    ClauseNavigationReadyUiSync, ClauseSnapshot, Composition, CompositionState,
    ConsumedPrefixRestore, DeferredClientAction, FutureClauseSnapshot, PendingLearningCommit,
};
use crate::engine::{
    client_action::{ClientAction, LearningCommitKind, LearningCommitScope},
    input_mode::InputMode,
    ipc_service::{current_input_trace_request_id, Candidates, IPCService, InputLedgerSnapshot},
    romaji_lookup::RomajiLookup,
    state::{AppConfigSnapshot, IMEState},
    window_state::{CandidateWindowUpdate, CandidateWindowUpdateKind},
};
use crate::tsf::factory::TextServiceFactory;
use anyhow::{Context, Result};
use shared::AppConfig;
use std::{sync::Arc, time::Instant};

pub(super) enum ActionStep {
    Done,
    Continue,
}

pub(super) struct ActionExecState<'a> {
    pub(super) service: &'a TextServiceFactory,
    pub(super) app_config: &'a AppConfig,
    pub(super) romaji_lookup: &'a RomajiLookup,
    pub(super) mode: InputMode,
    pub(super) initial_has_tip_composition: bool,
    pub(super) initial_state: CompositionState,
    pub(super) initial_temporary_latin: bool,
    pub(super) actions: &'a [DeferredClientAction],
    pub(super) learning_blocked: bool,
    pub(super) preview: String,
    pub(super) suffix: String,
    pub(super) raw_input: String,
    pub(super) raw_hiragana: String,
    pub(super) fixed_prefix: String,
    pub(super) corresponding_count: i32,
    pub(super) candidates: Candidates,
    pub(super) clause_snapshots: Vec<ClauseSnapshot>,
    pub(super) future_clause_snapshots: Vec<FutureClauseSnapshot>,
    pub(super) current_clause_is_split_derived: bool,
    pub(super) current_clause_is_direct_split_remainder: bool,
    pub(super) current_clause_is_pending_remainder: bool,
    pub(super) current_clause_has_split_left_neighbor: bool,
    pub(super) current_clause_right_boundary_displacement: i32,
    pub(super) current_clause_right_boundary_origin: Option<Arc<FutureClauseSnapshot>>,
    pub(super) current_clause_split_group_id: Option<u64>,
    pub(super) current_clause_consumed_prefix_restore: Option<ConsumedPrefixRestore>,
    pub(super) current_clause_remainder_origin: Option<Arc<str>>,
    pub(super) next_split_group_id: u64,
    pub(super) selection_index: i32,
    pub(super) temporary_latin: bool,
    pub(super) temporary_latin_shift_pending: bool,
    pub(super) reconversion_original: Option<String>,
    pub(super) ipc_service: IPCService,
    pub(super) transition: CompositionState,
    pub(super) deferred_clause_navigation_ready_ui_sync: Option<ClauseNavigationReadyUiSync>,
    pub(super) pending_learning_commits: Vec<PendingLearningCommit>,
    pub(super) terminal_ui_cleanup_sent_at: Option<usize>,
    pub(super) failed_action_index: &'a mut usize,
    pub(super) failed_ledger_snapshot: &'a mut Option<InputLedgerSnapshot>,
    pub(super) terminal_ui_cleanup_delegated_to_followup: &'a mut bool,
    pub(super) start_jev: &'a mut bool,
}

impl<'a> ActionExecState<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        service: &'a TextServiceFactory,
        composition: Composition,
        mode: InputMode,
        app_config: &'a AppConfig,
        romaji_lookup: &'a RomajiLookup,
        actions: &'a [DeferredClientAction],
        ipc_service: IPCService,
        transition: CompositionState,
        failed_action_index: &'a mut usize,
        failed_ledger_snapshot: &'a mut Option<InputLedgerSnapshot>,
        terminal_ui_cleanup_delegated_to_followup: &'a mut bool,
        start_jev: &'a mut bool,
    ) -> Self {
        let has_learning_action = actions
            .iter()
            .any(|deferred| matches!(deferred.action, ClientAction::CommitLearning { .. }));
        let learning_blocked = has_learning_action
            && (IMEState::keyboard_disabled().unwrap_or(true)
                || service.current_context_has_sensitive_input_scope());
        Self {
            service,
            app_config,
            romaji_lookup,
            mode,
            initial_has_tip_composition: composition.tip_composition.is_some(),
            initial_state: composition.state,
            initial_temporary_latin: composition.temporary_latin,
            actions,
            learning_blocked,
            preview: composition.preview,
            suffix: composition.suffix,
            raw_input: composition.raw_input,
            raw_hiragana: composition.raw_hiragana,
            fixed_prefix: composition.fixed_prefix,
            corresponding_count: composition.corresponding_count,
            candidates: composition.candidates,
            clause_snapshots: composition.clause_snapshots,
            future_clause_snapshots: composition.future_clause_snapshots,
            current_clause_is_split_derived: composition.current_clause_is_split_derived,
            current_clause_is_direct_split_remainder: composition
                .current_clause_is_direct_split_remainder,
            current_clause_is_pending_remainder: composition.current_clause_is_pending_remainder,
            current_clause_has_split_left_neighbor: composition
                .current_clause_has_split_left_neighbor,
            current_clause_right_boundary_displacement: composition
                .current_clause_right_boundary_displacement,
            current_clause_right_boundary_origin: composition.current_clause_right_boundary_origin,
            current_clause_split_group_id: composition.current_clause_split_group_id,
            current_clause_consumed_prefix_restore: composition
                .current_clause_consumed_prefix_restore,
            current_clause_remainder_origin: composition.current_clause_remainder_origin,
            next_split_group_id: composition.next_split_group_id,
            selection_index: composition.selection_index,
            temporary_latin: composition.temporary_latin,
            temporary_latin_shift_pending: composition.temporary_latin_shift_pending,
            reconversion_original: composition.reconversion_original,
            ipc_service,
            transition,
            deferred_clause_navigation_ready_ui_sync: None,
            pending_learning_commits: Vec::new(),
            terminal_ui_cleanup_sent_at: None,
            failed_action_index,
            failed_ledger_snapshot,
            terminal_ui_cleanup_delegated_to_followup,
            start_jev,
        }
    }

    pub(super) fn clear_clause_tracking(&mut self) {
        self.clause_snapshots.clear();
        self.future_clause_snapshots.clear();
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        self.next_split_group_id = 0;
    }

    pub(super) fn render_local_text(&mut self) -> Result<()> {
        if self.app_config.general.jev_conversion
            && self.transition == CompositionState::Composing
            && !self.temporary_latin
            && self.reconversion_original.is_none()
            && self.fixed_prefix.is_empty()
            && self.clause_snapshots.is_empty()
            && self.future_clause_snapshots.is_empty()
        {
            // The suffix is already canonical server output. Preserve its
            // boundary and the raw consumed count when rendering kana.
            if let Some(kana_prefix) = self.candidates.hiragana.strip_suffix(&self.suffix) {
                self.preview = kana_prefix.to_owned();
                self.raw_hiragana = self.candidates.hiragana.clone();
            }
        }
        self.service.set_text(&self.preview, &self.suffix)?;
        Ok(())
    }

    pub(super) fn persist_local_state(&self) -> Result<()> {
        let text_service = self.service.borrow()?;
        let mut persisted = text_service.borrow_mut_composition()?;
        persisted.preview = self.preview.clone();
        persisted.state = self.transition.clone();
        persisted.selection_index = self.selection_index;
        persisted.raw_input = self.raw_input.clone();
        persisted.raw_hiragana = self.raw_hiragana.clone();
        persisted.fixed_prefix = self.fixed_prefix.clone();
        persisted.candidates = self.candidates.clone();
        persisted.clause_snapshots = self.clause_snapshots.clone();
        persisted.future_clause_snapshots = self.future_clause_snapshots.clone();
        persisted.current_clause_is_split_derived = self.current_clause_is_split_derived;
        persisted.current_clause_is_direct_split_remainder =
            self.current_clause_is_direct_split_remainder;
        persisted.current_clause_is_pending_remainder = self.current_clause_is_pending_remainder;
        persisted.current_clause_has_split_left_neighbor =
            self.current_clause_has_split_left_neighbor;
        persisted.current_clause_right_boundary_displacement =
            self.current_clause_right_boundary_displacement;
        persisted.current_clause_right_boundary_origin =
            self.current_clause_right_boundary_origin.clone();
        persisted.current_clause_split_group_id = self.current_clause_split_group_id;
        persisted.current_clause_consumed_prefix_restore =
            self.current_clause_consumed_prefix_restore.clone();
        persisted.current_clause_remainder_origin = self.current_clause_remainder_origin.clone();
        persisted.next_split_group_id = self.next_split_group_id;
        persisted.suffix = self.suffix.clone();
        persisted.corresponding_count = self.corresponding_count;
        persisted.temporary_latin = self.temporary_latin;
        persisted.temporary_latin_shift_pending = self.temporary_latin_shift_pending;
        persisted.reconversion_original = self.reconversion_original.clone();
        Ok(())
    }

    fn persist_local_state_move(
        self,
        deferred_actions: Vec<DeferredClientAction>,
    ) -> Result<IPCService> {
        let text_service = self.service.borrow()?;
        let mut persisted = text_service.borrow_mut_composition()?;
        persisted.preview = self.preview;
        persisted.state = self.transition;
        persisted.selection_index = self.selection_index;
        persisted.raw_input = self.raw_input;
        persisted.raw_hiragana = self.raw_hiragana;
        persisted.fixed_prefix = self.fixed_prefix;
        persisted.candidates = self.candidates;
        persisted.clause_snapshots = self.clause_snapshots;
        persisted.future_clause_snapshots = self.future_clause_snapshots;
        persisted.current_clause_is_split_derived = self.current_clause_is_split_derived;
        persisted.current_clause_is_direct_split_remainder =
            self.current_clause_is_direct_split_remainder;
        persisted.current_clause_is_pending_remainder = self.current_clause_is_pending_remainder;
        persisted.current_clause_has_split_left_neighbor =
            self.current_clause_has_split_left_neighbor;
        persisted.current_clause_right_boundary_displacement =
            self.current_clause_right_boundary_displacement;
        persisted.current_clause_right_boundary_origin = self.current_clause_right_boundary_origin;
        persisted.current_clause_split_group_id = self.current_clause_split_group_id;
        persisted.current_clause_consumed_prefix_restore =
            self.current_clause_consumed_prefix_restore;
        persisted.current_clause_remainder_origin = self.current_clause_remainder_origin;
        persisted.next_split_group_id = self.next_split_group_id;
        persisted.suffix = self.suffix;
        persisted.corresponding_count = self.corresponding_count;
        persisted.temporary_latin = self.temporary_latin;
        persisted.temporary_latin_shift_pending = self.temporary_latin_shift_pending;
        persisted.reconversion_original = self.reconversion_original;
        persisted.deferred_actions = deferred_actions;
        Ok(self.ipc_service)
    }

    pub(super) fn reset_after_empty_server_composition(&mut self, reason: &str) -> Result<()> {
        tracing::warn!(
            reason = reason,
            "Reset stale client composition after server returned empty composition"
        );

        self.transition = CompositionState::None;
        self.selection_index = 0;
        self.corresponding_count = 0;
        self.temporary_latin = false;
        self.temporary_latin_shift_pending = false;
        self.preview.clear();
        self.suffix.clear();
        self.raw_input.clear();
        self.raw_hiragana.clear();
        self.fixed_prefix.clear();
        self.candidates = Candidates::default();
        self.clear_clause_tracking();

        // Clear the UI before the fallible TSF edit. Otherwise a temporary
        // edit-session failure can leave stale ruby and candidates visible
        // after the document text has already disappeared.
        self.service
            .hide_candidate_window_ui(&mut self.ipc_service)?;
        if let Some(original) = self.reconversion_original.take() {
            self.service.set_text(&original, "")?;
            self.service.end_composition()?;
        } else {
            self.service.discard_composition_text()?;
        }
        self.ipc_service.clear_text()?;
        Ok(())
    }

    pub(super) fn reset_stale_composition_before_fresh_append(
        &mut self,
        reason: &str,
    ) -> Result<()> {
        tracing::warn!(
            reason = reason,
            "Reset stale client composition before applying fresh append"
        );

        self.transition = CompositionState::Composing;
        self.corresponding_count = 0;
        self.temporary_latin = false;
        self.temporary_latin_shift_pending = false;
        self.preview.clear();
        self.suffix.clear();
        self.raw_input.clear();
        self.raw_hiragana.clear();
        self.fixed_prefix.clear();
        self.clear_clause_tracking();

        if let Some(original) = self.reconversion_original.take() {
            self.service.set_text(&original, "")?;
            self.service.end_composition()?;
        } else {
            self.service.discard_composition_text()?;
        }
        self.service.start_composition()?;
        Ok(())
    }

    fn recover_pending_ipc(&mut self) -> Result<()> {
        if !self.ipc_service.recovery_pending() {
            return Ok(());
        }
        self.ipc_service.ensure_server_restart_requested();
        if !self.ipc_service.recovery_restart_ready() {
            return Err(self.ipc_service.recovery_pending_error());
        }

        let recovered = self
            .ipc_service
            .recover_composition_if_needed(&self.raw_input, &self.raw_hiragana)?
            .context("IPC recovery unexpectedly produced no composition")?;
        tracing::warn!(
            raw_input_len = self.raw_input.chars().count(),
            "Rebuilt server composition after IPC deadline"
        );
        self.candidates = recovered.candidates;
        if let Some(canonical) = &self.candidates.canonical_raw_input {
            self.raw_input.clone_from(canonical);
        }
        self.clear_clause_tracking();
        self.selection_index = 0;
        if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            let first_action = self.actions.first().map(|entry| &entry.action);
            TextServiceFactory::refresh_recovered_display_before_actions(first_action, || {
                self.corresponding_count = selected.corresponding_count;
                self.preview = TextServiceFactory::merge_preview_with_prefix(
                    &self.fixed_prefix,
                    &selected.text,
                );
                self.suffix = selected.sub_text.clone();
                self.raw_hiragana = selected.hiragana;
                if self.initial_has_tip_composition {
                    self.render_local_text()?;
                    self.service.sync_candidate_window_after_text_update(
                        &mut self.ipc_service,
                        &self.candidates,
                        self.selection_index,
                        self.app_config,
                        &self.transition,
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn exec_start_composition(&mut self) -> Result<ActionStep> {
        // start_composition closes any stale TIP handle and then starts a
        // fresh composition. Merely seeing a handle is not sufficient: a
        // previous terminal edit may have emptied its range before failing.
        self.service.start_composition()?;
        if self.app_config.general.show_candidate_window_after_space {
            let delivery =
                self.ipc_service
                    .update_candidate_window(Some(false), None, None, None, None)?;
            self.service
                .remember_candidate_window_visibility_if_sent(delivery, Some(false));
        }

        Ok(ActionStep::Done)
    }

    fn exec_show_candidate_window(&mut self) -> Result<ActionStep> {
        let scope = self.service.candidate_window_request_scope()?;
        let position = self.service.candidate_window_position()?;
        if !self.service.candidate_window_request_is_current(scope) {
            return Ok(ActionStep::Continue);
        }
        self.service
            .remember_candidate_window_metadata(Some(true), position, Some(true))?;
        let service = self.service;
        let delivery = self.ipc_service.update_candidate_window_scoped(
            CandidateWindowUpdate {
                visible: Some(true),
                position,
                reading: TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                candidate_list_visible: Some(true),
                reading_vertical_adjustment:
                    TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                        self.app_config,
                        &self.candidates,
                        &self.transition,
                    ),
                ..Default::default()
            },
            CandidateWindowUpdateKind::Unconditional,
            || service.candidate_window_request_is_current(scope),
            || None,
        )?;
        if self.service.candidate_window_request_is_current(scope) {
            self.service
                .remember_candidate_window_visibility_if_sent(delivery, Some(true));
        }

        Ok(ActionStep::Done)
    }

    fn exec_commit_learning(
        &mut self,
        scope: &LearningCommitScope,
        kind: &LearningCommitKind,
        was_temporary_latin: &bool,
    ) -> Result<ActionStep> {
        if self.learning_blocked
            || (self.app_config.general.jev_conversion
                && self.initial_state == CompositionState::Composing
                && !self.initial_temporary_latin)
        {
            tracing::debug!(
                ?scope,
                ?kind,
                "Skip conversion learning in disabled or sensitive context"
            );
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        self.pending_learning_commits.extend(
            TextServiceFactory::collect_learning_candidate_ids(
                *scope,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
                *was_temporary_latin,
            )
            .into_iter()
            .map(|candidate_id| PendingLearningCommit {
                candidate_id,
                kind: *kind,
            }),
        );

        Ok(ActionStep::Done)
    }

    fn exec_end_composition(&mut self, action_index: usize) -> Result<ActionStep> {
        self.service
            .borrow()?
            .borrow_mut_composition()?
            .deferred_actions = deferred_action_suffix(self.actions, action_index);
        // EndComposition can reenter focus-loss callbacks, which
        // release the owner. Learn before requesting that TSF edit.
        TextServiceFactory::flush_pending_learning_commits(
            &mut self.ipc_service,
            &mut self.pending_learning_commits,
        );
        // Let TSF commit the document before waiting for the synchronous UI
        // RPC. UI cleanup is still attempted after a TSF error, and terminal
        // RemoveText can own the cleanup before its fallible final edit. A
        // following standalone direct commit owns cleanup after its own TSF
        // composition, so the logical terminal operation is reconciled once.
        let followup_owns_ui_cleanup =
            TextServiceFactory::followup_owns_terminal_ui_cleanup(self.actions, action_index);
        *self.terminal_ui_cleanup_delegated_to_followup = followup_owns_ui_cleanup;
        let skip_ui_cleanup = TextServiceFactory::preceding_action_sent_terminal_ui_cleanup(
            self.terminal_ui_cleanup_sent_at,
            action_index,
        ) || followup_owns_ui_cleanup;
        let service = self.service;
        let ipc_service = &mut self.ipc_service;
        TextServiceFactory::run_terminal_action_cleanup(
            skip_ui_cleanup,
            || service.end_composition(),
            || service.hide_candidate_window_ui(ipc_service),
        )?;
        self.selection_index = 0;
        self.corresponding_count = 0;
        self.temporary_latin = false;
        self.temporary_latin_shift_pending = false;
        self.reconversion_original = None;
        self.preview.clear();
        self.suffix.clear();
        self.raw_input.clear();
        self.raw_hiragana.clear();
        self.fixed_prefix.clear();
        self.candidates = Candidates::default();
        self.clause_snapshots.clear();
        self.future_clause_snapshots.clear();
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        self.next_split_group_id = 0;
        self.ipc_service.clear_text()?;

        Ok(ActionStep::Done)
    }

    fn exec_set_ime_mode(&mut self, requested_mode: &InputMode) -> Result<ActionStep> {
        let composition_active = self
            .service
            .borrow()?
            .borrow_composition()?
            .tip_composition
            .is_some();
        let position = if composition_active {
            let position = self.service.candidate_window_position()?;
            self.service.end_composition()?;
            position
        } else {
            self.service.caret_window_position()?
        };

        IMEState::set_input_mode(requested_mode.clone())?;

        // update the language bar
        self.service.update_lang_bar()?;

        let mode = match requested_mode {
            InputMode::Latin => "A",
            InputMode::Kana => "あ",
        };

        self.ipc_service.update_candidate_window_with_reading(
            None,
            position,
            None,
            None,
            Some(mode),
            Some(""),
            Some(false),
            None,
        )?;

        self.selection_index = 0;
        self.corresponding_count = 0;
        self.temporary_latin = false;
        self.temporary_latin_shift_pending = false;
        self.preview.clear();
        self.suffix.clear();
        self.raw_input.clear();
        self.raw_hiragana.clear();
        self.fixed_prefix.clear();
        self.clause_snapshots.clear();
        self.future_clause_snapshots.clear();
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        self.next_split_group_id = 0;
        self.ipc_service.clear_text()?;

        Ok(ActionStep::Done)
    }

    fn dispatch_action(
        &mut self,
        action_index: usize,
        action: &ClientAction,
    ) -> Result<ActionStep> {
        match action {
            // Start only after all local state has been persisted below.
            ClientAction::StartJevConversion => {
                *self.start_jev = true;
                Ok(ActionStep::Done)
            }
            ClientAction::StartComposition => self.exec_start_composition(),
            ClientAction::ShowCandidateWindow => self.exec_show_candidate_window(),
            ClientAction::CommitLearning {
                scope,
                kind,
                was_temporary_latin,
            } => self.exec_commit_learning(scope, kind, was_temporary_latin),
            ClientAction::EndComposition => self.exec_end_composition(action_index),
            ClientAction::CommitPreviewAndAppend {
                committed,
                text,
                kind,
                temporary_latin,
            } => self.exec_commit_preview_and_append(
                action_index,
                committed,
                text,
                kind,
                temporary_latin,
            ),
            ClientAction::AppendText(text) => self.exec_append_text(text),
            ClientAction::AppendTextRaw(text) => self.exec_append_text_raw(text),
            ClientAction::AppendTextDirect(text) => self.exec_append_text_direct(text),
            ClientAction::CommitTextDirect(text) => self.exec_commit_text_direct(text),
            ClientAction::RestoreReconversionOriginal => self.exec_restore_reconversion_original(),
            ClientAction::RemoveText => self.exec_remove_text(action_index),
            ClientAction::MoveCursor(offset) => self.exec_move_cursor(offset),
            ClientAction::EnsureClauseNavigationReady {
                prepare_future_clauses,
            } => self.exec_ensure_clause_navigation_ready(
                action,
                action_index,
                prepare_future_clauses,
            ),
            ClientAction::MoveClause(direction) => {
                self.exec_move_clause(action, action_index, direction)
            }
            ClientAction::AdjustBoundary(direction) => self.exec_adjust_boundary(action, direction),
            ClientAction::SetIMEMode(mode) => self.exec_set_ime_mode(mode),
            ClientAction::SetSelection(selection) => self.exec_set_selection(action, selection),
            ClientAction::ShrinkText(text) => self.exec_shrink_text(text),
            ClientAction::ShrinkTextRaw(text) => self.exec_shrink_text_raw(text),
            ClientAction::ShrinkTextDirect(text) => self.exec_shrink_text_direct(text),
            ClientAction::SetTemporaryLatin(is_temporary_latin) => {
                self.temporary_latin = *is_temporary_latin;
                if *is_temporary_latin {
                    self.temporary_latin_shift_pending = false;
                }
                Ok(ActionStep::Done)
            }
            ClientAction::SetTemporaryLatinShiftPending(is_shift_pending) => {
                self.temporary_latin_shift_pending = *is_shift_pending;
                Ok(ActionStep::Done)
            }
            ClientAction::SetTextWithType(set_type) => self.exec_set_text_with_type(set_type),
        }
    }
}

impl TextServiceFactory {
    #[tracing::instrument]
    pub fn handle_action(
        &self,
        actions: &[ClientAction],
        transition: CompositionState,
    ) -> Result<()> {
        let trace_request_id = current_input_trace_request_id();
        let config_snapshot_start = trace_request_id.map(|_| Instant::now());
        let config_snapshot = IMEState::app_config_snapshot()?;
        if let (Some(request_id), Some(config_snapshot_start)) =
            (trace_request_id, config_snapshot_start)
        {
            let app_config = config_snapshot.app_config();
            let romaji_lookup = config_snapshot.romaji_lookup();
            Self::log_client_performance(
                request_id,
                "handle_action",
                "config_snapshot",
                config_snapshot_start.elapsed(),
                format!(
                    "actions={};romaji_rows={};max_input_len={};max_multi_char_input_len={}",
                    actions.len(),
                    app_config.romaji_table.rows.len(),
                    romaji_lookup.max_input_len,
                    romaji_lookup.max_multi_char_input_len
                ),
            );
        }

        self.handle_action_with_config_snapshot(actions, transition, config_snapshot)
    }

    pub(super) fn handle_action_with_config_snapshot(
        &self,
        actions: &[ClientAction],
        transition: CompositionState,
        config_snapshot: AppConfigSnapshot,
    ) -> Result<()> {
        if self.native_replay_pending()? {
            let composition = self.borrow()?.borrow_composition()?.clone();
            return self.enqueue_deferred_actions(
                &composition,
                actions
                    .iter()
                    .cloned()
                    .map(|action| DeferredClientAction {
                        action,
                        transition: transition.clone(),
                    })
                    .collect(),
            );
        }
        self.handle_action_with_config_snapshot_inner(actions, transition, config_snapshot, false)
    }

    pub(super) fn handle_action_with_config_snapshot_inner(
        &self,
        actions: &[ClientAction],
        transition: CompositionState,
        config_snapshot: AppConfigSnapshot,
        yield_after_preview: bool,
    ) -> Result<()> {
        let _dispatch = self.native_dispatch_guard()?;
        self.cancel_jev_conversion();
        let mut start_jev = false;
        let trace_request_id = current_input_trace_request_id();
        let total_start = trace_request_id.map(|_| Instant::now());
        let requested_transition = transition.clone();
        let mut effective_actions: Vec<DeferredClientAction> = Vec::new();
        let mut failed_action_index = 0usize;
        let mut failed_ledger_snapshot = None;
        let mut terminal_ui_cleanup_delegated_to_followup = false;
        let result: Result<()> = (|| {
            #[allow(clippy::let_and_return)]
            let (mut composition, mode) = {
                let text_service = self.borrow()?;
                let composition = text_service.borrow_composition()?.clone();
                let mode = IMEState::input_mode()?;
                (composition, mode)
            };
            let app_config = config_snapshot.app_config();
            let romaji_lookup = config_snapshot.romaji_lookup();

            effective_actions = std::mem::take(&mut composition.deferred_actions);
            effective_actions.extend(actions.iter().cloned().map(|action| DeferredClientAction {
                action,
                transition: transition.clone(),
            }));
            let actions = effective_actions.as_slice();

            let ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
            failed_ledger_snapshot = Some(ipc_service.input_ledger_snapshot());

            let mut exec = ActionExecState::new(
                self,
                composition,
                mode,
                app_config,
                romaji_lookup,
                actions,
                ipc_service,
                transition,
                &mut failed_action_index,
                &mut failed_ledger_snapshot,
                &mut terminal_ui_cleanup_delegated_to_followup,
                &mut start_jev,
            );
            exec.recover_pending_ipc()?;

            for (action_index, deferred) in actions.iter().enumerate() {
                *exec.failed_action_index = action_index;
                *exec.failed_ledger_snapshot = Some(exec.ipc_service.input_ledger_snapshot());
                exec.transition = deferred.transition.clone();
                let action = &deferred.action;
                if Self::action_needs_context_update(action, exec.reconversion_original.is_some())
                    && !self.can_reuse_active_composition_context(&exec.ipc_service)
                {
                    IMEState::set_ipc_service(exec.ipc_service.clone())?;
                    self.update_context(&format!("{}{}", exec.preview, exec.suffix))?;
                    exec.ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
                }

                if matches!(
                    exec.dispatch_action(action_index, action)?,
                    ActionStep::Continue
                ) {
                    continue;
                }

                if app_config.general.experimental_mixed_input
                    && Self::edit_requires_canonical_input(action)
                    && exec.candidates.canonical_raw_input.is_none()
                {
                    // A styled interior edit cannot be reconstructed from a
                    // local append prediction. Preserve/replay the key instead
                    // of treating failed canonical extraction like legacy data.
                    exec.ipc_service
                        .require_server_recovery("missing_canonical_input_after_edit");
                    return Err(exec.ipc_service.recovery_pending_error());
                }
                Self::reconcile_canonical_input_after_edit(
                    action,
                    &exec.candidates,
                    &mut exec.raw_input,
                );
                if yield_after_preview
                    && matches!(action, ClientAction::CommitPreviewAndAppend { .. })
                {
                    let remaining_deferred = deferred_action_suffix(actions, action_index + 1);
                    let ipc_service = exec.persist_local_state_move(remaining_deferred)?;
                    IMEState::set_ipc_service(ipc_service)?;
                    return Ok(());
                }
                if action_index + 1 < actions.len() {
                    exec.persist_local_state()?;
                }
            }

            let ipc_service = exec.persist_local_state_move(Vec::new())?;

            if let Err(error) = IMEState::set_ipc_service(ipc_service) {
                tracing::warn!(
                    ?error,
                    "Failed to persist updated IPC service into IMEState"
                );
            }

            Ok(())
        })();
        if result
            .as_ref()
            .is_err_and(|error| error.is::<crate::tsf::surrounded_text::SupersededContext>())
        {
            // The host already established a newer lifecycle. Do not persist,
            // replay or run terminal/generic recovery against that composition.
            return Ok(());
        }

        if result.is_ok() && start_jev && self.begin_jev_conversion().is_err() {
            tracing::debug!("Jev request unavailable; retain KKC candidates");
        }

        if result.is_err()
            && Self::terminal_ui_cleanup_required_after_failure(
                &requested_transition,
                terminal_ui_cleanup_delegated_to_followup,
            )
        {
            // The requested state is authoritative even when a TSF callback fails
            // midway through the edit. A deferred replay can carry the old persisted
            // state, so also reclaim cleanup delegated to a follow-up action that was
            // never reached. UI cleanup must not require terminal action replay.
            if let Ok(Some(mut ipc_service)) = IMEState::ipc_service() {
                let _ = self.hide_candidate_window_ui(&mut ipc_service);
                let _ = IMEState::set_ipc_service(ipc_service);
            }
        }

        if result.as_ref().is_err_and(requires_action_recovery) {
            if !effective_actions.is_empty() {
                let deferred = deferred_action_suffix(&effective_actions, failed_action_index);
                if let Ok(text_service) = self.borrow() {
                    if let Ok(mut composition) = text_service.borrow_mut_composition() {
                        composition.deferred_actions = deferred;
                    }
                }
            }

            if let Ok(Some(ipc_service)) = IMEState::ipc_service() {
                if let Some(snapshot) = failed_ledger_snapshot.take() {
                    ipc_service.restore_input_ledger(snapshot);
                }
                if result
                    .as_ref()
                    .is_err_and(requires_server_resynchronization)
                {
                    // A TSF callback can fail after the server-side action has already mutated
                    // its composition. Restart before replaying the deferred action so both
                    // sides are rebuilt from the restored client ledger.
                    ipc_service.require_server_recovery("edit_session_action");
                } else {
                    ipc_service.ensure_server_restart_requested();
                }
                let _ = IMEState::set_ipc_service(ipc_service);
            }
        }

        if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
            let details = match &result {
                Ok(()) => format!(
                    "status=success;actions={};requested_transition={requested_transition:?}",
                    actions.len()
                ),
                Err(error) => format!(
                    "status=error;actions={};requested_transition={requested_transition:?};error={error:?}",
                    actions.len()
                ),
            };
            Self::log_client_performance(
                request_id,
                "handle_action",
                "total",
                total_start.elapsed(),
                details,
            );
        }

        result
    }
}
