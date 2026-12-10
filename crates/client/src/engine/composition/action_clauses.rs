use super::{
    action_executor::{ActionExecState, ActionStep},
    ClauseCommand, ClauseState, ClauseTransitionInput,
};
use crate::engine::client_action::{ClientAction, SetSelectionType};
use crate::tsf::factory::TextServiceFactory;
use anyhow::Result;

impl<'a> ActionExecState<'a> {
    pub(super) fn exec_move_cursor(&mut self, offset: &i32) -> Result<ActionStep> {
        if self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            )
        {
            self.reset_after_empty_server_composition("server session changed before move_cursor")?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        self.candidates = self.ipc_service.move_cursor(*offset)?;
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
                "move_cursor detected server session change",
            )?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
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
        } else if self.candidates.is_empty_composition() {
            self.reset_after_empty_server_composition("move_cursor returned empty composition")?;
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_ensure_clause_navigation_ready(
        &mut self,
        action: &ClientAction,
        action_index: usize,
        prepare_future_clauses: &bool,
    ) -> Result<ActionStep> {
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
                "server session changed before clause_navigation_ready",
            )?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        TextServiceFactory::log_clause_action_state(
            "before",
            action,
            &self.preview,
            &self.suffix,
            &self.raw_input,
            &self.raw_hiragana,
            &self.fixed_prefix,
            self.corresponding_count,
            self.selection_index,
            &self.candidates,
            &self.clause_snapshots,
            &self.future_clause_snapshots,
        );
        let effect = {
            let mut state = ClauseState::from_composition_parts(
                &mut self.preview,
                &mut self.suffix,
                &mut self.raw_input,
                &mut self.raw_hiragana,
                &mut self.fixed_prefix,
                &mut self.corresponding_count,
                &mut self.selection_index,
                &mut self.candidates,
                &mut self.clause_snapshots,
                &mut self.future_clause_snapshots,
                &mut self.current_clause_is_split_derived,
                &mut self.current_clause_is_direct_split_remainder,
                &mut self.current_clause_is_pending_remainder,
                &mut self.current_clause_has_split_left_neighbor,
                &mut self.current_clause_right_boundary_displacement,
                &mut self.current_clause_right_boundary_origin,
                &mut self.current_clause_split_group_id,
                &mut self.current_clause_consumed_prefix_restore,
                &mut self.current_clause_remainder_origin,
                &mut self.next_split_group_id,
            );
            let clause_transition = ClauseState::transition_with_backend(
                &mut state,
                ClauseCommand::StartClauseNavigation,
                ClauseTransitionInput {
                    prepare_future_clauses: *prepare_future_clauses,
                    ..ClauseTransitionInput::default()
                },
                &mut self.ipc_service,
            )?;
            let effect = clause_transition.effect;
            ClauseState::write_back(state);
            effect
        };

        if effect.server_reset {
            self.reset_after_empty_server_composition(
                "clause_navigation_ready returned empty composition",
            )?;
        } else if effect.applied {
            let action_values = self
                .actions
                .iter()
                .map(|deferred| deferred.action.clone())
                .collect::<Vec<_>>();
            let defer_ui_sync = TextServiceFactory::should_defer_clause_navigation_ready_sync(
                &action_values,
                action_index,
            );
            let ready_ui_sync = TextServiceFactory::clause_navigation_ready_ui_sync(effect);
            if defer_ui_sync {
                self.deferred_clause_navigation_ready_ui_sync = ready_ui_sync;
                TextServiceFactory::log_clause_action_state(
                    "defer",
                    action,
                    &self.preview,
                    &self.suffix,
                    &self.raw_input,
                    &self.raw_hiragana,
                    &self.fixed_prefix,
                    self.corresponding_count,
                    self.selection_index,
                    &self.candidates,
                    &self.clause_snapshots,
                    &self.future_clause_snapshots,
                );
                self.persist_local_state()?;
                return Ok(ActionStep::Continue);
            }

            self.service.sync_clause_action_ui(
                &self.preview,
                &self.suffix,
                &self.candidates,
                self.selection_index,
                &mut self.ipc_service,
                ready_ui_sync.and_then(|sync| sync.visible),
                effect.update_pos,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                ready_ui_sync.and_then(|sync| sync.visible),
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
            TextServiceFactory::log_clause_action_state(
                "after",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        } else {
            TextServiceFactory::log_clause_action_state(
                "skip",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_move_clause(
        &mut self,
        action: &ClientAction,
        action_index: usize,
        direction: &i32,
    ) -> Result<ActionStep> {
        // Ctrl+Enter rewinds before committing. Intermediate TSF writes in
        // this callback can erase the IMM32 host's partial-result string;
        // ShrinkText owns the final document and candidate-window update.
        let defer_commit_ui_sync =
            TextServiceFactory::followup_owns_partial_commit_ui(self.actions, action_index);
        if self.ipc_service.take_server_reset_recovered()
            && TextServiceFactory::has_client_composition_state(
                &self.raw_input,
                &self.preview,
                &self.suffix,
                &self.fixed_prefix,
                &self.candidates,
            )
        {
            self.reset_after_empty_server_composition("server session changed before move_clause")?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        TextServiceFactory::log_clause_action_state(
            "before",
            action,
            &self.preview,
            &self.suffix,
            &self.raw_input,
            &self.raw_hiragana,
            &self.fixed_prefix,
            self.corresponding_count,
            self.selection_index,
            &self.candidates,
            &self.clause_snapshots,
            &self.future_clause_snapshots,
        );
        let effect = {
            let mut state = ClauseState::from_composition_parts(
                &mut self.preview,
                &mut self.suffix,
                &mut self.raw_input,
                &mut self.raw_hiragana,
                &mut self.fixed_prefix,
                &mut self.corresponding_count,
                &mut self.selection_index,
                &mut self.candidates,
                &mut self.clause_snapshots,
                &mut self.future_clause_snapshots,
                &mut self.current_clause_is_split_derived,
                &mut self.current_clause_is_direct_split_remainder,
                &mut self.current_clause_is_pending_remainder,
                &mut self.current_clause_has_split_left_neighbor,
                &mut self.current_clause_right_boundary_displacement,
                &mut self.current_clause_right_boundary_origin,
                &mut self.current_clause_split_group_id,
                &mut self.current_clause_consumed_prefix_restore,
                &mut self.current_clause_remainder_origin,
                &mut self.next_split_group_id,
            );
            let clause_transition = ClauseState::transition_with_backend(
                &mut state,
                ClauseCommand::MoveBy(*direction),
                ClauseTransitionInput::default(),
                &mut self.ipc_service,
            )?;
            let effect = clause_transition.effect;
            ClauseState::write_back(state);
            effect
        };

        let deferred_ready_ui_sync =
            TextServiceFactory::deferred_clause_navigation_ready_ui_sync_after_move(
                self.deferred_clause_navigation_ready_ui_sync.take(),
                effect,
            );
        if effect.server_reset
            || (self.ipc_service.take_server_reset_recovered()
                && TextServiceFactory::has_client_composition_state(
                    &self.raw_input,
                    &self.preview,
                    &self.suffix,
                    &self.fixed_prefix,
                    &self.candidates,
                ))
        {
            self.reset_after_empty_server_composition("move_clause detected server reset")?;
        } else if effect.applied && !defer_commit_ui_sync {
            self.service.sync_clause_action_ui(
                &self.preview,
                &self.suffix,
                &self.candidates,
                self.selection_index,
                &mut self.ipc_service,
                deferred_ready_ui_sync.and_then(|sync| sync.visible),
                effect.update_pos,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                deferred_ready_ui_sync.and_then(|sync| sync.visible),
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
            TextServiceFactory::log_clause_action_state(
                "after",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        } else if let Some(sync) = deferred_ready_ui_sync.filter(|_| !defer_commit_ui_sync) {
            self.service.sync_clause_action_ui(
                &self.preview,
                &self.suffix,
                &self.candidates,
                self.selection_index,
                &mut self.ipc_service,
                sync.visible,
                sync.update_pos,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                sync.visible,
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
            )?;
            TextServiceFactory::log_clause_action_state(
                "after-deferred",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        } else {
            TextServiceFactory::log_clause_action_state(
                "skip",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_adjust_boundary(
        &mut self,
        action: &ClientAction,
        direction: &i32,
    ) -> Result<ActionStep> {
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
                "server session changed before adjust_boundary",
            )?;
            self.persist_local_state()?;
            return Ok(ActionStep::Continue);
        }
        TextServiceFactory::log_clause_action_state(
            "before",
            action,
            &self.preview,
            &self.suffix,
            &self.raw_input,
            &self.raw_hiragana,
            &self.fixed_prefix,
            self.corresponding_count,
            self.selection_index,
            &self.candidates,
            &self.clause_snapshots,
            &self.future_clause_snapshots,
        );
        let effect = {
            let mut state = ClauseState::from_composition_parts(
                &mut self.preview,
                &mut self.suffix,
                &mut self.raw_input,
                &mut self.raw_hiragana,
                &mut self.fixed_prefix,
                &mut self.corresponding_count,
                &mut self.selection_index,
                &mut self.candidates,
                &mut self.clause_snapshots,
                &mut self.future_clause_snapshots,
                &mut self.current_clause_is_split_derived,
                &mut self.current_clause_is_direct_split_remainder,
                &mut self.current_clause_is_pending_remainder,
                &mut self.current_clause_has_split_left_neighbor,
                &mut self.current_clause_right_boundary_displacement,
                &mut self.current_clause_right_boundary_origin,
                &mut self.current_clause_split_group_id,
                &mut self.current_clause_consumed_prefix_restore,
                &mut self.current_clause_remainder_origin,
                &mut self.next_split_group_id,
            );
            let clause_transition = ClauseState::transition_with_backend(
                &mut state,
                ClauseCommand::AdjustBoundary(*direction),
                ClauseTransitionInput::default(),
                &mut self.ipc_service,
            )?;
            let effect = clause_transition.effect;
            ClauseState::write_back(state);
            effect
        };

        if effect.server_reset
            || (self.ipc_service.take_server_reset_recovered()
                && TextServiceFactory::has_client_composition_state(
                    &self.raw_input,
                    &self.preview,
                    &self.suffix,
                    &self.fixed_prefix,
                    &self.candidates,
                ))
        {
            self.reset_after_empty_server_composition("adjust_boundary detected server reset")?;
        } else if effect.applied {
            self.service.sync_clause_action_ui(
                &self.preview,
                &self.suffix,
                &self.candidates,
                self.selection_index,
                &mut self.ipc_service,
                None,
                effect.update_pos,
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
            TextServiceFactory::log_clause_action_state(
                "after",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        } else {
            TextServiceFactory::log_clause_action_state(
                "skip",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        }

        Ok(ActionStep::Done)
    }

    pub(super) fn exec_set_selection(
        &mut self,
        action: &ClientAction,
        selection: &SetSelectionType,
    ) -> Result<ActionStep> {
        TextServiceFactory::log_clause_action_state(
            "before",
            action,
            &self.preview,
            &self.suffix,
            &self.raw_input,
            &self.raw_hiragana,
            &self.fixed_prefix,
            self.corresponding_count,
            self.selection_index,
            &self.candidates,
            &self.clause_snapshots,
            &self.future_clause_snapshots,
        );
        let effect = {
            let mut state = ClauseState::from_composition_parts(
                &mut self.preview,
                &mut self.suffix,
                &mut self.raw_input,
                &mut self.raw_hiragana,
                &mut self.fixed_prefix,
                &mut self.corresponding_count,
                &mut self.selection_index,
                &mut self.candidates,
                &mut self.clause_snapshots,
                &mut self.future_clause_snapshots,
                &mut self.current_clause_is_split_derived,
                &mut self.current_clause_is_direct_split_remainder,
                &mut self.current_clause_is_pending_remainder,
                &mut self.current_clause_has_split_left_neighbor,
                &mut self.current_clause_right_boundary_displacement,
                &mut self.current_clause_right_boundary_origin,
                &mut self.current_clause_split_group_id,
                &mut self.current_clause_consumed_prefix_restore,
                &mut self.current_clause_remainder_origin,
                &mut self.next_split_group_id,
            );
            let clause_transition = ClauseState::transition_selection(
                &mut state,
                selection,
                self.reconversion_original.is_some(),
                &mut self.ipc_service,
            )?;
            let effect = clause_transition.effect;
            ClauseState::write_back(state);
            effect
        };

        if effect.applied {
            self.service.sync_candidate_selection_ui(
                &self.preview,
                &self.suffix,
                &self.candidates,
                self.selection_index,
                &mut self.ipc_service,
                TextServiceFactory::live_conversion_reading_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                TextServiceFactory::live_conversion_reading_vertical_adjustment_for_update(
                    self.app_config,
                    &self.candidates,
                    &self.transition,
                ),
                effect.update_pos,
            )?;
            TextServiceFactory::log_clause_action_state(
                "after",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        } else {
            TextServiceFactory::log_clause_action_state(
                "skip",
                action,
                &self.preview,
                &self.suffix,
                &self.raw_input,
                &self.raw_hiragana,
                &self.fixed_prefix,
                self.corresponding_count,
                self.selection_index,
                &self.candidates,
                &self.clause_snapshots,
                &self.future_clause_snapshots,
            );
        }

        Ok(ActionStep::Done)
    }
}
