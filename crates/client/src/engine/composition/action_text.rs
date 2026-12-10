use super::{
    action_executor::{ActionExecState, ActionStep},
    CompositionState,
};
use crate::engine::{
    client_action::{PreviewInputKind, SetTextType},
    input_mode::InputMode,
    ipc_service::Candidates,
    state::IMEState,
};
use crate::tsf::factory::TextServiceFactory;
use anyhow::{Context, Result};

impl<'a> ActionExecState<'a> {
    pub(super) fn exec_commit_preview_and_append(
        &mut self,
        action_index: usize,
        committed: &str,
        text: &str,
        kind: &PreviewInputKind,
        next_temporary_latin: &bool,
    ) -> Result<ActionStep> {
        let text = if *kind == PreviewInputKind::Romaji && self.mode == InputMode::Kana {
            TextServiceFactory::resolve_symbol_input_text_with_lookup(
                "",
                text,
                self.app_config,
                self.romaji_lookup,
            )
            .unwrap_or_else(|| text.to_owned())
        } else {
            text.to_owned()
        };
        TextServiceFactory::flush_pending_learning_commits_and_clear_text(
            &mut self.ipc_service,
            &mut self.pending_learning_commits,
        )?;
        // ClearText also clears context. Capture the document
        // before this composition, then add the frozen selected
        // display, rather than a recovery-generated candidate.
        IMEState::set_ipc_service(self.ipc_service.clone())?;
        self.service.update_context_for_preview_continuation(
            &format!("{}{}", self.service.preview, self.service.suffix),
            committed,
        )?;
        self.ipc_service = IMEState::ipc_service()?.context("ipc_service is None")?;
        let next_candidates = if *kind == PreviewInputKind::Direct {
            self.ipc_service
                .append_text_direct_with_context(text.clone(), &Candidates::default())?
        } else {
            self.ipc_service
                .append_text_with_context(text.clone(), &Candidates::default())?
        };
        if self.app_config.general.experimental_mixed_input
            && next_candidates.canonical_raw_input.is_none()
        {
            self.ipc_service
                .require_server_recovery("missing_canonical_input_after_preview");
            return Err(self.ipc_service.recovery_pending_error());
        }
        let Some(selected) = TextServiceFactory::select_candidate(&next_candidates, 0) else {
            self.ipc_service
                .require_server_recovery("missing_candidate_after_preview");
            return Err(self.ipc_service.recovery_pending_error());
        };
        // Clear/Append may have observed a replacement server.
        // Its new input is authoritative now; a later ordinary
        // append must not reset this valid live TSF composition.
        self.ipc_service.take_server_reset_recovered();
        let next_preview = if self.app_config.general.jev_conversion && !next_temporary_latin {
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
        self.service
            .commit_preview_and_continue(committed, &following)?;
        {
            let mut service = self.service.borrow_mut()?;
            service.native_preview_commit_generation =
                service.native_preview_commit_generation.wrapping_add(1);
        }

        self.selection_index = selected.index;
        self.corresponding_count = selected.corresponding_count;
        self.temporary_latin = *next_temporary_latin;
        self.temporary_latin_shift_pending = false;
        self.reconversion_original = None;
        self.preview = next_preview;
        self.suffix = selected.sub_text;
        self.raw_hiragana = selected.hiragana;
        self.raw_input = next_candidates.canonical_raw_input.clone().unwrap_or(text);
        self.candidates = next_candidates;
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
        // A later UI/IPC failure must not replay an already
        // committed prefix. Recover from the new input identity.
        self.persist_local_state()?;
        *self.failed_action_index = action_index + 1;
        *self.failed_ledger_snapshot = Some(self.ipc_service.input_ledger_snapshot());
        self.service.sync_candidate_window_after_text_update(
            &mut self.ipc_service,
            &self.candidates,
            self.selection_index,
            self.app_config,
            &self.transition,
        )?;

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_append_text(&mut self, text: &str) -> Result<ActionStep> {
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        let resolved_symbol_text = match self.mode {
            InputMode::Kana => TextServiceFactory::resolve_symbol_input_text_with_lookup(
                &self.raw_input,
                text,
                self.app_config,
                self.romaji_lookup,
            ),
            InputMode::Latin => None,
        };
        let text = match self.mode {
            InputMode::Kana => resolved_symbol_text.unwrap_or_else(|| text.to_string()),
            InputMode::Latin => text.to_string(),
        };

        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        let appended_candidates = self
            .ipc_service
            .append_text_with_context(text.to_owned(), &self.candidates)?;
        let session_changed = self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            );
        let server_reset_recovered = session_changed
            || TextServiceFactory::append_result_indicates_server_reset(
                &self.raw_input,
                &self.candidates,
                &text,
                &appended_candidates,
            );
        self.candidates = appended_candidates;
        if server_reset_recovered {
            self.reset_stale_composition_before_fresh_append(
                "append_text recovered after server reset",
            )?;
            self.selection_index = 0;
        }
        self.raw_input.push_str(&text);
        if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;
            self.preview =
                TextServiceFactory::merge_preview_with_prefix(&self.fixed_prefix, &selected.text);
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            self.render_local_text()?;
            self.service.sync_candidate_window_after_text_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                self.app_config,
                &self.transition,
            )?;
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition("append_text returned empty composition")?;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_append_text_raw(&mut self, text: &str) -> Result<ActionStep> {
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        let appended_candidates = self
            .ipc_service
            .append_text_with_context(text.to_owned(), &self.candidates)?;
        let session_changed = self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            );
        let server_reset_recovered = session_changed
            || TextServiceFactory::append_result_indicates_server_reset(
                &self.raw_input,
                &self.candidates,
                text,
                &appended_candidates,
            );
        self.candidates = appended_candidates;
        if server_reset_recovered {
            self.reset_stale_composition_before_fresh_append(
                "append_text_raw recovered after server reset",
            )?;
            self.selection_index = 0;
        }
        self.raw_input.push_str(text);
        if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;
            self.preview =
                TextServiceFactory::merge_preview_with_prefix(&self.fixed_prefix, &selected.text);
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            self.render_local_text()?;
            self.service.sync_candidate_window_after_text_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                self.app_config,
                &self.transition,
            )?;
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition(
                "append_text_raw returned empty composition",
            )?;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_append_text_direct(&mut self, text: &str) -> Result<ActionStep> {
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        let appended_candidates = self
            .ipc_service
            .append_text_direct_with_context(text.to_owned(), &self.candidates)?;
        let session_changed = self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            );
        let server_reset_recovered = session_changed
            || TextServiceFactory::append_result_indicates_server_reset(
                &self.raw_input,
                &self.candidates,
                text,
                &appended_candidates,
            );
        self.candidates = appended_candidates;
        if server_reset_recovered {
            self.reset_stale_composition_before_fresh_append(
                "append_text_direct recovered after server reset",
            )?;
            self.selection_index = 0;
        }
        self.raw_input.push_str(text);
        if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;
            self.preview =
                TextServiceFactory::merge_preview_with_prefix(&self.fixed_prefix, &selected.text);
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            self.render_local_text()?;
            self.service.sync_candidate_window_after_text_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                self.app_config,
                &self.transition,
            )?;
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition(
                "append_text_direct returned empty composition",
            )?;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_commit_text_direct(&mut self, text: &str) -> Result<ActionStep> {
        // This action creates and ends a standalone TSF composition while the
        // logical state is already terminal. It must therefore own the final UI
        // reconciliation instead of relying on an earlier EndComposition.
        let service = self.service;
        let ipc_service = &mut self.ipc_service;
        let direct_commit_result = TextServiceFactory::run_terminal_action_cleanup(
            false,
            || {
                service.start_composition()?;
                service.set_text(text, "")?;
                service.end_composition()
            },
            || service.hide_candidate_window_ui(ipc_service),
        );
        // The direct commit attempts cleanup on both success and failure, so
        // the postamble no longer needs to recover the delegated ownership.
        *self.terminal_ui_cleanup_delegated_to_followup = false;
        direct_commit_result?;

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_restore_reconversion_original(&mut self) -> Result<ActionStep> {
        if let Some(original) = self.reconversion_original.as_deref() {
            self.service.set_text(original, "")?;
            self.preview = original.to_string();
            self.suffix.clear();
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_remove_text(&mut self, action_index: usize) -> Result<ActionStep> {
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        if self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            )
        {
            self.reset_after_empty_server_composition("server session changed before remove_text")?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        let removal = self.ipc_service.remove_text()?;
        self.raw_input = removal.raw_input;
        self.candidates = removal.candidates;
        if self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            )
        {
            self.reset_after_empty_server_composition(
                "remove_text detected server session change",
            )?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        if let Some(selected) = TextServiceFactory::select_candidate_for_remove_text_transition(
            &self.candidates,
            self.selection_index,
            &self.transition,
        ) {
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;

            self.preview =
                TextServiceFactory::merge_preview_with_prefix(&self.fixed_prefix, &selected.text);
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            self.render_local_text()?;
            self.service.sync_candidate_window_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                None,
                false,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                None,
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
        } else {
            // The requested final state is authoritative even if the server
            // returns stale non-empty candidates. Never materialize that stale
            // response back into TSF; close the composition from the local state.
            let committed_prefix = self.fixed_prefix.clone();
            let followup_owns_terminal_end =
                TextServiceFactory::followup_owns_terminal_end(self.actions, action_index);

            self.transition = CompositionState::None;
            self.selection_index = 0;
            self.corresponding_count = 0;
            self.temporary_latin = false;
            self.temporary_latin_shift_pending = false;
            self.suffix.clear();
            self.raw_input.clear();
            self.raw_hiragana.clear();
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

            // Hide before either TSF edit below can fail. This keeps the
            // candidate and ruby windows consistent with an empty document.
            let hide_delivery = self
                .service
                .hide_candidate_window_ui(&mut self.ipc_service)?;
            self.terminal_ui_cleanup_sent_at = hide_delivery.was_sent().then_some(action_index);
            if committed_prefix.is_empty() {
                self.service.set_text("", "")?;
            } else {
                self.service.set_text(&committed_prefix, "")?;
            }

            // A planned terminal removal is followed by EndComposition.
            // Let that single action own the TIP close and server clear so
            // a failed duplicate cleanup cannot replay over the next input.
            if !followup_owns_terminal_end {
                self.service.end_composition()?;
                self.ipc_service.clear_text()?;
            }

            self.preview.clear();
            self.fixed_prefix.clear();
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_shrink_text(&mut self, text: &str) -> Result<ActionStep> {
        self.fixed_prefix.clear();
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        let shrunk_raw_input =
            TextServiceFactory::current_raw_input_suffix(&self.raw_input, self.corresponding_count);
        let resolved_symbol_text = match self.mode {
            InputMode::Kana => TextServiceFactory::resolve_symbol_input_text_with_lookup(
                &shrunk_raw_input,
                text,
                self.app_config,
                self.romaji_lookup,
            ),
            InputMode::Latin => None,
        };
        let mut updated_raw_input = shrunk_raw_input.clone();
        updated_raw_input.push_str(text);

        let text = match self.mode {
            InputMode::Kana => resolved_symbol_text.unwrap_or_else(|| text.to_string()),
            InputMode::Latin => text.to_string(),
        };
        let session_changed_before_shrink = self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            );
        let shrunk_candidates = if session_changed_before_shrink {
            Candidates::default()
        } else {
            self.ipc_service.shrink_text(self.corresponding_count)?
        };
        let mut fresh_append_after_server_reset =
            session_changed_before_shrink || shrunk_candidates.is_empty_composition();
        if fresh_append_after_server_reset {
            let reset_reason = if session_changed_before_shrink {
                "server session changed before shrink_text"
            } else {
                "shrink_text returned empty composition before append"
            };
            self.reset_stale_composition_before_fresh_append(reset_reason)?;
            updated_raw_input.clear();
            updated_raw_input.push_str(&text);
        }
        self.candidates = self
            .ipc_service
            .append_text_with_context(text.to_owned(), &shrunk_candidates)?;
        if self.ipc_service.take_server_reset_recovered() {
            if !fresh_append_after_server_reset {
                self.reset_stale_composition_before_fresh_append(
                    "shrink_text append recovered after server reset",
                )?;
            }
            updated_raw_input.clear();
            updated_raw_input.push_str(&text);
            fresh_append_after_server_reset = true;
        }
        self.raw_input = updated_raw_input;
        self.selection_index = 0;

        let recovered = if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            let previous_preview = self.preview.clone();
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;
            self.preview = selected.text.clone();
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            if fresh_append_after_server_reset {
                self.render_local_text()?;
            } else {
                self.service
                    .shift_start(&previous_preview, &selected.text)?;
            }
            self.service.sync_candidate_window_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                None,
                true,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                None,
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
            true
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition("shrink_text returned empty composition")?;
            false
        } else {
            true
        };

        if recovered {
            TextServiceFactory::flush_pending_learning_commits(
                &mut self.ipc_service,
                &mut self.pending_learning_commits,
            );
            self.transition = CompositionState::Composing;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_shrink_text_raw(&mut self, text: &str) -> Result<ActionStep> {
        self.fixed_prefix.clear();
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        let mut updated_raw_input =
            TextServiceFactory::current_raw_input_suffix(&self.raw_input, self.corresponding_count);
        updated_raw_input.push_str(text);

        let session_changed_before_shrink = self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            );
        let shrunk_candidates = if session_changed_before_shrink {
            Candidates::default()
        } else {
            self.ipc_service.shrink_text(self.corresponding_count)?
        };
        let mut fresh_append_after_server_reset =
            session_changed_before_shrink || shrunk_candidates.is_empty_composition();
        if fresh_append_after_server_reset {
            let reset_reason = if session_changed_before_shrink {
                "server session changed before shrink_text_raw"
            } else {
                "shrink_text_raw returned empty composition before append"
            };
            self.reset_stale_composition_before_fresh_append(reset_reason)?;
            updated_raw_input.clear();
            updated_raw_input.push_str(text);
        }
        self.candidates = self
            .ipc_service
            .append_text_with_context(text.to_owned(), &shrunk_candidates)?;
        if self.ipc_service.take_server_reset_recovered() {
            if !fresh_append_after_server_reset {
                self.reset_stale_composition_before_fresh_append(
                    "shrink_text_raw append recovered after server reset",
                )?;
            }
            updated_raw_input.clear();
            updated_raw_input.push_str(text);
            fresh_append_after_server_reset = true;
        }
        self.raw_input = updated_raw_input;
        self.selection_index = 0;

        let recovered = if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            let previous_preview = self.preview.clone();
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;
            self.preview = selected.text.clone();
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            if fresh_append_after_server_reset {
                self.render_local_text()?;
            } else {
                self.service
                    .shift_start(&previous_preview, &selected.text)?;
            }
            self.service.sync_candidate_window_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                None,
                true,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                None,
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
            true
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition(
                "shrink_text_raw returned empty composition",
            )?;
            false
        } else {
            true
        };

        if recovered {
            TextServiceFactory::flush_pending_learning_commits(
                &mut self.ipc_service,
                &mut self.pending_learning_commits,
            );
            self.transition = CompositionState::Composing;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_shrink_text_direct(&mut self, text: &str) -> Result<ActionStep> {
        self.fixed_prefix.clear();
        TextServiceFactory::clear_clause_caches(
            &mut self.clause_snapshots,
            &mut self.future_clause_snapshots,
            &mut self.ipc_service,
            &self.candidates,
        )?;
        self.current_clause_is_split_derived = false;
        self.current_clause_is_direct_split_remainder = false;
        self.current_clause_is_pending_remainder = false;
        self.current_clause_has_split_left_neighbor = false;
        self.current_clause_right_boundary_displacement = 0;
        self.current_clause_right_boundary_origin = None;
        self.current_clause_split_group_id = None;
        self.current_clause_consumed_prefix_restore = None;
        self.current_clause_remainder_origin = None;
        let mut updated_raw_input =
            TextServiceFactory::current_raw_input_suffix(&self.raw_input, self.corresponding_count);
        updated_raw_input.push_str(text);

        let session_changed_before_shrink = self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            );
        let shrunk_candidates = if session_changed_before_shrink {
            Candidates::default()
        } else {
            self.ipc_service.shrink_text(self.corresponding_count)?
        };
        let mut fresh_append_after_server_reset =
            session_changed_before_shrink || shrunk_candidates.is_empty_composition();
        if fresh_append_after_server_reset {
            let reset_reason = if session_changed_before_shrink {
                "server session changed before shrink_text_direct"
            } else {
                "shrink_text_direct returned empty composition before append"
            };
            self.reset_stale_composition_before_fresh_append(reset_reason)?;
            updated_raw_input.clear();
            updated_raw_input.push_str(text);
        }
        self.candidates = self
            .ipc_service
            .append_text_direct_with_context(text.to_owned(), &shrunk_candidates)?;
        if self.ipc_service.take_server_reset_recovered() {
            if !fresh_append_after_server_reset {
                self.reset_stale_composition_before_fresh_append(
                    "shrink_text_direct append recovered after server reset",
                )?;
            }
            updated_raw_input.clear();
            updated_raw_input.push_str(text);
            fresh_append_after_server_reset = true;
        }
        self.raw_input = updated_raw_input;
        self.selection_index = 0;

        let recovered = if let Some(selected) =
            TextServiceFactory::select_candidate(&self.candidates, self.selection_index)
        {
            let previous_preview = self.preview.clone();
            self.selection_index = selected.index;
            self.corresponding_count = selected.corresponding_count;
            self.preview = selected.text.clone();
            self.suffix = selected.sub_text.clone();
            self.raw_hiragana = selected.hiragana;

            if fresh_append_after_server_reset {
                self.render_local_text()?;
            } else {
                self.service
                    .shift_start(&previous_preview, &selected.text)?;
            }
            self.service.sync_candidate_window_update(
                &mut self.ipc_service,
                &self.candidates,
                self.selection_index,
                None,
                true,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                None,
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
            true
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition(
                "shrink_text_direct returned empty composition",
            )?;
            false
        } else {
            true
        };

        if recovered {
            TextServiceFactory::flush_pending_learning_commits(
                &mut self.ipc_service,
                &mut self.pending_learning_commits,
            );
            self.transition = CompositionState::Composing;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_set_text_with_type(&mut self, set_type: &SetTextType) -> Result<ActionStep> {
        let clause_raw_input = TextServiceFactory::current_clause_raw_input_preview(
            &self.raw_input,
            self.corresponding_count,
            &self.future_clause_snapshots,
        );
        let clause_raw_hiragana = TextServiceFactory::current_clause_raw_hiragana_preview(
            &self.raw_hiragana,
            self.corresponding_count,
            &self.future_clause_snapshots,
        );
        let converted_clause = TextServiceFactory::converted_clause_preview_text(
            set_type,
            &clause_raw_input,
            &clause_raw_hiragana,
        );

        self.preview =
            TextServiceFactory::merge_preview_with_prefix(&self.fixed_prefix, &converted_clause);
        TextServiceFactory::remember_explicit_script_choice(
            &mut self.candidates,
            &converted_clause,
        );
        TextServiceFactory::sync_clause_snapshot_suffixes(
            &mut self.clause_snapshots,
            &self.preview,
            &self.suffix,
        );
        // Explicit F6-F10 conversion must keep the requested script.
        self.service.set_text(&self.preview, &self.suffix)?;

        Ok(ActionStep::Done)
    }
}
