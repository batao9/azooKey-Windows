use super::{
    deferred_action_suffix, requires_action_recovery, requires_server_resynchronization,
    ClauseCommand, ClauseState, CompositionState, DeferredClientAction, PendingLearningCommit,
};
use crate::engine::client_action::ClientAction;
use crate::engine::client_action::PreviewInputKind;
use crate::engine::input_mode::InputMode;
use crate::engine::ipc_service::current_input_trace_request_id;
use crate::engine::ipc_service::Candidates;
use crate::engine::state::AppConfigSnapshot;
use crate::engine::state::IMEState;
use crate::engine::window_state::CandidateWindowUpdate;
use crate::engine::window_state::CandidateWindowUpdateKind;
use crate::tsf::factory::TextServiceFactory;
use anyhow::Context;
use anyhow::Result;
use std::time::Instant;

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
            let (composition, mode) = {
                let text_service = self.borrow()?;
                let composition = text_service.borrow_composition()?.clone();
                let mode = IMEState::input_mode()?;
                (composition, mode)
            };
            let app_config = config_snapshot.app_config();
            let romaji_lookup = config_snapshot.romaji_lookup();
            let initial_has_tip_composition = composition.tip_composition.is_some();
            let initial_state = composition.state;
            let initial_temporary_latin = composition.temporary_latin;

            effective_actions = composition.deferred_actions;
            effective_actions.extend(actions.iter().cloned().map(|action| DeferredClientAction {
                action,
                transition: transition.clone(),
            }));
            let actions = effective_actions.as_slice();

            let mut preview = composition.preview;
            let mut suffix = composition.suffix;
            let mut raw_input = composition.raw_input;
            let mut raw_hiragana = composition.raw_hiragana;
            let mut fixed_prefix = composition.fixed_prefix;
            let mut corresponding_count = composition.corresponding_count;
            let mut candidates = composition.candidates;
            let mut clause_snapshots = composition.clause_snapshots;
            let mut future_clause_snapshots = composition.future_clause_snapshots;
            let mut current_clause_is_split_derived = composition.current_clause_is_split_derived;
            let mut current_clause_is_direct_split_remainder =
                composition.current_clause_is_direct_split_remainder;
            let mut current_clause_is_pending_remainder =
                composition.current_clause_is_pending_remainder;
            let mut current_clause_has_split_left_neighbor =
                composition.current_clause_has_split_left_neighbor;
            let mut current_clause_right_boundary_displacement =
                composition.current_clause_right_boundary_displacement;
            let mut current_clause_right_boundary_origin =
                composition.current_clause_right_boundary_origin;
            let mut current_clause_split_group_id = composition.current_clause_split_group_id;
            let mut current_clause_consumed_prefix_restore =
                composition.current_clause_consumed_prefix_restore;
            let mut current_clause_remainder_origin = composition.current_clause_remainder_origin;
            let mut next_split_group_id = composition.next_split_group_id;
            let mut selection_index = composition.selection_index;
            let mut temporary_latin = composition.temporary_latin;
            let mut temporary_latin_shift_pending = composition.temporary_latin_shift_pending;
            let mut reconversion_original = composition.reconversion_original;
            let mut ipc_service;
            let mut transition = transition;
            let mut deferred_clause_navigation_ready_ui_sync = None;
            let mut pending_learning_commits = Vec::new();
            let mut terminal_ui_cleanup_sent_at = None;
            let has_learning_action = actions
                .iter()
                .any(|deferred| matches!(deferred.action, ClientAction::CommitLearning { .. }));
            let learning_blocked = has_learning_action
                && (IMEState::keyboard_disabled().unwrap_or(true)
                    || self.current_context_has_sensitive_input_scope());

            macro_rules! render_local_text {
                () => {{
                    if app_config.general.jev_conversion
                        && transition == CompositionState::Composing
                        && !temporary_latin
                        && reconversion_original.is_none()
                        && fixed_prefix.is_empty()
                        && clause_snapshots.is_empty()
                        && future_clause_snapshots.is_empty()
                    {
                        // The suffix is already canonical server output. Preserve its
                        // boundary and the raw consumed count when rendering kana.
                        if let Some(kana_prefix) = candidates.hiragana.strip_suffix(&suffix) {
                            preview = kana_prefix.to_owned();
                            raw_hiragana = candidates.hiragana.clone();
                        }
                    }
                    self.set_text(&preview, &suffix)?;
                }};
            }

            macro_rules! persist_local_state {
                () => {{
                    let text_service = self.borrow()?;
                    let mut persisted = text_service.borrow_mut_composition()?;
                    persisted.preview = preview.clone();
                    persisted.state = transition.clone();
                    persisted.selection_index = selection_index;
                    persisted.raw_input = raw_input.clone();
                    persisted.raw_hiragana = raw_hiragana.clone();
                    persisted.fixed_prefix = fixed_prefix.clone();
                    persisted.candidates = candidates.clone();
                    persisted.clause_snapshots = clause_snapshots.clone();
                    persisted.future_clause_snapshots = future_clause_snapshots.clone();
                    persisted.current_clause_is_split_derived = current_clause_is_split_derived;
                    persisted.current_clause_is_direct_split_remainder =
                        current_clause_is_direct_split_remainder;
                    persisted.current_clause_is_pending_remainder =
                        current_clause_is_pending_remainder;
                    persisted.current_clause_has_split_left_neighbor =
                        current_clause_has_split_left_neighbor;
                    persisted.current_clause_right_boundary_displacement =
                        current_clause_right_boundary_displacement;
                    persisted.current_clause_right_boundary_origin =
                        current_clause_right_boundary_origin.clone();
                    persisted.current_clause_split_group_id = current_clause_split_group_id;
                    persisted.current_clause_consumed_prefix_restore =
                        current_clause_consumed_prefix_restore.clone();
                    persisted.current_clause_remainder_origin =
                        current_clause_remainder_origin.clone();
                    persisted.next_split_group_id = next_split_group_id;
                    persisted.suffix = suffix.clone();
                    persisted.corresponding_count = corresponding_count;
                    persisted.temporary_latin = temporary_latin;
                    persisted.temporary_latin_shift_pending = temporary_latin_shift_pending;
                    persisted.reconversion_original = reconversion_original.clone();
                }};
            }

            macro_rules! persist_local_state_move {
                ($deferred_actions:expr) => {{
                    let text_service = self.borrow()?;
                    let mut persisted = text_service.borrow_mut_composition()?;
                    persisted.preview = preview;
                    persisted.state = transition;
                    persisted.selection_index = selection_index;
                    persisted.raw_input = raw_input;
                    persisted.raw_hiragana = raw_hiragana;
                    persisted.fixed_prefix = fixed_prefix;
                    persisted.candidates = candidates;
                    persisted.clause_snapshots = clause_snapshots;
                    persisted.future_clause_snapshots = future_clause_snapshots;
                    persisted.current_clause_is_split_derived = current_clause_is_split_derived;
                    persisted.current_clause_is_direct_split_remainder =
                        current_clause_is_direct_split_remainder;
                    persisted.current_clause_is_pending_remainder =
                        current_clause_is_pending_remainder;
                    persisted.current_clause_has_split_left_neighbor =
                        current_clause_has_split_left_neighbor;
                    persisted.current_clause_right_boundary_displacement =
                        current_clause_right_boundary_displacement;
                    persisted.current_clause_right_boundary_origin =
                        current_clause_right_boundary_origin;
                    persisted.current_clause_split_group_id = current_clause_split_group_id;
                    persisted.current_clause_consumed_prefix_restore =
                        current_clause_consumed_prefix_restore;
                    persisted.current_clause_remainder_origin = current_clause_remainder_origin;
                    persisted.next_split_group_id = next_split_group_id;
                    persisted.suffix = suffix;
                    persisted.corresponding_count = corresponding_count;
                    persisted.temporary_latin = temporary_latin;
                    persisted.temporary_latin_shift_pending = temporary_latin_shift_pending;
                    persisted.reconversion_original = reconversion_original;
                    persisted.deferred_actions = $deferred_actions;
                }};
            }

            macro_rules! reset_after_empty_server_composition {
                ($reason:expr) => {{
                    tracing::warn!(
                        reason = $reason,
                        "Reset stale client composition after server returned empty composition"
                    );

                    transition = CompositionState::None;
                    selection_index = 0;
                    corresponding_count = 0;
                    temporary_latin = false;
                    temporary_latin_shift_pending = false;
                    preview.clear();
                    suffix.clear();
                    raw_input.clear();
                    raw_hiragana.clear();
                    fixed_prefix.clear();
                    candidates = Candidates::default();
                    clause_snapshots.clear();
                    future_clause_snapshots.clear();
                    current_clause_is_split_derived = false;
                    current_clause_is_direct_split_remainder = false;
                    current_clause_is_pending_remainder = false;
                    current_clause_has_split_left_neighbor = false;
                    current_clause_right_boundary_displacement = 0;
                    current_clause_right_boundary_origin = None;
                    current_clause_split_group_id = None;
                    current_clause_consumed_prefix_restore = None;
                    current_clause_remainder_origin = None;
                    next_split_group_id = 0;

                    // Clear the UI before the fallible TSF edit. Otherwise a temporary
                    // edit-session failure can leave stale ruby and candidates visible
                    // after the document text has already disappeared.
                    self.hide_candidate_window_ui(&mut ipc_service)?;
                    if let Some(original) = reconversion_original.take() {
                        self.set_text(&original, "")?;
                        self.end_composition()?;
                    } else {
                        self.discard_composition_text()?;
                    }
                    ipc_service.clear_text()?;
                }};
            }

            macro_rules! reset_stale_composition_before_fresh_append {
                ($reason:expr) => {{
                    tracing::warn!(
                        reason = $reason,
                        "Reset stale client composition before applying fresh append"
                    );

                    transition = CompositionState::Composing;
                    corresponding_count = 0;
                    temporary_latin = false;
                    temporary_latin_shift_pending = false;
                    preview.clear();
                    suffix.clear();
                    raw_input.clear();
                    raw_hiragana.clear();
                    fixed_prefix.clear();
                    clause_snapshots.clear();
                    future_clause_snapshots.clear();
                    current_clause_is_split_derived = false;
                    current_clause_is_direct_split_remainder = false;
                    current_clause_is_pending_remainder = false;
                    current_clause_has_split_left_neighbor = false;
                    current_clause_right_boundary_displacement = 0;
                    current_clause_right_boundary_origin = None;
                    current_clause_split_group_id = None;
                    current_clause_consumed_prefix_restore = None;
                    current_clause_remainder_origin = None;
                    next_split_group_id = 0;

                    if let Some(original) = reconversion_original.take() {
                        self.set_text(&original, "")?;
                        self.end_composition()?;
                    } else {
                        self.discard_composition_text()?;
                    }
                    self.start_composition()?;
                }};
            }

            ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
            failed_ledger_snapshot = Some(ipc_service.input_ledger_snapshot());

            if ipc_service.recovery_pending() {
                ipc_service.ensure_server_restart_requested();
                if !ipc_service.recovery_restart_ready() {
                    return Err(ipc_service.recovery_pending_error());
                }

                let recovered = ipc_service
                    .recover_composition_if_needed(&raw_input, &raw_hiragana)?
                    .context("IPC recovery unexpectedly produced no composition")?;
                tracing::warn!(
                    raw_input_len = raw_input.chars().count(),
                    "Rebuilt server composition after IPC deadline"
                );
                candidates = recovered.candidates;
                if let Some(canonical) = &candidates.canonical_raw_input {
                    raw_input.clone_from(canonical);
                }
                clause_snapshots.clear();
                future_clause_snapshots.clear();
                current_clause_is_split_derived = false;
                current_clause_is_direct_split_remainder = false;
                current_clause_is_pending_remainder = false;
                current_clause_has_split_left_neighbor = false;
                current_clause_right_boundary_displacement = 0;
                current_clause_right_boundary_origin = None;
                current_clause_split_group_id = None;
                current_clause_consumed_prefix_restore = None;
                current_clause_remainder_origin = None;
                next_split_group_id = 0;
                selection_index = 0;
                if let Some(selected) = Self::select_candidate(&candidates, selection_index) {
                    Self::refresh_recovered_display_before_actions(
                        actions.first().map(|entry| &entry.action),
                        || {
                            corresponding_count = selected.corresponding_count;
                            preview =
                                Self::merge_preview_with_prefix(&fixed_prefix, &selected.text);
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;
                            if initial_has_tip_composition {
                                render_local_text!();
                                self.sync_candidate_window_after_text_update(
                                    &mut ipc_service,
                                    &candidates,
                                    selection_index,
                                    app_config,
                                    &transition,
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                }
            }

            for (action_index, deferred) in actions.iter().enumerate() {
                failed_action_index = action_index;
                failed_ledger_snapshot = Some(ipc_service.input_ledger_snapshot());
                transition = deferred.transition.clone();
                let action = &deferred.action;
                if Self::action_needs_context_update(action, reconversion_original.is_some())
                    && !self.can_reuse_active_composition_context(&ipc_service)
                {
                    IMEState::set_ipc_service(ipc_service.clone())?;
                    self.update_context(&format!("{preview}{suffix}"))?;
                    ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
                }

                match action {
                    // Start only after all local state has been persisted below.
                    ClientAction::StartJevConversion => start_jev = true,
                    ClientAction::StartComposition => {
                        // start_composition closes any stale TIP handle and then starts a
                        // fresh composition. Merely seeing a handle is not sufficient: a
                        // previous terminal edit may have emptied its range before failing.
                        self.start_composition()?;
                        if app_config.general.show_candidate_window_after_space {
                            let delivery = ipc_service.update_candidate_window(
                                Some(false),
                                None,
                                None,
                                None,
                                None,
                            )?;
                            self.remember_candidate_window_visibility_if_sent(
                                delivery,
                                Some(false),
                            );
                        }
                    }
                    ClientAction::ShowCandidateWindow => {
                        let scope = self.candidate_window_request_scope()?;
                        let position = self.candidate_window_position()?;
                        if !self.candidate_window_request_is_current(scope) {
                            continue;
                        }
                        self.remember_candidate_window_metadata(Some(true), position, Some(true))?;
                        let delivery = ipc_service.update_candidate_window_scoped(
                            CandidateWindowUpdate {
                                visible: Some(true),
                                position,
                                reading: Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                candidate_list_visible: Some(true),
                                reading_vertical_adjustment:
                                    Self::live_conversion_reading_vertical_adjustment_for_update(
                                        app_config,
                                        &candidates,
                                        &transition,
                                    ),
                                ..Default::default()
                            },
                            CandidateWindowUpdateKind::Unconditional,
                            || self.candidate_window_request_is_current(scope),
                            || None,
                        )?;
                        if self.candidate_window_request_is_current(scope) {
                            self.remember_candidate_window_visibility_if_sent(delivery, Some(true));
                        }
                    }
                    ClientAction::CommitLearning {
                        scope,
                        kind,
                        was_temporary_latin,
                    } => {
                        if learning_blocked
                            || (app_config.general.jev_conversion
                                && initial_state == CompositionState::Composing
                                && !initial_temporary_latin)
                        {
                            tracing::debug!(
                                ?scope,
                                ?kind,
                                "Skip conversion learning in disabled or sensitive context"
                            );
                            persist_local_state!();
                            continue;
                        }
                        pending_learning_commits.extend(
                            Self::collect_learning_candidate_ids(
                                *scope,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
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
                    ClientAction::EndComposition => {
                        self.borrow()?.borrow_mut_composition()?.deferred_actions =
                            deferred_action_suffix(actions, action_index);
                        // EndComposition can reenter focus-loss callbacks, which
                        // release the owner. Learn before requesting that TSF edit.
                        Self::flush_pending_learning_commits(
                            &mut ipc_service,
                            &mut pending_learning_commits,
                        );
                        // Let TSF commit the document before waiting for the synchronous UI
                        // RPC. UI cleanup is still attempted after a TSF error, and terminal
                        // RemoveText can own the cleanup before its fallible final edit. A
                        // following standalone direct commit owns cleanup after its own TSF
                        // composition, so the logical terminal operation is reconciled once.
                        let followup_owns_ui_cleanup =
                            Self::followup_owns_terminal_ui_cleanup(actions, action_index);
                        terminal_ui_cleanup_delegated_to_followup = followup_owns_ui_cleanup;
                        let skip_ui_cleanup = Self::preceding_action_sent_terminal_ui_cleanup(
                            terminal_ui_cleanup_sent_at,
                            action_index,
                        ) || followup_owns_ui_cleanup;
                        Self::run_terminal_action_cleanup(
                            skip_ui_cleanup,
                            || self.end_composition(),
                            || self.hide_candidate_window_ui(&mut ipc_service),
                        )?;
                        selection_index = 0;
                        corresponding_count = 0;
                        temporary_latin = false;
                        temporary_latin_shift_pending = false;
                        reconversion_original = None;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        raw_hiragana.clear();
                        fixed_prefix.clear();
                        candidates = Candidates::default();
                        clause_snapshots.clear();
                        future_clause_snapshots.clear();
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        next_split_group_id = 0;
                        ipc_service.clear_text()?;
                    }
                    ClientAction::CommitPreviewAndAppend {
                        committed,
                        text,
                        kind,
                        temporary_latin: next_temporary_latin,
                    } => {
                        let text = if *kind == PreviewInputKind::Romaji && mode == InputMode::Kana {
                            Self::resolve_symbol_input_text_with_lookup(
                                "",
                                text,
                                app_config,
                                romaji_lookup,
                            )
                            .unwrap_or_else(|| text.clone())
                        } else {
                            text.clone()
                        };
                        Self::flush_pending_learning_commits_and_clear_text(
                            &mut ipc_service,
                            &mut pending_learning_commits,
                        )?;
                        // ClearText also clears context. Capture the document
                        // before this composition, then add the frozen selected
                        // display, rather than a recovery-generated candidate.
                        IMEState::set_ipc_service(ipc_service.clone())?;
                        self.update_context_for_preview_continuation(
                            &format!("{preview}{suffix}"),
                            committed,
                        )?;
                        ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
                        let next_candidates = if *kind == PreviewInputKind::Direct {
                            ipc_service.append_text_direct_with_context(
                                text.clone(),
                                &Candidates::default(),
                            )?
                        } else {
                            ipc_service
                                .append_text_with_context(text.clone(), &Candidates::default())?
                        };
                        if app_config.general.experimental_mixed_input
                            && next_candidates.canonical_raw_input.is_none()
                        {
                            ipc_service
                                .require_server_recovery("missing_canonical_input_after_preview");
                            return Err(ipc_service.recovery_pending_error());
                        }
                        let Some(selected) = Self::select_candidate(&next_candidates, 0) else {
                            ipc_service.require_server_recovery("missing_candidate_after_preview");
                            return Err(ipc_service.recovery_pending_error());
                        };
                        // Clear/Append may have observed a replacement server.
                        // Its new input is authoritative now; a later ordinary
                        // append must not reset this valid live TSF composition.
                        ipc_service.take_server_reset_recovered();
                        let next_preview =
                            if app_config.general.jev_conversion && !next_temporary_latin {
                                next_candidates
                                    .hiragana
                                    .strip_suffix(&selected.sub_text)
                                    .unwrap_or(&selected.text)
                                    .to_owned()
                            } else {
                                selected.text.clone()
                            };
                        let following = format!("{next_preview}{}", selected.sub_text);
                        // Never expose an End/Start pair in one key. The IMM32
                        // bridge can otherwise terminate the newly started input
                        // when it delivers the preceding result/end messages.
                        // Prepare and shift in one edit session, so the native
                        // result prefix cannot be overwritten by another write.
                        self.commit_preview_and_continue(committed, &following)?;
                        {
                            let mut service = self.borrow_mut()?;
                            service.native_preview_commit_generation =
                                service.native_preview_commit_generation.wrapping_add(1);
                        }

                        selection_index = selected.index;
                        corresponding_count = selected.corresponding_count;
                        temporary_latin = *next_temporary_latin;
                        temporary_latin_shift_pending = false;
                        reconversion_original = None;
                        preview = next_preview;
                        suffix = selected.sub_text;
                        raw_hiragana = selected.hiragana;
                        raw_input = next_candidates.canonical_raw_input.clone().unwrap_or(text);
                        candidates = next_candidates;
                        fixed_prefix.clear();
                        clause_snapshots.clear();
                        future_clause_snapshots.clear();
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        next_split_group_id = 0;
                        // A later UI/IPC failure must not replay an already
                        // committed prefix. Recover from the new input identity.
                        persist_local_state!();
                        failed_action_index = action_index + 1;
                        failed_ledger_snapshot = Some(ipc_service.input_ledger_snapshot());
                        self.sync_candidate_window_after_text_update(
                            &mut ipc_service,
                            &candidates,
                            selection_index,
                            app_config,
                            &transition,
                        )?;
                    }
                    ClientAction::AppendText(text) => {
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        let resolved_symbol_text = match mode {
                            InputMode::Kana => Self::resolve_symbol_input_text_with_lookup(
                                &raw_input,
                                text,
                                app_config,
                                romaji_lookup,
                            ),
                            InputMode::Latin => None,
                        };
                        let text = match mode {
                            InputMode::Kana => {
                                resolved_symbol_text.unwrap_or_else(|| text.to_string())
                            }
                            InputMode::Latin => text.to_string(),
                        };

                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        let appended_candidates =
                            ipc_service.append_text_with_context(text.clone(), &candidates)?;
                        let session_changed = ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            );
                        let server_reset_recovered = session_changed
                            || Self::append_result_indicates_server_reset(
                                &raw_input,
                                &candidates,
                                &text,
                                &appended_candidates,
                            );
                        candidates = appended_candidates;
                        if server_reset_recovered {
                            reset_stale_composition_before_fresh_append!(
                                "append_text recovered after server reset"
                            );
                            selection_index = 0;
                        }
                        raw_input.push_str(&text);
                        if let Some(selected) = Self::select_candidate(&candidates, selection_index)
                        {
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview =
                                Self::merge_preview_with_prefix(&fixed_prefix, &selected.text);
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            render_local_text!();
                            self.sync_candidate_window_after_text_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                app_config,
                                &transition,
                            )?;
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "append_text returned empty composition"
                            );
                        }
                    }
                    ClientAction::AppendTextRaw(text) => {
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        let appended_candidates =
                            ipc_service.append_text_with_context(text.clone(), &candidates)?;
                        let session_changed = ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            );
                        let server_reset_recovered = session_changed
                            || Self::append_result_indicates_server_reset(
                                &raw_input,
                                &candidates,
                                text,
                                &appended_candidates,
                            );
                        candidates = appended_candidates;
                        if server_reset_recovered {
                            reset_stale_composition_before_fresh_append!(
                                "append_text_raw recovered after server reset"
                            );
                            selection_index = 0;
                        }
                        raw_input.push_str(text);
                        if let Some(selected) = Self::select_candidate(&candidates, selection_index)
                        {
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview =
                                Self::merge_preview_with_prefix(&fixed_prefix, &selected.text);
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            render_local_text!();
                            self.sync_candidate_window_after_text_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                app_config,
                                &transition,
                            )?;
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "append_text_raw returned empty composition"
                            );
                        }
                    }
                    ClientAction::AppendTextDirect(text) => {
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        let appended_candidates = ipc_service
                            .append_text_direct_with_context(text.clone(), &candidates)?;
                        let session_changed = ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            );
                        let server_reset_recovered = session_changed
                            || Self::append_result_indicates_server_reset(
                                &raw_input,
                                &candidates,
                                text,
                                &appended_candidates,
                            );
                        candidates = appended_candidates;
                        if server_reset_recovered {
                            reset_stale_composition_before_fresh_append!(
                                "append_text_direct recovered after server reset"
                            );
                            selection_index = 0;
                        }
                        raw_input.push_str(text);
                        if let Some(selected) = Self::select_candidate(&candidates, selection_index)
                        {
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview =
                                Self::merge_preview_with_prefix(&fixed_prefix, &selected.text);
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            render_local_text!();
                            self.sync_candidate_window_after_text_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                app_config,
                                &transition,
                            )?;
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "append_text_direct returned empty composition"
                            );
                        }
                    }
                    ClientAction::CommitTextDirect(text) => {
                        // This action creates and ends a standalone TSF composition while the
                        // logical state is already terminal. It must therefore own the final UI
                        // reconciliation instead of relying on an earlier EndComposition.
                        let direct_commit_result = Self::run_terminal_action_cleanup(
                            false,
                            || {
                                self.start_composition()?;
                                self.set_text(text, "")?;
                                self.end_composition()
                            },
                            || self.hide_candidate_window_ui(&mut ipc_service),
                        );
                        // The direct commit attempts cleanup on both success and failure, so
                        // the postamble no longer needs to recover the delegated ownership.
                        terminal_ui_cleanup_delegated_to_followup = false;
                        direct_commit_result?;
                    }
                    ClientAction::RestoreReconversionOriginal => {
                        if let Some(original) = reconversion_original.as_deref() {
                            self.set_text(original, "")?;
                            preview = original.to_string();
                            suffix.clear();
                        }
                    }
                    ClientAction::RemoveText => {
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "server session changed before remove_text"
                            );
                            persist_local_state!();
                            continue;
                        }
                        let removal = ipc_service.remove_text()?;
                        raw_input = removal.raw_input;
                        candidates = removal.candidates;
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "remove_text detected server session change"
                            );
                            persist_local_state!();
                            continue;
                        }
                        if let Some(selected) = Self::select_candidate_for_remove_text_transition(
                            &candidates,
                            selection_index,
                            &transition,
                        ) {
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;

                            preview =
                                Self::merge_preview_with_prefix(&fixed_prefix, &selected.text);
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            render_local_text!();
                            self.sync_candidate_window_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                None,
                                false,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                None,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                        } else {
                            // The requested final state is authoritative even if the server
                            // returns stale non-empty candidates. Never materialize that stale
                            // response back into TSF; close the composition from the local state.
                            let committed_prefix = fixed_prefix.clone();
                            let followup_owns_terminal_end =
                                Self::followup_owns_terminal_end(actions, action_index);

                            transition = CompositionState::None;
                            selection_index = 0;
                            corresponding_count = 0;
                            temporary_latin = false;
                            temporary_latin_shift_pending = false;
                            suffix.clear();
                            raw_input.clear();
                            raw_hiragana.clear();
                            candidates = Candidates::default();
                            clause_snapshots.clear();
                            future_clause_snapshots.clear();
                            current_clause_is_split_derived = false;
                            current_clause_is_direct_split_remainder = false;
                            current_clause_is_pending_remainder = false;
                            current_clause_has_split_left_neighbor = false;
                            current_clause_right_boundary_displacement = 0;
                            current_clause_right_boundary_origin = None;
                            current_clause_split_group_id = None;
                            current_clause_consumed_prefix_restore = None;
                            current_clause_remainder_origin = None;
                            next_split_group_id = 0;

                            // Hide before either TSF edit below can fail. This keeps the
                            // candidate and ruby windows consistent with an empty document.
                            let hide_delivery = self.hide_candidate_window_ui(&mut ipc_service)?;
                            terminal_ui_cleanup_sent_at =
                                hide_delivery.was_sent().then_some(action_index);
                            if committed_prefix.is_empty() {
                                self.set_text("", "")?;
                            } else {
                                self.set_text(&committed_prefix, "")?;
                            }

                            // A planned terminal removal is followed by EndComposition.
                            // Let that single action own the TIP close and server clear so
                            // a failed duplicate cleanup cannot replay over the next input.
                            if !followup_owns_terminal_end {
                                self.end_composition()?;
                                ipc_service.clear_text()?;
                            }

                            preview.clear();
                            fixed_prefix.clear();
                        }
                    }
                    ClientAction::MoveCursor(offset) => {
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "server session changed before move_cursor"
                            );
                            persist_local_state!();
                            continue;
                        }
                        candidates = ipc_service.move_cursor(*offset)?;
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "move_cursor detected server session change"
                            );
                            persist_local_state!();
                            continue;
                        }
                        if let Some(selected) = Self::select_candidate(&candidates, selection_index)
                        {
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview =
                                Self::merge_preview_with_prefix(&fixed_prefix, &selected.text);
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            render_local_text!();
                            self.sync_candidate_window_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                None,
                                true,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                None,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "move_cursor returned empty composition"
                            );
                        }
                    }
                    ClientAction::EnsureClauseNavigationReady {
                        prepare_future_clauses,
                    } => {
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "server session changed before clause_navigation_ready"
                            );
                            persist_local_state!();
                            continue;
                        }
                        Self::log_clause_action_state(
                            "before",
                            action,
                            &preview,
                            &suffix,
                            &raw_input,
                            &raw_hiragana,
                            &fixed_prefix,
                            corresponding_count,
                            selection_index,
                            &candidates,
                            &clause_snapshots,
                            &future_clause_snapshots,
                        );
                        let effect = {
                            let mut state = ClauseState::from_composition_parts(
                                &mut preview,
                                &mut suffix,
                                &mut raw_input,
                                &mut raw_hiragana,
                                &mut fixed_prefix,
                                &mut corresponding_count,
                                &mut selection_index,
                                &mut candidates,
                                &mut clause_snapshots,
                                &mut future_clause_snapshots,
                                &mut current_clause_is_split_derived,
                                &mut current_clause_is_direct_split_remainder,
                                &mut current_clause_is_pending_remainder,
                                &mut current_clause_has_split_left_neighbor,
                                &mut current_clause_right_boundary_displacement,
                                &mut current_clause_right_boundary_origin,
                                &mut current_clause_split_group_id,
                                &mut current_clause_consumed_prefix_restore,
                                &mut current_clause_remainder_origin,
                                &mut next_split_group_id,
                            );
                            let transition = ClauseState::transition_with_backend(
                                &mut state,
                                ClauseCommand::StartClauseNavigation,
                                ClauseTransitionInput {
                                    prepare_future_clauses: *prepare_future_clauses,
                                    ..ClauseTransitionInput::default()
                                },
                                &mut ipc_service,
                            )?;
                            let effect = transition.effect;
                            ClauseState::write_back(state);
                            effect
                        };

                        if effect.server_reset {
                            reset_after_empty_server_composition!(
                                "clause_navigation_ready returned empty composition"
                            );
                        } else if effect.applied {
                            let action_values = actions
                                .iter()
                                .map(|deferred| deferred.action.clone())
                                .collect::<Vec<_>>();
                            let defer_ui_sync = Self::should_defer_clause_navigation_ready_sync(
                                &action_values,
                                action_index,
                            );
                            let ready_ui_sync = Self::clause_navigation_ready_ui_sync(effect);
                            if defer_ui_sync {
                                deferred_clause_navigation_ready_ui_sync = ready_ui_sync;
                                Self::log_clause_action_state(
                                    "defer",
                                    action,
                                    &preview,
                                    &suffix,
                                    &raw_input,
                                    &raw_hiragana,
                                    &fixed_prefix,
                                    corresponding_count,
                                    selection_index,
                                    &candidates,
                                    &clause_snapshots,
                                    &future_clause_snapshots,
                                );
                                persist_local_state!();
                                continue;
                            }

                            self.sync_clause_action_ui(
                                &preview,
                                &suffix,
                                &candidates,
                                selection_index,
                                &mut ipc_service,
                                ready_ui_sync.and_then(|sync| sync.visible),
                                effect.update_pos,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                ready_ui_sync.and_then(|sync| sync.visible),
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            Self::log_clause_action_state(
                                "after",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        } else {
                            Self::log_clause_action_state(
                                "skip",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        }
                    }
                    ClientAction::MoveClause(direction) => {
                        // Ctrl+Enter rewinds before committing. Intermediate TSF writes in
                        // this callback can erase the IMM32 host's partial-result string;
                        // ShrinkText owns the final document and candidate-window update.
                        let defer_commit_ui_sync =
                            Self::followup_owns_partial_commit_ui(actions, action_index);
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "server session changed before move_clause"
                            );
                            persist_local_state!();
                            continue;
                        }
                        Self::log_clause_action_state(
                            "before",
                            action,
                            &preview,
                            &suffix,
                            &raw_input,
                            &raw_hiragana,
                            &fixed_prefix,
                            corresponding_count,
                            selection_index,
                            &candidates,
                            &clause_snapshots,
                            &future_clause_snapshots,
                        );
                        let effect = {
                            let mut state = ClauseState::from_composition_parts(
                                &mut preview,
                                &mut suffix,
                                &mut raw_input,
                                &mut raw_hiragana,
                                &mut fixed_prefix,
                                &mut corresponding_count,
                                &mut selection_index,
                                &mut candidates,
                                &mut clause_snapshots,
                                &mut future_clause_snapshots,
                                &mut current_clause_is_split_derived,
                                &mut current_clause_is_direct_split_remainder,
                                &mut current_clause_is_pending_remainder,
                                &mut current_clause_has_split_left_neighbor,
                                &mut current_clause_right_boundary_displacement,
                                &mut current_clause_right_boundary_origin,
                                &mut current_clause_split_group_id,
                                &mut current_clause_consumed_prefix_restore,
                                &mut current_clause_remainder_origin,
                                &mut next_split_group_id,
                            );
                            let transition = ClauseState::transition_with_backend(
                                &mut state,
                                ClauseCommand::MoveBy(*direction),
                                ClauseTransitionInput::default(),
                                &mut ipc_service,
                            )?;
                            let effect = transition.effect;
                            ClauseState::write_back(state);
                            effect
                        };

                        let deferred_ready_ui_sync =
                            Self::deferred_clause_navigation_ready_ui_sync_after_move(
                                deferred_clause_navigation_ready_ui_sync.take(),
                                effect,
                            );
                        if effect.server_reset
                            || (ipc_service.take_server_reset_recovered()
                                && Self::has_client_composition_state(
                                    &raw_input,
                                    &preview,
                                    &suffix,
                                    &fixed_prefix,
                                    &candidates,
                                ))
                        {
                            reset_after_empty_server_composition!(
                                "move_clause detected server reset"
                            );
                        } else if effect.applied && !defer_commit_ui_sync {
                            self.sync_clause_action_ui(
                                &preview,
                                &suffix,
                                &candidates,
                                selection_index,
                                &mut ipc_service,
                                deferred_ready_ui_sync.and_then(|sync| sync.visible),
                                effect.update_pos,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                deferred_ready_ui_sync.and_then(|sync| sync.visible),
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            Self::log_clause_action_state(
                                "after",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        } else if let Some(sync) =
                            deferred_ready_ui_sync.filter(|_| !defer_commit_ui_sync)
                        {
                            self.sync_clause_action_ui(
                                &preview,
                                &suffix,
                                &candidates,
                                selection_index,
                                &mut ipc_service,
                                sync.visible,
                                sync.update_pos,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                sync.visible,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            Self::log_clause_action_state(
                                "after-deferred",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        } else {
                            Self::log_clause_action_state(
                                "skip",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        }
                    }
                    ClientAction::AdjustBoundary(direction) => {
                        if ipc_service.take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            )
                        {
                            reset_after_empty_server_composition!(
                                "server session changed before adjust_boundary"
                            );
                            persist_local_state!();
                            continue;
                        }
                        Self::log_clause_action_state(
                            "before",
                            action,
                            &preview,
                            &suffix,
                            &raw_input,
                            &raw_hiragana,
                            &fixed_prefix,
                            corresponding_count,
                            selection_index,
                            &candidates,
                            &clause_snapshots,
                            &future_clause_snapshots,
                        );
                        let effect = {
                            let mut state = ClauseState::from_composition_parts(
                                &mut preview,
                                &mut suffix,
                                &mut raw_input,
                                &mut raw_hiragana,
                                &mut fixed_prefix,
                                &mut corresponding_count,
                                &mut selection_index,
                                &mut candidates,
                                &mut clause_snapshots,
                                &mut future_clause_snapshots,
                                &mut current_clause_is_split_derived,
                                &mut current_clause_is_direct_split_remainder,
                                &mut current_clause_is_pending_remainder,
                                &mut current_clause_has_split_left_neighbor,
                                &mut current_clause_right_boundary_displacement,
                                &mut current_clause_right_boundary_origin,
                                &mut current_clause_split_group_id,
                                &mut current_clause_consumed_prefix_restore,
                                &mut current_clause_remainder_origin,
                                &mut next_split_group_id,
                            );
                            let transition = ClauseState::transition_with_backend(
                                &mut state,
                                ClauseCommand::AdjustBoundary(*direction),
                                ClauseTransitionInput::default(),
                                &mut ipc_service,
                            )?;
                            let effect = transition.effect;
                            ClauseState::write_back(state);
                            effect
                        };

                        if effect.server_reset
                            || (ipc_service.take_server_reset_recovered()
                                && Self::has_client_composition_state(
                                    &raw_input,
                                    &preview,
                                    &suffix,
                                    &fixed_prefix,
                                    &candidates,
                                ))
                        {
                            reset_after_empty_server_composition!(
                                "adjust_boundary detected server reset"
                            );
                        } else if effect.applied {
                            self.sync_clause_action_ui(
                                &preview,
                                &suffix,
                                &candidates,
                                selection_index,
                                &mut ipc_service,
                                None,
                                effect.update_pos,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                None,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            Self::log_clause_action_state(
                                "after",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        } else {
                            Self::log_clause_action_state(
                                "skip",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        }
                    }
                    ClientAction::SetIMEMode(mode) => {
                        let composition_active = self
                            .borrow()?
                            .borrow_composition()?
                            .tip_composition
                            .is_some();
                        let position = if composition_active {
                            let position = self.candidate_window_position()?;
                            self.end_composition()?;
                            position
                        } else {
                            self.caret_window_position()?
                        };

                        IMEState::set_input_mode(mode.clone())?;

                        // update the language bar
                        self.update_lang_bar()?;

                        let mode = match mode {
                            InputMode::Latin => "A",
                            InputMode::Kana => "あ",
                        };

                        ipc_service.update_candidate_window_with_reading(
                            None,
                            position,
                            None,
                            None,
                            Some(mode),
                            Some(""),
                            Some(false),
                            None,
                        )?;

                        selection_index = 0;
                        corresponding_count = 0;
                        temporary_latin = false;
                        temporary_latin_shift_pending = false;
                        preview.clear();
                        suffix.clear();
                        raw_input.clear();
                        raw_hiragana.clear();
                        fixed_prefix.clear();
                        clause_snapshots.clear();
                        future_clause_snapshots.clear();
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        next_split_group_id = 0;
                        ipc_service.clear_text()?;
                    }
                    ClientAction::SetSelection(selection) => {
                        Self::log_clause_action_state(
                            "before",
                            action,
                            &preview,
                            &suffix,
                            &raw_input,
                            &raw_hiragana,
                            &fixed_prefix,
                            corresponding_count,
                            selection_index,
                            &candidates,
                            &clause_snapshots,
                            &future_clause_snapshots,
                        );
                        let effect = {
                            let mut state = ClauseState::from_composition_parts(
                                &mut preview,
                                &mut suffix,
                                &mut raw_input,
                                &mut raw_hiragana,
                                &mut fixed_prefix,
                                &mut corresponding_count,
                                &mut selection_index,
                                &mut candidates,
                                &mut clause_snapshots,
                                &mut future_clause_snapshots,
                                &mut current_clause_is_split_derived,
                                &mut current_clause_is_direct_split_remainder,
                                &mut current_clause_is_pending_remainder,
                                &mut current_clause_has_split_left_neighbor,
                                &mut current_clause_right_boundary_displacement,
                                &mut current_clause_right_boundary_origin,
                                &mut current_clause_split_group_id,
                                &mut current_clause_consumed_prefix_restore,
                                &mut current_clause_remainder_origin,
                                &mut next_split_group_id,
                            );
                            let transition = ClauseState::transition_selection(
                                &mut state,
                                selection,
                                reconversion_original.is_some(),
                                &mut ipc_service,
                            )?;
                            let effect = transition.effect;
                            ClauseState::write_back(state);
                            effect
                        };

                        if effect.applied {
                            self.sync_candidate_selection_ui(
                                &preview,
                                &suffix,
                                &candidates,
                                selection_index,
                                &mut ipc_service,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                effect.update_pos,
                            )?;
                            Self::log_clause_action_state(
                                "after",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        } else {
                            Self::log_clause_action_state(
                                "skip",
                                action,
                                &preview,
                                &suffix,
                                &raw_input,
                                &raw_hiragana,
                                &fixed_prefix,
                                corresponding_count,
                                selection_index,
                                &candidates,
                                &clause_snapshots,
                                &future_clause_snapshots,
                            );
                        }
                    }
                    ClientAction::ShrinkText(text) => {
                        fixed_prefix.clear();
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        let shrunk_raw_input =
                            Self::current_raw_input_suffix(&raw_input, corresponding_count);
                        let resolved_symbol_text = match mode {
                            InputMode::Kana => Self::resolve_symbol_input_text_with_lookup(
                                &shrunk_raw_input,
                                text,
                                app_config,
                                romaji_lookup,
                            ),
                            InputMode::Latin => None,
                        };
                        let mut updated_raw_input = shrunk_raw_input.clone();
                        updated_raw_input.push_str(text);

                        let text = match mode {
                            InputMode::Kana => {
                                resolved_symbol_text.unwrap_or_else(|| text.to_string())
                            }
                            InputMode::Latin => text.to_string(),
                        };
                        let session_changed_before_shrink = ipc_service
                            .take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            );
                        let shrunk_candidates = if session_changed_before_shrink {
                            Candidates::default()
                        } else {
                            ipc_service.shrink_text(corresponding_count)?
                        };
                        let mut fresh_append_after_server_reset = session_changed_before_shrink
                            || shrunk_candidates.is_empty_composition();
                        if fresh_append_after_server_reset {
                            let reset_reason = if session_changed_before_shrink {
                                "server session changed before shrink_text"
                            } else {
                                "shrink_text returned empty composition before append"
                            };
                            reset_stale_composition_before_fresh_append!(reset_reason);
                            updated_raw_input.clear();
                            updated_raw_input.push_str(&text);
                        }
                        candidates = ipc_service
                            .append_text_with_context(text.clone(), &shrunk_candidates)?;
                        if ipc_service.take_server_reset_recovered() {
                            if !fresh_append_after_server_reset {
                                reset_stale_composition_before_fresh_append!(
                                    "shrink_text append recovered after server reset"
                                );
                            }
                            updated_raw_input.clear();
                            updated_raw_input.push_str(&text);
                            fresh_append_after_server_reset = true;
                        }
                        raw_input = updated_raw_input;
                        selection_index = 0;

                        let recovered = if let Some(selected) =
                            Self::select_candidate(&candidates, selection_index)
                        {
                            let previous_preview = preview.clone();
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview = selected.text.clone();
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            if fresh_append_after_server_reset {
                                render_local_text!();
                            } else {
                                self.shift_start(&previous_preview, &selected.text)?;
                            }
                            self.sync_candidate_window_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                None,
                                true,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                None,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            true
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "shrink_text returned empty composition"
                            );
                            false
                        } else {
                            true
                        };

                        if recovered {
                            Self::flush_pending_learning_commits(
                                &mut ipc_service,
                                &mut pending_learning_commits,
                            );
                            transition = CompositionState::Composing;
                        }
                    }
                    ClientAction::ShrinkTextRaw(text) => {
                        fixed_prefix.clear();
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        let mut updated_raw_input =
                            Self::current_raw_input_suffix(&raw_input, corresponding_count);
                        updated_raw_input.push_str(text);

                        let session_changed_before_shrink = ipc_service
                            .take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            );
                        let shrunk_candidates = if session_changed_before_shrink {
                            Candidates::default()
                        } else {
                            ipc_service.shrink_text(corresponding_count)?
                        };
                        let mut fresh_append_after_server_reset = session_changed_before_shrink
                            || shrunk_candidates.is_empty_composition();
                        if fresh_append_after_server_reset {
                            let reset_reason = if session_changed_before_shrink {
                                "server session changed before shrink_text_raw"
                            } else {
                                "shrink_text_raw returned empty composition before append"
                            };
                            reset_stale_composition_before_fresh_append!(reset_reason);
                            updated_raw_input.clear();
                            updated_raw_input.push_str(text);
                        }
                        candidates = ipc_service
                            .append_text_with_context(text.clone(), &shrunk_candidates)?;
                        if ipc_service.take_server_reset_recovered() {
                            if !fresh_append_after_server_reset {
                                reset_stale_composition_before_fresh_append!(
                                    "shrink_text_raw append recovered after server reset"
                                );
                            }
                            updated_raw_input.clear();
                            updated_raw_input.push_str(text);
                            fresh_append_after_server_reset = true;
                        }
                        raw_input = updated_raw_input;
                        selection_index = 0;

                        let recovered = if let Some(selected) =
                            Self::select_candidate(&candidates, selection_index)
                        {
                            let previous_preview = preview.clone();
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview = selected.text.clone();
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            if fresh_append_after_server_reset {
                                render_local_text!();
                            } else {
                                self.shift_start(&previous_preview, &selected.text)?;
                            }
                            self.sync_candidate_window_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                None,
                                true,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                None,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            true
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "shrink_text_raw returned empty composition"
                            );
                            false
                        } else {
                            true
                        };

                        if recovered {
                            Self::flush_pending_learning_commits(
                                &mut ipc_service,
                                &mut pending_learning_commits,
                            );
                            transition = CompositionState::Composing;
                        }
                    }
                    ClientAction::ShrinkTextDirect(text) => {
                        fixed_prefix.clear();
                        Self::clear_clause_caches(
                            &mut clause_snapshots,
                            &mut future_clause_snapshots,
                            &mut ipc_service,
                            &candidates,
                        )?;
                        current_clause_is_split_derived = false;
                        current_clause_is_direct_split_remainder = false;
                        current_clause_is_pending_remainder = false;
                        current_clause_has_split_left_neighbor = false;
                        current_clause_right_boundary_displacement = 0;
                        current_clause_right_boundary_origin = None;
                        current_clause_split_group_id = None;
                        current_clause_consumed_prefix_restore = None;
                        current_clause_remainder_origin = None;
                        let mut updated_raw_input =
                            Self::current_raw_input_suffix(&raw_input, corresponding_count);
                        updated_raw_input.push_str(text);

                        let session_changed_before_shrink = ipc_service
                            .take_server_reset_recovered()
                            && Self::has_client_composition_state(
                                &raw_input,
                                &preview,
                                &suffix,
                                &fixed_prefix,
                                &candidates,
                            );
                        let shrunk_candidates = if session_changed_before_shrink {
                            Candidates::default()
                        } else {
                            ipc_service.shrink_text(corresponding_count)?
                        };
                        let mut fresh_append_after_server_reset = session_changed_before_shrink
                            || shrunk_candidates.is_empty_composition();
                        if fresh_append_after_server_reset {
                            let reset_reason = if session_changed_before_shrink {
                                "server session changed before shrink_text_direct"
                            } else {
                                "shrink_text_direct returned empty composition before append"
                            };
                            reset_stale_composition_before_fresh_append!(reset_reason);
                            updated_raw_input.clear();
                            updated_raw_input.push_str(text);
                        }
                        candidates = ipc_service
                            .append_text_direct_with_context(text.clone(), &shrunk_candidates)?;
                        if ipc_service.take_server_reset_recovered() {
                            if !fresh_append_after_server_reset {
                                reset_stale_composition_before_fresh_append!(
                                    "shrink_text_direct append recovered after server reset"
                                );
                            }
                            updated_raw_input.clear();
                            updated_raw_input.push_str(text);
                            fresh_append_after_server_reset = true;
                        }
                        raw_input = updated_raw_input;
                        selection_index = 0;

                        let recovered = if let Some(selected) =
                            Self::select_candidate(&candidates, selection_index)
                        {
                            let previous_preview = preview.clone();
                            selection_index = selected.index;
                            corresponding_count = selected.corresponding_count;
                            preview = selected.text.clone();
                            suffix = selected.sub_text.clone();
                            raw_hiragana = selected.hiragana;

                            if fresh_append_after_server_reset {
                                render_local_text!();
                            } else {
                                self.shift_start(&previous_preview, &selected.text)?;
                            }
                            self.sync_candidate_window_update(
                                &mut ipc_service,
                                &candidates,
                                selection_index,
                                None,
                                true,
                                Self::live_conversion_reading_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                                None,
                                Self::live_conversion_reading_vertical_adjustment_for_update(
                                    app_config,
                                    &candidates,
                                    &transition,
                                ),
                            )?;
                            true
                        } else if candidates.is_empty_composition() {
                            reset_after_empty_server_composition!(
                                "shrink_text_direct returned empty composition"
                            );
                            false
                        } else {
                            true
                        };

                        if recovered {
                            Self::flush_pending_learning_commits(
                                &mut ipc_service,
                                &mut pending_learning_commits,
                            );
                            transition = CompositionState::Composing;
                        }
                    }
                    ClientAction::SetTemporaryLatin(is_temporary_latin) => {
                        temporary_latin = *is_temporary_latin;
                        if !temporary_latin {
                            temporary_latin_shift_pending = false;
                        }
                    }
                    ClientAction::SetTemporaryLatinShiftPending(is_shift_pending) => {
                        temporary_latin_shift_pending = *is_shift_pending;
                    }
                    ClientAction::SetTextWithType(set_type) => {
                        let clause_raw_input = Self::current_clause_raw_input_preview(
                            &raw_input,
                            corresponding_count,
                            &future_clause_snapshots,
                        );
                        let clause_raw_hiragana = Self::current_clause_raw_hiragana_preview(
                            &raw_hiragana,
                            corresponding_count,
                            &future_clause_snapshots,
                        );
                        let converted_clause = Self::converted_clause_preview_text(
                            set_type,
                            &clause_raw_input,
                            &clause_raw_hiragana,
                        );

                        preview = Self::merge_preview_with_prefix(&fixed_prefix, &converted_clause);
                        Self::remember_explicit_script_choice(&mut candidates, &converted_clause);
                        Self::sync_clause_snapshot_suffixes(
                            &mut clause_snapshots,
                            &preview,
                            &suffix,
                        );
                        // Explicit F6-F10 conversion must keep the requested script.
                        self.set_text(&preview, &suffix)?;
                    }
                }
                if app_config.general.experimental_mixed_input
                    && Self::edit_requires_canonical_input(action)
                    && candidates.canonical_raw_input.is_none()
                {
                    // A styled interior edit cannot be reconstructed from a
                    // local append prediction. Preserve/replay the key instead
                    // of treating failed canonical extraction like legacy data.
                    ipc_service.require_server_recovery("missing_canonical_input_after_edit");
                    return Err(ipc_service.recovery_pending_error());
                }
                Self::reconcile_canonical_input_after_edit(action, &candidates, &mut raw_input);
                if yield_after_preview
                    && matches!(action, ClientAction::CommitPreviewAndAppend { .. })
                {
                    let remaining_deferred = deferred_action_suffix(actions, action_index + 1);
                    persist_local_state_move!(remaining_deferred);
                    IMEState::set_ipc_service(ipc_service)?;
                    return Ok(());
                }
                if action_index + 1 < actions.len() {
                    persist_local_state!();
                }
            }

            persist_local_state_move!(Vec::new());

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
