use super::{CandidateSelection, ClauseSnapshot, ConsumedPrefixRestore, FutureClauseSnapshot};
#[cfg(test)]
use super::{
    ClauseActionBackend, ClauseActionEffect, ClauseActionStateMut, ClauseCommand, ClauseState,
    ClauseTransitionInput,
};
use crate::engine::client_action::ClientAction;
#[cfg(test)]
use crate::engine::client_action::SetSelectionType;
use crate::engine::client_action::SetTextType;
use crate::engine::full_width::to_fullwidth;
use crate::engine::full_width::to_halfwidth;
use crate::engine::ipc_service::Candidates;
use crate::engine::ipc_service::ClauseSnapshotOperation;
use crate::engine::ipc_service::IPCService;
use crate::engine::text_util::to_half_katakana;
use crate::engine::text_util::to_katakana;
use crate::trace::diagnostic_log;
use crate::trace::diagnostic_log_enabled;
use crate::tsf::factory::TextServiceFactory;
use anyhow::Result;
use std::sync::Arc;

impl TextServiceFactory {
    #[inline]
    fn split_at_char_count(value: &str, char_count: i32) -> (String, String) {
        let split_at = char_count.max(0) as usize;
        let mut prefix = String::new();
        let mut suffix = String::new();

        for (index, ch) in value.chars().enumerate() {
            if index < split_at {
                prefix.push(ch);
            } else {
                suffix.push(ch);
            }
        }

        (prefix, suffix)
    }

    #[inline]
    pub(super) fn display_override_set_type(
        current_preview: &str,
        fixed_prefix: &str,
        raw_input: &str,
        raw_hiragana: &str,
    ) -> Option<SetTextType> {
        let target_clause_preview = current_preview
            .strip_prefix(fixed_prefix)
            .unwrap_or(current_preview);
        let set_types = [
            SetTextType::Hiragana,
            SetTextType::Katakana,
            SetTextType::HalfKatakana,
            SetTextType::FullLatin,
            SetTextType::HalfLatin,
        ];

        for set_type in set_types {
            if Self::converted_clause_preview_text(&set_type, raw_input, raw_hiragana)
                != target_clause_preview
            {
                continue;
            }

            return Some(set_type);
        }

        None
    }

    #[inline]
    pub(super) fn display_override_split_for_selected_candidate(
        set_type: &SetTextType,
        raw_input: &str,
        raw_hiragana: &str,
        selected: &CandidateSelection,
        suffix_raw_input: Option<&str>,
        suffix_raw_hiragana: Option<&str>,
    ) -> (String, String) {
        let (clause_raw_input, suffix_raw_input) = suffix_raw_input
            .and_then(|suffix| {
                raw_input
                    .strip_suffix(suffix)
                    .map(|prefix| (prefix, suffix))
            })
            .map(|(prefix, suffix)| (prefix.to_string(), suffix.to_string()))
            .unwrap_or_else(|| Self::split_at_char_count(raw_input, selected.corresponding_count));
        let (clause_raw_hiragana, suffix_raw_hiragana) = suffix_raw_hiragana
            .and_then(|suffix| {
                raw_hiragana
                    .strip_suffix(suffix)
                    .map(|prefix| (prefix, suffix))
            })
            .map(|(prefix, suffix)| (prefix.to_string(), suffix.to_string()))
            .unwrap_or_else(|| {
                Self::split_at_char_count(raw_hiragana, selected.corresponding_count)
            });

        (
            Self::converted_clause_preview_text(set_type, &clause_raw_input, &clause_raw_hiragana),
            Self::converted_clause_preview_text(set_type, &suffix_raw_input, &suffix_raw_hiragana),
        )
    }

    #[inline]
    pub(super) fn candidate_splits_raw_input(
        selected: &CandidateSelection,
        raw_input: &str,
    ) -> bool {
        selected.corresponding_count > 0
            && selected.corresponding_count < raw_input.chars().count() as i32
            && !selected.sub_text.is_empty()
    }

    #[inline]
    pub(super) fn display_suffix_after_selected_clause(
        preview: &str,
        fixed_prefix: &str,
        current_suffix: &str,
        selected: &CandidateSelection,
    ) -> String {
        let current_preview = Self::current_clause_preview(preview, fixed_prefix);
        current_preview
            .strip_prefix(&selected.text)
            .or_else(|| current_suffix.strip_prefix(&selected.text))
            .map(str::to_string)
            .unwrap_or_else(|| selected.sub_text.clone())
    }

    #[inline]
    pub(super) fn merge_preview_with_prefix(fixed_prefix: &str, clause_preview: &str) -> String {
        if fixed_prefix.is_empty() {
            clause_preview.to_string()
        } else {
            format!("{fixed_prefix}{clause_preview}")
        }
    }

    #[inline]
    pub(super) fn current_clause_preview(preview: &str, fixed_prefix: &str) -> String {
        preview
            .strip_prefix(fixed_prefix)
            .unwrap_or(preview)
            .to_string()
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_clause_snapshot(
        preview: &str,
        suffix: &str,
        raw_input: &str,
        raw_hiragana: &str,
        fixed_prefix: &str,
        corresponding_count: i32,
        selection_index: i32,
        is_split_derived: bool,
        has_split_left_neighbor: bool,
        right_boundary_displacement: i32,
        right_boundary_origin: Option<Arc<FutureClauseSnapshot>>,
        candidates: &Candidates,
    ) -> ClauseSnapshot {
        ClauseSnapshot {
            preview: preview.to_string(),
            suffix: suffix.to_string(),
            raw_input: raw_input.to_string(),
            raw_hiragana: raw_hiragana.to_string(),
            fixed_prefix: fixed_prefix.to_string(),
            corresponding_count,
            selection_index,
            is_split_derived,
            is_direct_split_remainder: false,
            is_pending_remainder: false,
            has_split_left_neighbor,
            right_boundary_displacement,
            right_boundary_origin,
            split_group_id: None,
            candidates: candidates.clone(),
            consumed_prefix_restore: None,
            remainder_origin: None,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_future_clause_snapshot(
        preview: &str,
        suffix: &str,
        raw_input: &str,
        raw_hiragana: &str,
        fixed_prefix: &str,
        corresponding_count: i32,
        selection_index: i32,
        candidates: &Candidates,
    ) -> FutureClauseSnapshot {
        let selected =
            Self::select_candidate(candidates, selection_index).unwrap_or(CandidateSelection {
                index: selection_index.max(0),
                text: Self::current_clause_preview(preview, fixed_prefix),
                sub_text: suffix.to_string(),
                hiragana: raw_hiragana.to_string(),
                corresponding_count,
                candidate_id: 0,
            });

        FutureClauseSnapshot {
            clause_preview: Self::current_clause_preview(preview, fixed_prefix),
            suffix: suffix.to_string(),
            raw_input: raw_input.to_string(),
            raw_hiragana: raw_hiragana.to_string(),
            is_conservative: false,
            corresponding_count,
            selection_index: selected.index,
            is_split_derived: false,
            is_direct_split_remainder: false,
            is_pending_remainder: false,
            has_split_left_neighbor: false,
            right_boundary_displacement: 0,
            right_boundary_origin: None,
            split_group_id: None,
            selected_text: selected.text.clone(),
            selected_sub_text: selected.sub_text.clone(),
            candidates: candidates.clone(),
            consumed_prefix_restore: None,
            remainder_origin: None,
        }
    }

    #[inline]
    pub(super) fn build_conservative_future_clause_snapshot(
        clause_preview: &str,
        suffix: &str,
        raw_input: &str,
        raw_hiragana: &str,
        corresponding_count: i32,
    ) -> FutureClauseSnapshot {
        let candidates = Candidates {
            context_epoch: 0,
            explicit_selection: None,
            texts: vec![clause_preview.to_string()],
            sub_texts: vec![suffix.to_string()],
            hiragana: raw_hiragana.to_string(),
            corresponding_count: vec![corresponding_count],
            candidate_ids: vec![0],
            canonical_raw_input: None,
        };
        FutureClauseSnapshot {
            clause_preview: clause_preview.to_string(),
            suffix: suffix.to_string(),
            raw_input: raw_input.to_string(),
            raw_hiragana: raw_hiragana.to_string(),
            is_conservative: true,
            corresponding_count,
            selection_index: 0,
            is_split_derived: true,
            is_direct_split_remainder: true,
            is_pending_remainder: false,
            has_split_left_neighbor: true,
            right_boundary_displacement: 0,
            right_boundary_origin: None,
            split_group_id: None,
            selected_text: clause_preview.to_string(),
            selected_sub_text: suffix.to_string(),
            candidates,
            consumed_prefix_restore: None,
            remainder_origin: None,
        }
    }

    #[inline]
    pub(super) fn future_clause_display(snapshot: &FutureClauseSnapshot) -> String {
        format!("{}{}", snapshot.clause_preview, snapshot.suffix)
    }

    #[inline]
    pub(super) fn future_snapshot_origin(snapshot: &FutureClauseSnapshot) -> Arc<str> {
        snapshot
            .remainder_origin
            .clone()
            .or_else(|| {
                snapshot
                    .consumed_prefix_restore
                    .as_deref()
                    .map(Self::future_snapshot_origin)
            })
            .or_else(|| {
                snapshot
                    .right_boundary_origin
                    .as_deref()
                    .map(Self::future_snapshot_origin)
            })
            .unwrap_or_else(|| Arc::from(snapshot.raw_input.as_str()))
    }

    #[inline]
    pub(super) fn clause_texts_for_log(
        preview: &str,
        fixed_prefix: &str,
        clause_snapshots: &[ClauseSnapshot],
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        let mut clauses = clause_snapshots
            .iter()
            .map(|snapshot| Self::current_clause_preview(&snapshot.preview, &snapshot.fixed_prefix))
            .collect::<Vec<_>>();

        if !preview.is_empty() {
            clauses.push(Self::current_clause_preview(preview, fixed_prefix));
        }

        clauses.extend(
            future_clause_snapshots
                .iter()
                .rev()
                .map(|snapshot| snapshot.clause_preview.clone()),
        );

        clauses.join(" / ")
    }

    #[inline]
    pub(super) fn clause_raw_preview(
        raw_hiragana: &str,
        next_raw_hiragana: Option<&str>,
        corresponding_count: i32,
    ) -> String {
        next_raw_hiragana
            .and_then(|next_raw| raw_hiragana.strip_suffix(next_raw))
            .filter(|prefix| !prefix.is_empty())
            .map(|prefix| prefix.to_string())
            .unwrap_or_else(|| {
                raw_hiragana
                    .chars()
                    .take(corresponding_count.max(0) as usize)
                    .collect()
            })
    }

    #[inline]
    fn clause_raw_input_preview(
        raw_input: &str,
        next_raw_input: Option<&str>,
        corresponding_count: i32,
    ) -> String {
        next_raw_input
            .and_then(|next_raw| raw_input.strip_suffix(next_raw))
            .filter(|prefix| !prefix.is_empty())
            .map(|prefix| prefix.to_string())
            .unwrap_or_else(|| {
                raw_input
                    .chars()
                    .take(corresponding_count.max(0) as usize)
                    .collect()
            })
    }

    #[inline]
    pub(super) fn current_clause_raw_input_preview(
        raw_input: &str,
        corresponding_count: i32,
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        Self::clause_raw_input_preview(
            raw_input,
            future_clause_snapshots
                .last()
                .map(|snapshot| snapshot.raw_input.as_str()),
            corresponding_count,
        )
    }

    #[inline]
    pub(super) fn current_clause_raw_hiragana_preview(
        raw_hiragana: &str,
        corresponding_count: i32,
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        Self::clause_raw_preview(
            raw_hiragana,
            future_clause_snapshots
                .last()
                .map(|snapshot| snapshot.raw_hiragana.as_str()),
            corresponding_count,
        )
    }

    #[inline]
    pub(super) fn converted_clause_preview_text(
        set_type: &SetTextType,
        raw_input: &str,
        raw_hiragana: &str,
    ) -> String {
        match set_type {
            SetTextType::Hiragana => raw_hiragana.to_string(),
            SetTextType::Katakana => to_katakana(raw_hiragana),
            SetTextType::HalfKatakana => to_half_katakana(raw_hiragana),
            SetTextType::FullLatin => to_fullwidth(raw_input, true),
            SetTextType::HalfLatin => to_halfwidth(raw_input),
        }
    }

    #[inline]
    pub(super) fn clause_raw_texts_for_log(
        raw_hiragana: &str,
        corresponding_count: i32,
        clause_snapshots: &[ClauseSnapshot],
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        let mut clauses = Vec::new();

        for (index, snapshot) in clause_snapshots.iter().enumerate() {
            let next_raw_hiragana = clause_snapshots
                .get(index + 1)
                .map(|next| next.raw_hiragana.as_str())
                .or_else(|| (!raw_hiragana.is_empty()).then_some(raw_hiragana));
            clauses.push(Self::clause_raw_preview(
                &snapshot.raw_hiragana,
                next_raw_hiragana,
                snapshot.corresponding_count,
            ));
        }

        if !raw_hiragana.is_empty() {
            clauses.push(Self::clause_raw_preview(
                raw_hiragana,
                future_clause_snapshots
                    .last()
                    .map(|snapshot| snapshot.raw_hiragana.as_str()),
                corresponding_count,
            ));
        }

        let ordered_future = future_clause_snapshots.iter().rev().collect::<Vec<_>>();
        for (index, snapshot) in ordered_future.iter().enumerate() {
            let next_raw_hiragana = ordered_future
                .get(index + 1)
                .map(|next| next.raw_hiragana.as_str());
            clauses.push(Self::clause_raw_preview(
                &snapshot.raw_hiragana,
                next_raw_hiragana,
                snapshot.corresponding_count,
            ));
        }

        clauses.join(" / ")
    }

    #[inline]
    pub(super) fn clause_input_lengths_for_log(
        corresponding_count: i32,
        clause_snapshots: &[ClauseSnapshot],
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        let mut clause_lengths = clause_snapshots
            .iter()
            .map(|snapshot| snapshot.corresponding_count.to_string())
            .collect::<Vec<_>>();

        if corresponding_count > 0 {
            clause_lengths.push(corresponding_count.to_string());
        }

        clause_lengths.extend(
            future_clause_snapshots
                .iter()
                .rev()
                .map(|snapshot| snapshot.corresponding_count.to_string()),
        );

        clause_lengths.join(" / ")
    }

    #[inline]
    pub(super) fn sanitize_log_field(value: &str) -> String {
        value.replace(['\t', '\r', '\n'], " ")
    }

    #[inline]
    pub(super) fn debug_candidates(candidates: &Candidates, selection_index: i32) -> String {
        candidates
            .texts
            .iter()
            .zip(candidates.sub_texts.iter())
            .zip(candidates.corresponding_count.iter())
            .enumerate()
            .map(|(index, ((text, sub_text), corresponding_count))| {
                let selected = if index as i32 == selection_index {
                    "*"
                } else {
                    ""
                };
                format!(
                    "{}{}|{}|{}",
                    selected,
                    Self::sanitize_log_field(text),
                    Self::sanitize_log_field(sub_text),
                    corresponding_count
                )
            })
            .collect::<Vec<_>>()
            .join(" ; ")
    }

    #[inline]
    pub(super) fn debug_clause_snapshots(clause_snapshots: &[ClauseSnapshot]) -> String {
        clause_snapshots
            .iter()
            .map(|snapshot| {
                format!(
                    "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                    Self::sanitize_log_field(&Self::current_clause_preview(
                        &snapshot.preview,
                        &snapshot.fixed_prefix,
                    )),
                    Self::sanitize_log_field(&snapshot.suffix),
                    Self::sanitize_log_field(&snapshot.raw_hiragana),
                    snapshot.corresponding_count,
                    if snapshot.is_split_derived {
                        "split"
                    } else {
                        "base"
                    },
                    if snapshot.is_direct_split_remainder {
                        "direct"
                    } else {
                        "-"
                    },
                    if snapshot.is_pending_remainder {
                        "pending"
                    } else {
                        "-"
                    },
                    snapshot
                        .split_group_id
                        .map(|group_id| group_id.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    snapshot.right_boundary_displacement,
                    Self::sanitize_log_field(&Self::debug_right_boundary_origin(
                        snapshot.right_boundary_origin.as_ref(),
                    )),
                    Self::sanitize_log_field(&Self::debug_consumed_prefix_restore(
                        snapshot.consumed_prefix_restore.as_ref(),
                    )),
                    snapshot.remainder_origin.as_deref().unwrap_or("-"),
                )
            })
            .collect::<Vec<_>>()
            .join(" ; ")
    }

    #[inline]
    pub(super) fn debug_consumed_prefix_restore(restore: Option<&ConsumedPrefixRestore>) -> String {
        let mut restore = restore;
        let mut chain = Vec::new();
        while let Some(edge) = restore {
            let snapshot = edge.snapshot.as_ref();
            chain.push(format!(
                "{}|{}|{}|{}|{}|{}|{}|{}:{}",
                snapshot.clause_preview,
                snapshot.raw_hiragana,
                snapshot.corresponding_count,
                snapshot
                    .split_group_id
                    .map(|group_id| group_id.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                snapshot.right_boundary_displacement,
                snapshot.remainder_origin.as_deref().unwrap_or("-"),
                snapshot.is_pending_remainder,
                Self::debug_right_boundary_origin(snapshot.right_boundary_origin.as_ref()),
                if edge.was_fully_consumed {
                    "full"
                } else {
                    "partial"
                }
            ));
            restore = snapshot.consumed_prefix_restore.as_ref();
        }
        chain.join(">")
    }

    #[inline]
    pub(super) fn debug_right_boundary_origin(
        origin: Option<&Arc<FutureClauseSnapshot>>,
    ) -> String {
        origin
            .map(|snapshot| {
                format!(
                    "{}|{}|{}|{}",
                    snapshot.clause_preview,
                    snapshot.raw_hiragana,
                    snapshot.corresponding_count,
                    snapshot.right_boundary_displacement,
                )
            })
            .unwrap_or_default()
    }

    #[inline]
    pub(super) fn debug_future_clause_snapshots(
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        future_clause_snapshots
            .iter()
            .map(|snapshot| {
                format!(
                    "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                    Self::sanitize_log_field(&snapshot.clause_preview),
                    Self::sanitize_log_field(&snapshot.suffix),
                    Self::sanitize_log_field(&snapshot.raw_hiragana),
                    snapshot.corresponding_count,
                    if snapshot.is_conservative {
                        "conservative"
                    } else {
                        "actual"
                    },
                    if snapshot.is_split_derived {
                        "split"
                    } else {
                        "base"
                    },
                    if snapshot.is_direct_split_remainder {
                        "direct"
                    } else {
                        "-"
                    },
                    if snapshot.is_pending_remainder {
                        "pending"
                    } else {
                        "-"
                    },
                    snapshot
                        .split_group_id
                        .map(|group_id| group_id.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    snapshot.right_boundary_displacement,
                    Self::sanitize_log_field(&Self::debug_right_boundary_origin(
                        snapshot.right_boundary_origin.as_ref(),
                    )),
                    Self::sanitize_log_field(&Self::debug_consumed_prefix_restore(
                        snapshot.consumed_prefix_restore.as_ref(),
                    )),
                    snapshot.remainder_origin.as_deref().unwrap_or("-"),
                )
            })
            .collect::<Vec<_>>()
            .join(" ; ")
    }

    #[inline]
    fn action_log_name(action: &ClientAction) -> &'static str {
        match action {
            ClientAction::StartComposition => "StartComposition",
            ClientAction::EndComposition => "EndComposition",
            ClientAction::ShowCandidateWindow => "ShowCandidateWindow",
            ClientAction::StartJevConversion => "StartJevConversion",
            ClientAction::AppendText(_) => "AppendText",
            ClientAction::AppendTextRaw(_) => "AppendTextRaw",
            ClientAction::AppendTextDirect(_) => "AppendTextDirect",
            ClientAction::CommitPreviewAndAppend { .. } => "CommitPreviewAndAppend",
            ClientAction::CommitTextDirect(_) => "CommitTextDirect",
            ClientAction::RestoreReconversionOriginal => "RestoreReconversionOriginal",
            ClientAction::RemoveText => "RemoveText",
            ClientAction::MoveCursor(_) => "MoveCursor",
            ClientAction::EnsureClauseNavigationReady { .. } => "EnsureClauseNavigationReady",
            ClientAction::MoveClause(_) => "MoveClause",
            ClientAction::AdjustBoundary(_) => "AdjustBoundary",
            ClientAction::SetIMEMode(_) => "SetIMEMode",
            ClientAction::SetSelection(_) => "SetSelection",
            ClientAction::CommitLearning { .. } => "CommitLearning",
            ClientAction::ShrinkText(_) => "ShrinkText",
            ClientAction::ShrinkTextRaw(_) => "ShrinkTextRaw",
            ClientAction::ShrinkTextDirect(_) => "ShrinkTextDirect",
            ClientAction::SetTextWithType(_) => "SetTextWithType",
            ClientAction::SetTemporaryLatin(_) => "SetTemporaryLatin",
            ClientAction::SetTemporaryLatinShiftPending(_) => "SetTemporaryLatinShiftPending",
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn log_clause_action_state(
        phase: &str,
        action: &ClientAction,
        preview: &str,
        suffix: &str,
        raw_input: &str,
        raw_hiragana: &str,
        fixed_prefix: &str,
        corresponding_count: i32,
        selection_index: i32,
        candidates: &Candidates,
        clause_snapshots: &[ClauseSnapshot],
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) {
        if !diagnostic_log_enabled() {
            return;
        }

        let selected = Self::select_candidate(candidates, selection_index);
        let selected_text = selected
            .as_ref()
            .map(|candidate| Self::sanitize_log_field(&candidate.text))
            .unwrap_or_default();
        let selected_sub_text = selected
            .as_ref()
            .map(|candidate| Self::sanitize_log_field(&candidate.sub_text))
            .unwrap_or_default();
        let clauses = Self::sanitize_log_field(&Self::clause_texts_for_log(
            preview,
            fixed_prefix,
            clause_snapshots,
            future_clause_snapshots,
        ));
        let clauses_raw = Self::sanitize_log_field(&Self::clause_raw_texts_for_log(
            raw_hiragana,
            corresponding_count,
            clause_snapshots,
            future_clause_snapshots,
        ));
        let clause_input_lengths = Self::sanitize_log_field(&Self::clause_input_lengths_for_log(
            corresponding_count,
            clause_snapshots,
            future_clause_snapshots,
        ));

        diagnostic_log(format!(
            "kind=clause-action\tphase={phase}\taction={}\tcurrent_index={}\tpreview={}\tsuffix={}\traw_input={}\traw_hiragana={}\tfixed_prefix={}\tcorresponding_count={corresponding_count}\tselection_index={selection_index}\tselected_text={selected_text}\tselected_sub_text={selected_sub_text}\tclauses={clauses}\tclauses_raw={clauses_raw}\tclause_input_lengths={clause_input_lengths}\tcandidates={}\tclause_snapshots={}\tfuture_clause_snapshots={}",
            Self::action_log_name(action),
            clause_snapshots.len(),
            Self::sanitize_log_field(preview),
            Self::sanitize_log_field(suffix),
            Self::sanitize_log_field(raw_input),
            Self::sanitize_log_field(raw_hiragana),
            Self::sanitize_log_field(fixed_prefix),
            Self::sanitize_log_field(&Self::debug_candidates(candidates, selection_index)),
            Self::sanitize_log_field(&Self::debug_clause_snapshots(clause_snapshots)),
            Self::sanitize_log_field(&Self::debug_future_clause_snapshots(future_clause_snapshots)),
        ));
    }

    pub(super) fn clear_clause_caches(
        clause_snapshots: &mut Vec<ClauseSnapshot>,
        future_clause_snapshots: &mut Vec<FutureClauseSnapshot>,
        ipc_service: &mut IPCService,
        candidates: &Candidates,
    ) -> Result<()> {
        future_clause_snapshots.clear();
        if clause_snapshots.is_empty() {
            return Ok(());
        }

        clause_snapshots.clear();
        ipc_service.update_composition_snapshot(ClauseSnapshotOperation::Clear, candidates, 0)
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn ensure_clause_navigation_ready<B: ClauseActionBackend>(
        state: &mut ClauseActionStateMut<'_>,
        backend: &mut B,
    ) -> Result<ClauseActionEffect> {
        Self::ensure_clause_navigation_ready_with_preparation(state, backend, true)
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn ensure_clause_navigation_ready_with_preparation<B: ClauseActionBackend>(
        state: &mut ClauseActionStateMut<'_>,
        backend: &mut B,
        prepare_future_clauses: bool,
    ) -> Result<ClauseActionEffect> {
        Ok(ClauseState::transition_with_backend(
            state,
            ClauseCommand::StartClauseNavigation,
            ClauseTransitionInput {
                prepare_future_clauses,
                ..ClauseTransitionInput::default()
            },
            backend,
        )?
        .effect)
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn apply_move_clause<B: ClauseActionBackend>(
        state: &mut ClauseActionStateMut<'_>,
        backend: &mut B,
        direction: i32,
    ) -> Result<ClauseActionEffect> {
        Ok(ClauseState::transition_with_backend(
            state,
            ClauseCommand::MoveBy(direction),
            ClauseTransitionInput::default(),
            backend,
        )?
        .effect)
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn apply_adjust_boundary<B: ClauseActionBackend>(
        state: &mut ClauseActionStateMut<'_>,
        backend: &mut B,
        direction: i32,
    ) -> Result<ClauseActionEffect> {
        Ok(ClauseState::transition_with_backend(
            state,
            ClauseCommand::AdjustBoundary(direction),
            ClauseTransitionInput::default(),
            backend,
        )?
        .effect)
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn apply_set_selection(
        state: &mut ClauseActionStateMut<'_>,
        selection: &SetSelectionType,
    ) -> ClauseActionEffect {
        ClauseState::transition_without_backend(state, ClauseCommand::SetSelection(selection))
            .effect
    }
}
