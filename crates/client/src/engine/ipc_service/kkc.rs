use super::{
    client_performance_start, current_or_next_request_id,
    recovery::{
        is_ipc_deadline, is_ipc_permission_denied, preserve_recovery_error, CompositionOperation,
        InputLedger, NonIdempotentEditAttempt, NonIdempotentEditRecovery,
    },
    Candidates, ClauseSnapshotOperation, IPCService, ReconversionResult, TextRemoval,
    INPUT_RPC_DEADLINE, INPUT_STYLE_DIRECT, INPUT_STYLE_ROMAN2KANA, LEARNING_RPC_DEADLINE,
    STATE_RPC_DEADLINE,
};
use shared::proto::StartReconversionRequest;
use std::sync::atomic::Ordering;

// implement methods to interact with kkc server
impl IPCService {
    fn candidates_from_composing_text(
        &self,
        composing_text: Option<shared::proto::ComposingText>,
    ) -> anyhow::Result<Candidates> {
        if let Some(composing_text) = composing_text {
            Ok(Candidates {
                context_epoch: self.candidate_context_epoch(),
                explicit_selection: None,
                texts: composing_text
                    .suggestions
                    .iter()
                    .map(|s| s.text.clone())
                    .collect(),
                sub_texts: composing_text
                    .suggestions
                    .iter()
                    .map(|s| s.subtext.clone())
                    .collect(),
                hiragana: composing_text.hiragana,
                corresponding_count: composing_text
                    .suggestions
                    .iter()
                    .map(|s| s.corresponding_count)
                    .collect(),
                candidate_ids: composing_text
                    .suggestions
                    .iter()
                    .map(|s| s.candidate_id)
                    .collect(),
                canonical_raw_input: None,
            })
        } else {
            anyhow::bail!("composing_text is None");
        }
    }

    fn send_append_text(
        &mut self,
        text: &str,
        input_style: i32,
        request_id: u64,
    ) -> anyhow::Result<shared::proto::AppendTextResponse> {
        let mut request = tonic::Request::new(shared::proto::AppendTextRequest {
            text_to_append: text.to_string(),
            input_style,
            request_id,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);

        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "append_text",
            INPUT_RPC_DEADLINE,
            self.azookey_client.append_text(request),
        );
        let response = response?;
        let response = response.into_inner();
        self.observe_server_session("append_text", response.server_session_id);
        self.record_successful_append(text, input_style);
        Ok(response)
    }

    fn send_remove_text(&mut self, request_id: u64) -> anyhow::Result<TextRemoval> {
        let mut request = tonic::Request::new(shared::proto::RemoveTextRequest { request_id });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "remove_text",
            INPUT_RPC_DEADLINE,
            self.azookey_client.remove_text(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("remove_text", response.server_session_id);
        let Some(raw_input) = response.raw_input else {
            // A server built before raw-input synchronization cannot provide
            // enough information to keep mapped romaji deletion coherent.
            // Reconstruct on the current server instead of treating protobuf's
            // absent scalar as an empty composition.
            Self::mark_server_recovery_required(&self.recovery, "remove_text_missing_raw_input");
            return Err(preserve_recovery_error(anyhow::anyhow!(
                "remove_text response did not include canonical raw input"
            )));
        };
        self.record_successful_remove();
        Ok(TextRemoval {
            candidates: self.candidates_from_composing_text(response.composing_text)?,
            raw_input,
        })
    }

    fn send_clear_text(&mut self, request_id: u64) -> anyhow::Result<()> {
        let mut request = tonic::Request::new(shared::proto::ClearTextRequest { request_id });
        request.set_timeout(STATE_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "clear_text",
            STATE_RPC_DEADLINE,
            self.azookey_client.clear_text(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("clear_text", response.server_session_id);
        self.clear_input_ledger();
        Ok(())
    }

    fn send_start_reconversion(
        &mut self,
        surface: &str,
        request_id: u64,
    ) -> anyhow::Result<Option<ReconversionResult>> {
        let mut request = tonic::Request::new(StartReconversionRequest {
            surface: surface.to_string(),
            request_id,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "start_reconversion",
            INPUT_RPC_DEADLINE,
            self.azookey_client.start_reconversion(request),
        )?
        .into_inner();
        self.observe_server_session("start_reconversion", response.server_session_id);
        if !response.applied {
            return Ok(None);
        }
        let candidates = self.candidates_from_composing_text(response.composing_text)?;
        self.replace_input_ledger_direct(&candidates.hiragana);
        // This absolute response fully describes the composition on the observed
        // server session, so an older idle-session change must not cancel the new
        // reconversion when its first backend-dependent action is processed.
        self.server_reset_recovered = false;
        Ok(Some(ReconversionResult {
            candidates,
            selection_index: response.selection_index,
        }))
    }

    fn send_commit_learning_candidate(
        &mut self,
        candidate_id: u64,
        commit_kind: i32,
        request_id: u64,
    ) -> anyhow::Result<()> {
        let mut request = tonic::Request::new(shared::proto::CommitLearningCandidateRequest {
            candidate_id,
            commit_kind,
            request_id,
        });
        request.set_timeout(LEARNING_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "commit_learning_candidate",
            LEARNING_RPC_DEADLINE,
            self.azookey_client.commit_learning_candidate(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("commit_learning_candidate", response.server_session_id);
        Ok(())
    }

    fn send_commit_learning_candidates(
        &mut self,
        commits: &[(u64, i32)],
        request_id: u64,
        clear_text: bool,
    ) -> anyhow::Result<(u32, bool)> {
        let mut request = tonic::Request::new(shared::proto::CommitLearningCandidatesRequest {
            commits: commits
                .iter()
                .map(
                    |(candidate_id, commit_kind)| shared::proto::LearningCandidateCommit {
                        candidate_id: *candidate_id,
                        commit_kind: *commit_kind,
                    },
                )
                .collect(),
            request_id,
            clear_text,
        });
        request.set_timeout(LEARNING_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "commit_learning_candidates",
            LEARNING_RPC_DEADLINE,
            self.azookey_client.commit_learning_candidates(request),
        )?
        .into_inner();
        self.observe_server_session("commit_learning_candidates", response.server_session_id);
        Ok((response.committed_count, response.text_cleared))
    }

    fn send_shrink_text(&mut self, offset: i32, request_id: u64) -> anyhow::Result<Candidates> {
        let mut request =
            tonic::Request::new(shared::proto::ShrinkTextRequest { offset, request_id });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "shrink_text",
            INPUT_RPC_DEADLINE,
            self.azookey_client.shrink_text(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("shrink_text", response.server_session_id);
        self.record_clause_operation(CompositionOperation::Shrink(offset));
        let mut candidates = self.candidates_from_composing_text(response.composing_text)?;
        candidates.canonical_raw_input = response.raw_input;
        Ok(candidates)
    }

    pub(super) fn send_advance_clause(
        &mut self,
        offset: i32,
        selected_candidate_id: u64,
        request_id: u64,
    ) -> anyhow::Result<crate::engine::composition::ClauseAdvance> {
        let mut request = tonic::Request::new(shared::proto::AdvanceClauseRequest {
            offset,
            request_id,
            selected_candidate_id,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "advance_clause",
            INPUT_RPC_DEADLINE,
            self.azookey_client.advance_clause(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("advance_clause", response.server_session_id);
        self.record_clause_operation(CompositionOperation::Snapshot(
            ClauseSnapshotOperation::Push,
        ));
        self.record_clause_operation(CompositionOperation::Shrink(offset));
        let shrunk = self.candidates_from_composing_text(response.shrunk_text)?;
        let navigation = self.candidates_from_composing_text(response.navigation_text)?;
        let raw_input = if response.raw_input.is_empty() && !navigation.hiragana.is_empty() {
            crate::engine::composition::ClauseAdvanceRawInput::Unavailable
        } else {
            crate::engine::composition::ClauseAdvanceRawInput::Verified(response.raw_input)
        };
        Ok(crate::engine::composition::ClauseAdvance {
            shrunk,
            navigation,
            raw_input,
        })
    }

    fn send_prepare_future_clauses(
        &mut self,
        initial_offset: i32,
        initial_selected_candidate_id: u64,
        request_id: u64,
        leave_at_last: bool,
    ) -> anyhow::Result<(Vec<crate::engine::composition::ClauseAdvance>, bool)> {
        let mut request = tonic::Request::new(shared::proto::PrepareFutureClausesRequest {
            initial_offset,
            request_id,
            leave_at_last,
            initial_selected_candidate_id,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "prepare_future_clauses",
            INPUT_RPC_DEADLINE,
            self.azookey_client.prepare_future_clauses(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("prepare_future_clauses", response.server_session_id);
        let completed = response.completed;
        let advances = response
            .advances
            .into_iter()
            .map(|advance| {
                Ok(crate::engine::composition::ClauseAdvance {
                    shrunk: self.candidates_from_composing_text(advance.shrunk_text)?,
                    navigation: self.candidates_from_composing_text(advance.navigation_text)?,
                    raw_input: crate::engine::composition::ClauseAdvanceRawInput::Unverified,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        if leave_at_last && completed {
            let mut offset = initial_offset;
            for advance in &advances {
                self.record_clause_operation(CompositionOperation::Snapshot(
                    ClauseSnapshotOperation::Push,
                ));
                self.record_clause_operation(CompositionOperation::Shrink(offset));
                offset = advance
                    .navigation
                    .corresponding_count
                    .first()
                    .copied()
                    .unwrap_or(0);
            }
        }
        Ok((advances, completed))
    }

    fn send_move_cursor(&mut self, offset: i32, request_id: u64) -> anyhow::Result<Candidates> {
        self.send_move_cursor_at_boundary(offset, None, request_id)
    }

    fn send_move_cursor_at_boundary(
        &mut self,
        offset: i32,
        required_input_count: Option<i32>,
        request_id: u64,
    ) -> anyhow::Result<Candidates> {
        let mut request = tonic::Request::new(shared::proto::MoveCursorRequest {
            offset,
            request_id,
            required_input_count,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "move_cursor",
            INPUT_RPC_DEADLINE,
            self.azookey_client.move_cursor(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("move_cursor", response.server_session_id);
        self.record_successful_move(offset);
        self.candidates_from_composing_text(response.composing_text)
    }

    pub(super) fn send_adjust_clause_boundary(
        &mut self,
        current_input_count: i32,
        direction: i32,
        expected_raw_input: &str,
        request_id: u64,
    ) -> anyhow::Result<crate::engine::composition::ClauseBoundaryAdjustment> {
        let mut request = tonic::Request::new(shared::proto::AdjustClauseBoundaryRequest {
            current_input_count,
            direction,
            request_id,
            expected_raw_input: expected_raw_input.to_string(),
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "adjust_clause_boundary",
            INPUT_RPC_DEADLINE,
            self.azookey_client.adjust_clause_boundary(request),
        )?
        .into_inner();
        self.observe_server_session("adjust_clause_boundary", response.server_session_id);
        if !response.applied {
            return Ok(crate::engine::composition::ClauseBoundaryAdjustment::skipped());
        }

        let candidates = self.candidates_from_composing_text(response.composing_text)?;
        if candidates.texts.is_empty()
            || !candidates
                .corresponding_count
                .contains(&response.adjusted_input_count)
        {
            anyhow::bail!(
                "adjust_clause_boundary returned no candidate for input boundary {}",
                response.adjusted_input_count
            );
        }

        // Record the server's actual movement, not a locally predicted kana/raw
        // delta. Replaying it keeps styled English boundaries and the caret.
        self.record_successful_move(response.cursor_offset);
        Ok(
            crate::engine::composition::ClauseBoundaryAdjustment::applied(
                candidates,
                response.adjusted_input_count,
            ),
        )
    }

    pub(super) fn send_update_composition_snapshot(
        &mut self,
        operation: ClauseSnapshotOperation,
        selected_candidate_id: u64,
        request_id: u64,
    ) -> anyhow::Result<()> {
        let mut request = tonic::Request::new(shared::proto::UpdateCompositionSnapshotRequest {
            operation: operation.proto_value(),
            request_id,
            selected_candidate_id,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "update_composition_snapshot",
            INPUT_RPC_DEADLINE,
            self.azookey_client.update_composition_snapshot(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("update_composition_snapshot", response.server_session_id);
        self.record_clause_operation(CompositionOperation::Snapshot(operation));
        Ok(())
    }

    fn send_set_context(
        &mut self,
        context: &str,
        right_context: &str,
        request_id: u64,
    ) -> anyhow::Result<()> {
        let mut request = tonic::Request::new(shared::proto::SetContextRequest {
            context: context.to_string(),
            request_id,
            right_context: right_context.to_string(),
        });
        request.set_timeout(STATE_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "set_context",
            STATE_RPC_DEADLINE,
            self.azookey_client.set_context(request),
        )?;
        let response = response.into_inner();
        self.observe_server_session("set_context", response.server_session_id);
        self.recovery.context_epoch.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub(super) fn send_replace_composition(
        &mut self,
        input_ledger: &InputLedger,
        request_id: u64,
    ) -> anyhow::Result<Candidates> {
        let operations = input_ledger
            .operations
            .iter()
            .map(|operation| match operation {
                CompositionOperation::Append { text, input_style } => {
                    shared::proto::CompositionOperation {
                        kind: shared::proto::CompositionOperationKind::Append as i32,
                        text: text.clone(),
                        input_style: *input_style,
                        cursor_offset: 0,
                    }
                }
                CompositionOperation::Remove => shared::proto::CompositionOperation {
                    kind: shared::proto::CompositionOperationKind::Remove as i32,
                    text: String::new(),
                    input_style: INPUT_STYLE_ROMAN2KANA,
                    cursor_offset: 0,
                },
                CompositionOperation::MoveCursor(cursor_offset) => {
                    shared::proto::CompositionOperation {
                        kind: shared::proto::CompositionOperationKind::MoveCursor as i32,
                        text: String::new(),
                        input_style: INPUT_STYLE_ROMAN2KANA,
                        cursor_offset: *cursor_offset,
                    }
                }
                CompositionOperation::Shrink(offset) => shared::proto::CompositionOperation {
                    kind: shared::proto::CompositionOperationKind::Shrink as i32,
                    cursor_offset: *offset,
                    ..Default::default()
                },
                CompositionOperation::Snapshot(operation) => shared::proto::CompositionOperation {
                    kind: match operation {
                        ClauseSnapshotOperation::Clear => {
                            shared::proto::CompositionOperationKind::SnapshotClear
                        }
                        ClauseSnapshotOperation::Push => {
                            shared::proto::CompositionOperationKind::SnapshotPush
                        }
                        ClauseSnapshotOperation::Pop => {
                            shared::proto::CompositionOperationKind::SnapshotPop
                        }
                    } as i32,
                    ..Default::default()
                },
            })
            .collect();
        let mut request = tonic::Request::new(shared::proto::ReplaceCompositionRequest {
            operations,
            request_id,
        });
        request.set_timeout(INPUT_RPC_DEADLINE);
        let response = Self::block_on_server_rpc(
            self.runtime.as_ref(),
            &self.recovery,
            "replace_composition",
            INPUT_RPC_DEADLINE,
            self.azookey_client.replace_composition(request),
        )?
        .into_inner();
        self.observe_server_session("replace_composition", response.server_session_id);
        self.recovery.context_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            *ledger = input_ledger.clone();
        }
        let mut candidates = self.candidates_from_composing_text(response.composing_text)?;
        candidates.canonical_raw_input = response.raw_input;
        Ok(candidates)
    }

    #[tracing::instrument]
    pub fn append_text(&mut self, text: String) -> anyhow::Result<Candidates> {
        self.append_text_with_style(text, INPUT_STYLE_ROMAN2KANA)
    }

    #[tracing::instrument]
    pub fn append_text_with_context(
        &mut self,
        text: String,
        previous_candidates: &Candidates,
    ) -> anyhow::Result<Candidates> {
        self.append_text_with_style_and_context(
            text,
            INPUT_STYLE_ROMAN2KANA,
            Some(previous_candidates),
        )
    }

    #[tracing::instrument]
    pub fn append_text_direct(&mut self, text: String) -> anyhow::Result<Candidates> {
        self.append_text_with_style(text, INPUT_STYLE_DIRECT)
    }

    #[tracing::instrument]
    pub fn append_text_direct_with_context(
        &mut self,
        text: String,
        previous_candidates: &Candidates,
    ) -> anyhow::Result<Candidates> {
        self.append_text_with_style_and_context(text, INPUT_STYLE_DIRECT, Some(previous_candidates))
    }

    #[tracing::instrument]
    fn append_text_with_style(
        &mut self,
        text: String,
        input_style: i32,
    ) -> anyhow::Result<Candidates> {
        self.append_text_with_style_and_context(text, input_style, None)
    }

    #[tracing::instrument]
    fn append_text_with_style_and_context(
        &mut self,
        text: String,
        input_style: i32,
        previous_candidates: Option<&Candidates>,
    ) -> anyhow::Result<Candidates> {
        if text.is_empty() {
            if let Some(candidates) = previous_candidates {
                // Empty AppendText is a claim-free handshake, not a candidate refresh.
                // A partial commit already received the remaining candidates from ShrinkText.
                return Ok(candidates.clone());
            }
        }

        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let input_len = performance_start.map(|_| text.chars().count());
        let send = |this: &mut Self| this.send_append_text(&text, input_style, request_id);

        let response = match send(self) {
            Ok(response) => response,
            Err(first_error) => {
                if !Self::should_reconnect_rpc_error(&first_error) {
                    tracing::warn!(
                        "append_text failed without immediate replay (style={input_style}, text_len={}): {first_error:?}",
                        text.chars().count()
                    );
                    return Err(first_error);
                }
                tracing::warn!(
                    "append_text first attempt failed (style={input_style}, text_len={}), reconnecting IPC: {first_error:?}",
                    text.chars().count()
                );

                let reconnect = if text.is_empty() {
                    // The initialization handshake must stay claim-free even
                    // after a disconnect while another transport owns input.
                    self.reconnect_transport()
                } else {
                    self.reconnect()
                };
                match reconnect {
                    Ok(()) => {
                        tracing::info!("append_text IPC reconnect succeeded (style={input_style})");
                    }
                    Err(reconnect_error) => {
                        tracing::error!(
                            "append_text IPC reconnect failed (style={input_style}): {reconnect_error:?}"
                        );
                        self.log_client_performance_from_start(
                            performance_start,
                            request_id,
                            "append_text",
                            "rpc_total",
                            || {
                                let input_len = input_len.unwrap_or_default();
                                format!(
                                    "status=error;phase=reconnect;input_len={input_len};input_style={input_style}"
                                )
                            },
                        );
                        return Err(reconnect_error);
                    }
                }

                // The old input ledger survived the ambiguous failure and has
                // now been replaced absolutely. Append the new input once.
                send(self).map_err(|error| self.defer_failed_reconnect("append_text", error))?
            }
        };
        let mut candidates = self.candidates_from_composing_text(response.composing_text)?;
        candidates.canonical_raw_input = response.raw_input;
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "append_text",
            "rpc_total",
            || {
                let input_len = input_len.unwrap_or_default();
                format!("status=success;input_len={input_len};input_style={input_style}")
            },
        );
        Ok(candidates)
    }

    #[tracing::instrument]
    pub fn remove_text(&mut self) -> anyhow::Result<TextRemoval> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = self.run_non_idempotent_edit_with_reconnect("remove_text", |this| {
            this.send_remove_text(request_id)
        });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "remove_text",
            "rpc_total",
            || match &result {
                Ok((_, recovery)) => {
                    format!("status=success;recovery={}", recovery.log_value())
                }
                Err(error) => format!("status=error;error={error:?}"),
            },
        );
        result.map(|(removal, _)| removal)
    }

    #[tracing::instrument]
    pub fn clear_text(&mut self) -> anyhow::Result<()> {
        // Shared by all IPC clones: ClearText also clears the server context.
        self.recovery.context_epoch.fetch_add(1, Ordering::AcqRel);
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result =
            self.run_rpc_with_reconnect("clear_text", |this| this.send_clear_text(request_id));
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "clear_text",
            "rpc_total",
            || match &result {
                Ok(((), retried)) => format!("status=success;retry={retried}"),
                Err(error) => format!("status=error;error={error:?}"),
            },
        );
        match result {
            Ok(((), _)) => Ok(()),
            Err(error) if is_ipc_deadline(&error) => {
                // Clear is an absolute, idempotent desired state. The timeout
                // already requested a server restart, whose fresh process is
                // empty, so let the client finish clearing its own preedit.
                tracing::warn!(
                    ?error,
                    "Treating timed-out clear_text as best-effort success"
                );
                self.clear_input_ledger();
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    #[tracing::instrument(skip(self, surface))]
    pub(crate) fn start_reconversion(
        &mut self,
        surface: &str,
    ) -> anyhow::Result<Option<ReconversionResult>> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = self.run_rpc_with_reconnect("start_reconversion", |this| {
            this.send_start_reconversion(surface, request_id)
        });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "start_reconversion",
            "rpc_total",
            || match &result {
                Ok((Some(reconversion), retried)) => format!(
                    "status=success;retry={retried};surface_len={};suggestions={}",
                    surface.chars().count(),
                    reconversion.candidates.texts.len()
                ),
                Ok((None, retried)) => format!(
                    "status=unsupported;retry={retried};surface_len={}",
                    surface.chars().count()
                ),
                Err(error) => format!(
                    "status=error;surface_len={};error={error:?}",
                    surface.chars().count()
                ),
            },
        );
        result.map(|(value, _)| value)
    }

    #[tracing::instrument]
    pub fn commit_learning_candidate(
        &mut self,
        candidate_id: u64,
        commit_kind: i32,
    ) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        // Learning is an external side effect and the server has no dedupe
        // ledger. Never replay it after an ambiguous failure.
        let result = self.send_commit_learning_candidate(candidate_id, commit_kind, request_id);
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "commit_learning_candidate",
            "rpc_total",
            || match &result {
                Ok(()) => {
                    format!(
                        "status=success;retry=false;candidate_id={candidate_id};commit_kind={commit_kind}"
                    )
                }
                Err(error) => {
                    format!(
                        "status=error;candidate_id={candidate_id};commit_kind={commit_kind};error={error:?}"
                    )
                }
            },
        );
        result
    }

    #[tracing::instrument(skip(self, commits))]
    pub fn commit_learning_candidates(&mut self, commits: &[(u64, i32)]) -> anyhow::Result<()> {
        if commits.is_empty() {
            return Ok(());
        }

        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        // Learning is an external side effect and the server has no dedupe
        // ledger. Never replay a batch after an ambiguous failure.
        let result = self.send_commit_learning_candidates(commits, request_id, false);
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "commit_learning_candidates",
            "rpc_total",
            || match &result {
                Ok((committed_count, _)) => format!(
                    "status=success;retry=false;clear_text=false;requested_count={};committed_count={committed_count}",
                    commits.len()
                ),
                Err(error) => format!(
                    "status=error;clear_text=false;requested_count={};error={error:?}",
                    commits.len()
                ),
            },
        );
        match result {
            Ok((committed_count, _)) => {
                if usize::try_from(committed_count).unwrap_or_default() != commits.len() {
                    tracing::warn!(
                        requested_count = commits.len(),
                        committed_count,
                        "Some conversion learning candidates were not committed"
                    );
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    #[tracing::instrument(skip(self, commits))]
    pub fn commit_learning_candidates_and_clear_text(
        &mut self,
        commits: &[(u64, i32)],
    ) -> anyhow::Result<()> {
        if commits.is_empty() {
            return self.clear_text();
        }

        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        // Learning is an external side effect and the server has no dedupe
        // ledger. Never replay the learning batch on failure; fall back to
        // idempotent ClearText instead.
        let result = self.send_commit_learning_candidates(commits, request_id, true);
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "commit_learning_candidates",
            "rpc_total",
            || match &result {
                Ok((committed_count, text_cleared)) => format!(
                    "status=success;retry=false;clear_text=true;text_cleared={text_cleared};requested_count={};committed_count={committed_count}",
                    commits.len()
                ),
                Err(error) => format!(
                    "status=error;clear_text=true;requested_count={};error={error:?}",
                    commits.len()
                ),
            },
        );
        match result {
            Ok((committed_count, text_cleared)) => {
                if usize::try_from(committed_count).unwrap_or_default() != commits.len() {
                    tracing::warn!(
                        requested_count = commits.len(),
                        committed_count,
                        "Some conversion learning candidates were not committed"
                    );
                }
                if text_cleared {
                    // Mirror ClearText side effects across all IPC clones.
                    self.recovery.context_epoch.fetch_add(1, Ordering::AcqRel);
                    self.clear_input_ledger();
                    Ok(())
                } else {
                    self.clear_text()
                }
            }
            Err(error) if is_ipc_deadline(&error) => {
                // The timeout already requested a server restart, whose fresh process
                // is empty. Do not send a second blocking ClearText RPC or advance the
                // recovery generation a second time.
                tracing::warn!(
                    ?error,
                    candidate_count = commits.len(),
                    "Treating timed-out commit_learning_candidates_and_clear_text as best-effort clear"
                );
                self.recovery.context_epoch.fetch_add(1, Ordering::AcqRel);
                self.clear_input_ledger();
                Ok(())
            }
            Err(error) if is_ipc_permission_denied(&error) => Err(error),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    candidate_count = commits.len(),
                    "Failed to commit conversion learning candidates; falling back to clear_text"
                );
                self.clear_text()
            }
        }
    }

    #[tracing::instrument]
    pub fn shrink_text(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = self.run_non_idempotent_edit_with_reconnect("shrink_text", |this| {
            this.send_shrink_text(offset, request_id)
        });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "shrink_text",
            "rpc_total",
            || match &result {
                Ok((_, recovery)) => format!(
                    "status=success;recovery={};offset={offset}",
                    recovery.log_value()
                ),
                Err(error) => format!("status=error;offset={offset};error={error:?}"),
            },
        );
        let (candidates, _) = result?;
        Ok(candidates)
    }

    #[tracing::instrument]
    pub(crate) fn advance_clause(
        &mut self,
        offset: i32,
        selected_candidate_id: u64,
    ) -> anyhow::Result<crate::engine::composition::ClauseAdvance> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = self.run_non_idempotent_edit_with_reconnect("advance_clause", |this| {
            this.send_advance_clause(offset, selected_candidate_id, request_id)
        });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "advance_clause",
            "rpc_total",
            || match &result {
                Ok((_, recovery)) => format!(
                    "status=success;recovery={};offset={offset}",
                    recovery.log_value()
                ),
                Err(error) => format!("status=error;offset={offset};error={error:?}"),
            },
        );
        result.map(|(advance, _)| advance)
    }

    #[tracing::instrument(skip(self, previous_candidates))]
    pub(crate) fn prepare_future_clauses(
        &mut self,
        initial_offset: i32,
        previous_candidates: &Candidates,
        initial_selected_candidate_id: u64,
        leave_at_last: bool,
    ) -> anyhow::Result<(Vec<crate::engine::composition::ClauseAdvance>, bool)> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = if leave_at_last {
            self.send_prepare_future_clauses(
                initial_offset,
                initial_selected_candidate_id,
                request_id,
                true,
            )
            .map_err(|error| {
                if Self::should_reconnect_rpc_error(&error) {
                    Self::mark_server_recovery_required(
                        &self.recovery,
                        "prepare_future_clauses_to_last_failed",
                    );
                    preserve_recovery_error(error)
                } else {
                    error
                }
            })
            .and_then(|prepared| {
                if self.take_server_reset_recovered() {
                    Self::mark_server_recovery_required(
                        &self.recovery,
                        "prepare_future_clauses_to_last_session_change",
                    );
                    Err(preserve_recovery_error(anyhow::anyhow!(
                        "prepare_future_clauses_to_last reached a different server session"
                    )))
                } else {
                    Ok(prepared)
                }
            })
        } else {
            self.run_rpc_with_reconnect("prepare_future_clauses", |this| {
                this.send_prepare_future_clauses(
                    initial_offset,
                    initial_selected_candidate_id,
                    request_id,
                    false,
                )
            })
            .map_err(|error| {
                if Self::should_reconnect_rpc_error(&error) {
                    Self::mark_server_recovery_required(
                        &self.recovery,
                        "prepare_future_clauses_reconnect_failed",
                    );
                    preserve_recovery_error(error)
                } else {
                    error
                }
            })
            .and_then(|(prepared, reconnected)| {
                if self.take_server_reset_recovered() {
                    Self::mark_server_recovery_required(
                        &self.recovery,
                        "prepare_future_clauses_session_change",
                    );
                    return Err(preserve_recovery_error(anyhow::anyhow!(
                        "prepare_future_clauses reached a different server session"
                    )));
                }

                if reconnected {
                    let refreshed = self.send_move_cursor(0, request_id).map_err(|error| {
                        self.defer_failed_reconnect("prepare_future_clauses_refresh", error)
                    })?;
                    if !Self::prepare_future_clauses_reconnect_state_is_valid(
                        previous_candidates,
                        &refreshed,
                    ) {
                        Self::mark_server_recovery_required(
                            &self.recovery,
                            "prepare_future_clauses_state_mismatch",
                        );
                        return Err(preserve_recovery_error(anyhow::anyhow!(
                            "prepare_future_clauses composition changed after reconnect"
                        )));
                    }
                }

                Ok(prepared)
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "prepare_future_clauses",
            "rpc_total",
            || match &result {
                Ok((advances, completed)) => format!(
                    "status=success;initial_offset={initial_offset};advance_count={};leave_at_last={leave_at_last};completed={completed}",
                    advances.len(),
                ),
                Err(error) => {
                    format!("status=error;initial_offset={initial_offset};leave_at_last={leave_at_last};error={error:?}")
                }
            },
        );
        result
    }

    #[tracing::instrument]
    pub fn move_cursor(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = self.run_non_idempotent_edit_with_reconnect("move_cursor", |this| {
            this.send_move_cursor(offset, request_id)
        });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "move_cursor",
            "rpc_total",
            || match &result {
                Ok((_, recovery)) => format!(
                    "status=success;recovery={};offset={offset}",
                    recovery.log_value()
                ),
                Err(error) => format!("status=error;offset={offset};error={error:?}"),
            },
        );
        let (candidates, _) = result?;
        Ok(candidates)
    }

    #[tracing::instrument(skip(self, previous_candidates))]
    pub(crate) fn adjust_clause_boundary(
        &mut self,
        current_input_count: i32,
        direction: i32,
        expected_raw_input: &str,
        previous_candidates: &Candidates,
    ) -> anyhow::Result<crate::engine::composition::ClauseBoundaryAdjustment> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result = self
            .run_rpc_with_reconnect("adjust_clause_boundary", |this| {
                this.send_adjust_clause_boundary(
                    current_input_count,
                    direction,
                    expected_raw_input,
                    request_id,
                )
            })
            .and_then(|(adjustment, reconnected)| {
                if reconnected
                    && adjustment.adjusted_input_count.is_some()
                    && !previous_candidates.hiragana.is_empty()
                    && adjustment.candidates.hiragana != previous_candidates.hiragana
                {
                    anyhow::bail!(
                        "adjust_clause_boundary reconnected into an unrelated composition"
                    );
                }
                Ok(adjustment)
            });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "adjust_clause_boundary",
            "rpc_total",
            || match &result {
                Ok(adjustment) => format!(
                    "status=success;current_input_count={current_input_count};expected_input_count={};direction={direction};applied={};adjusted_input_count={}",
                    expected_raw_input.chars().count(),
                    adjustment.adjusted_input_count.is_some(),
                    adjustment
                        .adjusted_input_count
                        .map(|count| count.to_string())
                        .unwrap_or_else(|| "-".to_string())
                ),
                Err(error) => format!(
                    "status=error;current_input_count={current_input_count};expected_input_count={};direction={direction};error={error:?}",
                    expected_raw_input.chars().count()
                ),
            },
        );
        result
    }

    #[tracing::instrument(skip(self, _previous_candidates))]
    pub(crate) fn update_composition_snapshot(
        &mut self,
        operation: ClauseSnapshotOperation,
        _previous_candidates: &Candidates,
        selected_candidate_id: u64,
    ) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let first_attempt =
            self.send_update_composition_snapshot(operation, selected_candidate_id, request_id);
        let result: anyhow::Result<NonIdempotentEditRecovery> =
            (|| match Self::classify_non_idempotent_edit_attempt(
                "update_composition_snapshot",
                first_attempt,
            )? {
                NonIdempotentEditAttempt::Completed(()) => Ok(NonIdempotentEditRecovery::None),
                NonIdempotentEditAttempt::ReconnectAndRefresh(first_error) => {
                    self.reconnect().map_err(|reconnect_error| {
                        tracing::error!(
                            ?first_error,
                            ?reconnect_error,
                            "composition snapshot reconnect failed"
                        );
                        reconnect_error
                    })?;

                    if operation != ClauseSnapshotOperation::Clear {
                        // ReplaceComposition cannot rebuild the server snapshot
                        // stack or its candidate IDs. Never report a lost Pop as
                        // successful against the newly empty snapshot stack.
                        self.require_server_recovery("reconnect_lost_snapshots");
                        return Err(self.recovery_pending_error());
                    }
                    self.send_update_composition_snapshot(operation, 0, request_id)
                        .map_err(|error| {
                            self.defer_failed_reconnect("update_composition_snapshot", error)
                        })?;
                    Ok(NonIdempotentEditRecovery::RetriedAfterReconstruction)
                }
            })();
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "update_composition_snapshot",
            "rpc_total",
            || match &result {
                Ok(recovery) => format!(
                    "status=success;operation={operation:?};recovery={}",
                    recovery.log_value()
                ),
                Err(error) => {
                    format!("status=error;operation={operation:?};error={error:?}")
                }
            },
        );
        result.map(|_| ())
    }

    pub(crate) fn candidate_context_epoch(&self) -> u64 {
        self.recovery.context_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn refresh_context_candidates(
        &mut self,
        input_count: i32,
    ) -> anyhow::Result<Candidates> {
        let request_id = current_or_next_request_id();
        self.run_rpc_with_reconnect("refresh_context_candidates", |this| {
            this.send_move_cursor_at_boundary(0, Some(input_count), request_id)
        })
        .map(|(candidates, _)| candidates)
    }

    pub fn set_context(&mut self, context: String, right_context: String) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let context_len = performance_start.map(|_| context.chars().count());
        let result = self.run_rpc_with_reconnect("set_context", |this| {
            this.send_set_context(&context, &right_context, request_id)
        });
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "set_context",
            "rpc_total",
            || {
                let context_len = context_len.unwrap_or_default();
                match &result {
                    Ok(((), retried)) => {
                        format!("status=success;retry={retried};context_len={context_len}")
                    }
                    Err(error) => {
                        format!("status=error;context_len={context_len};error={error:?}")
                    }
                }
            },
        );

        result.map(|((), _)| ())
    }
}
