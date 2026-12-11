use super::{
    clause_state, ClauseActionBackend, ClauseActionStateMut, ClauseAdvance, ClauseBoundarySync,
    ClauseCommand, ClauseSnapshot, ClauseState, ClauseTransitionInput, ConsumedPrefixRestore,
    FutureClauseSnapshot, PreparedClauseBackend,
};
use crate::engine::client_action::ClientAction;
use crate::engine::ipc_service::Candidates;
use crate::trace::diagnostic_log_lazy;
use crate::tsf::factory::TextServiceFactory;
use anyhow::Result;
use std::collections::HashSet;
use std::sync::Arc;

impl TextServiceFactory {
    #[inline]
    pub(super) fn action_needs_context_update(action: &ClientAction, reconverting: bool) -> bool {
        // A reconversion snapshot merges multiple inferred readings. Selection
        // must not replace it with a neural refresh of only the active reading.
        if reconverting && matches!(action, ClientAction::SetSelection(_)) {
            return false;
        }
        matches!(
            action,
            ClientAction::AppendText(_)
                | ClientAction::AppendTextRaw(_)
                | ClientAction::AppendTextDirect(_)
                | ClientAction::ShrinkText(_)
                | ClientAction::ShrinkTextRaw(_)
                | ClientAction::ShrinkTextDirect(_)
                | ClientAction::RemoveText
                | ClientAction::MoveCursor(_)
                | ClientAction::AdjustBoundary(_)
                | ClientAction::EnsureClauseNavigationReady { .. }
                | ClientAction::MoveClause(_)
                | ClientAction::SetSelection(_)
        )
    }

    #[inline]
    pub(super) fn current_raw_suffix(raw_hiragana: &str, corresponding_count: i32) -> String {
        raw_hiragana
            .chars()
            .skip(corresponding_count.max(0) as usize)
            .collect()
    }

    #[inline]
    pub(super) fn append_result_indicates_server_reset(
        previous_raw_input: &str,
        previous_candidates: &Candidates,
        appended_text: &str,
        appended_candidates: &Candidates,
    ) -> bool {
        if previous_raw_input.is_empty()
            || previous_candidates.is_empty_composition()
            || appended_candidates.is_empty_composition()
        {
            return false;
        }

        let appended_len = appended_text.chars().count() as i32;
        appended_len > 0
            && appended_candidates
                .corresponding_count
                .iter()
                .copied()
                .max()
                .is_some_and(|count| count > 0 && count <= appended_len)
    }

    #[inline]
    pub(super) fn has_client_composition_state(
        raw_input: &str,
        preview: &str,
        suffix: &str,
        fixed_prefix: &str,
        candidates: &Candidates,
    ) -> bool {
        !raw_input.is_empty()
            || !preview.is_empty()
            || !suffix.is_empty()
            || !fixed_prefix.is_empty()
            || !candidates.is_empty_composition()
    }

    #[inline]
    pub(super) fn current_raw_input_suffix(raw_input: &str, corresponding_count: i32) -> String {
        let split_at = Self::byte_index_after_chars(raw_input, corresponding_count.max(0) as usize);
        raw_input[split_at..].to_string()
    }

    pub(super) fn edit_requires_canonical_input(action: &ClientAction) -> bool {
        matches!(
            action,
            ClientAction::AppendText(_)
                | ClientAction::AppendTextRaw(_)
                | ClientAction::AppendTextDirect(_)
                | ClientAction::CommitPreviewAndAppend { .. }
                | ClientAction::ShrinkText(_)
                | ClientAction::ShrinkTextRaw(_)
                | ClientAction::ShrinkTextDirect(_)
        )
    }

    pub(super) fn reconcile_canonical_input_after_edit(
        action: &ClientAction,
        candidates: &Candidates,
        raw_input: &mut String,
    ) {
        if Self::edit_requires_canonical_input(action) {
            if let Some(canonical) = &candidates.canonical_raw_input {
                raw_input.clone_from(canonical);
            }
        }
    }

    #[inline]
    fn byte_index_after_chars(text: &str, char_count: usize) -> usize {
        if char_count == 0 {
            return 0;
        }

        text.char_indices()
            .nth(char_count)
            .map(|(byte_index, _)| byte_index)
            .unwrap_or(text.len())
    }

    #[inline]
    fn adjust_single_n_raw_input_boundary(raw_input: &str, split_at: usize) -> usize {
        if split_at == 0 || split_at >= raw_input.len() || !raw_input.is_char_boundary(split_at) {
            return split_at;
        }

        let Some(consumed) = raw_input[..split_at].chars().next_back() else {
            return split_at;
        };
        let Some(next) = raw_input[split_at..].chars().next() else {
            return split_at;
        };
        if !Self::is_ascii_romaji_consonant(consumed) || !Self::is_ascii_romaji_vowel(next) {
            return split_at;
        }

        if raw_input[..split_at]
            .chars()
            .rev()
            .skip(1)
            .find(|ch| ch.is_ascii_alphabetic())
            .is_some_and(|ch| ch.eq_ignore_ascii_case(&'n'))
        {
            split_at - consumed.len_utf8()
        } else {
            split_at
        }
    }

    #[inline]
    fn is_ascii_romaji_vowel(ch: char) -> bool {
        matches!(ch.to_ascii_lowercase(), 'a' | 'i' | 'u' | 'e' | 'o')
    }

    #[inline]
    fn is_ascii_romaji_consonant(ch: char) -> bool {
        ch.is_ascii_alphabetic()
            && !Self::is_ascii_romaji_vowel(ch)
            && !ch.eq_ignore_ascii_case(&'n')
    }

    #[inline]
    fn replace_future_suffix_in_sub_text(
        sub_text: &str,
        future_snapshot: &FutureClauseSnapshot,
        downstream_snapshot: Option<&FutureClauseSnapshot>,
    ) -> Option<String> {
        let future_raw = future_snapshot.raw_hiragana.as_str();
        let future_display = Self::future_clause_display(future_snapshot);

        sub_text
            .strip_suffix(future_raw)
            .map(|prefix| format!("{prefix}{future_display}"))
            .or_else(|| (sub_text == future_raw).then(|| future_display.clone()))
            .or_else(|| {
                let downstream_snapshot = downstream_snapshot?;
                let raw_clause = future_raw.strip_suffix(&downstream_snapshot.raw_hiragana)?;
                let mixed_suffix = format!("{raw_clause}{}", future_snapshot.suffix);
                sub_text
                    .strip_suffix(&mixed_suffix)
                    .map(|prefix| format!("{prefix}{future_display}"))
            })
    }

    #[inline]
    fn restore_raw_suffix_from_sub_text(
        sub_text: &str,
        future_snapshot: &FutureClauseSnapshot,
    ) -> Option<String> {
        let future_raw = future_snapshot.raw_hiragana.as_str();
        let future_display = Self::future_clause_display(future_snapshot);

        sub_text
            .strip_suffix(&future_display)
            .map(|prefix| format!("{prefix}{future_raw}"))
            .or_else(|| (sub_text == future_display).then(|| future_raw.to_string()))
    }

    #[inline]
    fn restore_raw_suffix_from_snapshot_chain(
        sub_text: &str,
        snapshot: &FutureClauseSnapshot,
    ) -> Option<String> {
        Self::restore_raw_suffix_from_sub_text(sub_text, snapshot).or_else(|| {
            let mut restore = snapshot.consumed_prefix_restore.as_ref();
            while let Some(edge) = restore {
                let restored = edge.snapshot.as_ref();
                if let Some(raw_suffix) = Self::restore_raw_suffix_from_sub_text(sub_text, restored)
                {
                    return Some(raw_suffix);
                }
                restore = restored.consumed_prefix_restore.as_ref();
            }
            None
        })
    }

    #[inline]
    pub(super) fn consumed_restore_owns_reappearing_suffix(
        raw_input: &str,
        raw_suffix: &str,
        restored: &FutureClauseSnapshot,
    ) -> bool {
        raw_input != restored.raw_input
            && raw_input.ends_with(&restored.raw_input)
            && restored.raw_hiragana.ends_with(raw_suffix)
    }

    #[inline]
    fn has_same_following_raw_input_boundary(
        left: &FutureClauseSnapshot,
        right: &FutureClauseSnapshot,
    ) -> bool {
        left.raw_input
            .chars()
            .skip(left.corresponding_count.max(0) as usize)
            .eq(right
                .raw_input
                .chars()
                .skip(right.corresponding_count.max(0) as usize))
    }

    #[inline]
    fn truncate_future_snapshots_to_restored_boundary(
        future_clause_snapshots: &mut Vec<FutureClauseSnapshot>,
        restored: &FutureClauseSnapshot,
        maximum_removed_snapshots: Option<usize>,
    ) -> bool {
        let following_raw_input =
            Self::current_raw_input_suffix(&restored.raw_input, restored.corresponding_count);
        if following_raw_input.is_empty() {
            if maximum_removed_snapshots
                .is_some_and(|maximum| future_clause_snapshots.len() > maximum)
            {
                return false;
            }
            if future_clause_snapshots.first().is_some_and(|first| {
                future_clause_snapshots
                    .iter()
                    .any(|snapshot| snapshot.split_group_id != first.split_group_id)
            }) {
                return false;
            }
            future_clause_snapshots.clear();
            return true;
        }
        let Some(following_index) = future_clause_snapshots
            .iter()
            .position(|snapshot| snapshot.raw_input == following_raw_input)
        else {
            return false;
        };
        let removed_snapshots = &future_clause_snapshots[following_index + 1..];
        if maximum_removed_snapshots.is_some_and(|maximum| removed_snapshots.len() > maximum) {
            return false;
        }
        if removed_snapshots.first().is_some_and(|first| {
            removed_snapshots
                .iter()
                .any(|snapshot| snapshot.split_group_id != first.split_group_id)
        }) {
            return false;
        }
        future_clause_snapshots.truncate(following_index + 1);
        true
    }

    #[inline]
    pub(super) fn sync_current_clause_future_suffix(
        candidates: &mut Candidates,
        selection_index: i32,
        corresponding_count: i32,
        future_clause_snapshots: &[FutureClauseSnapshot],
    ) -> String {
        let Some(future_snapshot) = future_clause_snapshots.last() else {
            return candidates
                .sub_texts
                .get(selection_index.max(0) as usize)
                .cloned()
                .unwrap_or_default();
        };

        for sub_text in candidates.sub_texts.iter_mut() {
            let downstream_snapshot = future_clause_snapshots.iter().rev().nth(1);
            if let Some(updated) = Self::replace_future_suffix_in_sub_text(
                sub_text,
                future_snapshot,
                downstream_snapshot,
            ) {
                *sub_text = updated;
            }
        }

        candidates
            .sub_texts
            .get(selection_index.max(0) as usize)
            .cloned()
            .unwrap_or_else(|| Self::current_raw_suffix(&candidates.hiragana, corresponding_count))
    }

    #[inline]
    pub(super) fn sync_candidate_suffixes_for_boundary(
        candidates: &mut Candidates,
        corresponding_count: i32,
        suffix: &str,
    ) {
        for (sub_text, candidate_count) in candidates
            .sub_texts
            .iter_mut()
            .zip(candidates.corresponding_count.iter())
        {
            if *candidate_count == corresponding_count {
                suffix.clone_into(sub_text);
            }
        }
    }

    #[inline]
    pub(super) fn coalesce_adjacent_pending_remainders(
        future_clause_snapshots: &mut Vec<FutureClauseSnapshot>,
    ) {
        loop {
            let Some(current) = future_clause_snapshots.last() else {
                return;
            };
            let Some(trailing) = future_clause_snapshots.iter().rev().nth(1) else {
                return;
            };
            if !current.is_pending_remainder
                || !trailing.is_pending_remainder
                || current.remainder_origin.is_none()
                || (trailing.remainder_origin.is_some()
                    && trailing.remainder_origin != current.remainder_origin
                    && trailing.remainder_origin.as_deref() != Some(current.raw_input.as_str()))
                || current.suffix != Self::future_clause_display(trailing)
            {
                return;
            }

            let current = future_clause_snapshots
                .pop()
                .expect("checked current pending remainder");
            let trailing = future_clause_snapshots
                .pop()
                .expect("checked trailing pending remainder");
            let joined_preview = format!("{}{}", current.clause_preview, trailing.clause_preview);
            let mut joined_snapshot = Self::build_conservative_future_clause_snapshot(
                &joined_preview,
                &trailing.suffix,
                &current.raw_input,
                &current.raw_hiragana,
                current
                    .corresponding_count
                    .saturating_add(trailing.corresponding_count),
            );
            joined_snapshot.is_split_derived =
                current.is_split_derived || trailing.is_split_derived;
            joined_snapshot.is_direct_split_remainder = true;
            joined_snapshot.is_pending_remainder = true;
            joined_snapshot.has_split_left_neighbor = true;
            joined_snapshot.right_boundary_displacement = trailing.right_boundary_displacement;
            joined_snapshot.right_boundary_origin = trailing.right_boundary_origin;
            joined_snapshot.split_group_id = current.split_group_id.or(trailing.split_group_id);
            joined_snapshot.consumed_prefix_restore = trailing
                .consumed_prefix_restore
                .or(current.consumed_prefix_restore);
            joined_snapshot.remainder_origin =
                current.remainder_origin.or(trailing.remainder_origin);
            diagnostic_log_lazy(|| {
                format!(
                "kind=future-cache\tevent=join-adjacent-pending-remainders\traw_hiragana={}\tjoined={}",
                Self::sanitize_log_field(&current.raw_hiragana),
                Self::sanitize_log_field(&format!(
                    "{}|{}|{}|{}",
                    joined_snapshot.clause_preview,
                    joined_snapshot.suffix,
                    joined_snapshot.raw_hiragana,
                    joined_snapshot.corresponding_count,
                )),
            )
            });
            future_clause_snapshots.push(joined_snapshot);
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_current_future_clause_snapshot(
        future_clause_snapshots: &mut Vec<FutureClauseSnapshot>,
        preview: &str,
        suffix: &str,
        raw_input: &str,
        raw_hiragana: &str,
        fixed_prefix: &str,
        corresponding_count: i32,
        selection_index: i32,
        current_clause_is_split_derived: bool,
        current_clause_is_direct_split_remainder: bool,
        current_clause_is_pending_remainder: bool,
        current_clause_has_split_left_neighbor: bool,
        current_clause_right_boundary_displacement: i32,
        current_clause_right_boundary_origin: Option<Arc<FutureClauseSnapshot>>,
        current_clause_split_group_id: Option<u64>,
        current_clause_consumed_prefix_restore: Option<ConsumedPrefixRestore>,
        current_clause_remainder_origin: Option<Arc<str>>,
        candidates: &Candidates,
    ) {
        let mut snapshot = Self::build_future_clause_snapshot(
            preview,
            suffix,
            raw_input,
            raw_hiragana,
            fixed_prefix,
            corresponding_count,
            selection_index,
            candidates,
        );
        snapshot.is_split_derived = current_clause_is_split_derived;
        snapshot.is_direct_split_remainder = current_clause_is_direct_split_remainder;
        snapshot.is_pending_remainder = current_clause_is_pending_remainder;
        snapshot.has_split_left_neighbor = current_clause_has_split_left_neighbor;
        snapshot.right_boundary_displacement = current_clause_right_boundary_displacement;
        snapshot.right_boundary_origin = current_clause_right_boundary_origin;
        snapshot.split_group_id = current_clause_split_group_id;
        snapshot.consumed_prefix_restore = current_clause_consumed_prefix_restore;
        snapshot.remainder_origin = current_clause_remainder_origin;
        diagnostic_log_lazy(|| {
            format!(
            "kind=future-cache\tevent=push-current\tpreview={}\tsuffix={}\traw_input={}\traw_hiragana={}\tfuture_clause_snapshots_before={}\tis_split_derived={}\tis_direct_split_remainder={}\tsplit_group_id={}\tpushed={}",
            Self::sanitize_log_field(preview),
            Self::sanitize_log_field(suffix),
            Self::sanitize_log_field(raw_input),
            Self::sanitize_log_field(raw_hiragana),
            future_clause_snapshots.len(),
            current_clause_is_split_derived,
            current_clause_is_direct_split_remainder,
            current_clause_split_group_id
                .map(|group_id| group_id.to_string())
                .unwrap_or_else(|| "-".to_string()),
            Self::sanitize_log_field(&format!(
                "{}|{}|{}|{}|{}|{}|{}",
                snapshot.clause_preview,
                snapshot.suffix,
                snapshot.raw_hiragana,
                snapshot.corresponding_count,
                snapshot.is_split_derived,
                snapshot.is_direct_split_remainder,
                snapshot
                    .split_group_id
                    .map(|group_id| group_id.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            )),
        )
        });
        future_clause_snapshots.push(snapshot);
        Self::coalesce_adjacent_pending_remainders(future_clause_snapshots);
    }

    #[inline]
    fn future_snapshot_matches_raw_suffix(
        future_snapshot: &FutureClauseSnapshot,
        raw_suffix: &str,
    ) -> bool {
        raw_suffix == future_snapshot.raw_hiragana
            || raw_suffix.ends_with(&future_snapshot.raw_hiragana)
    }

    #[inline]
    fn trusted_raw_hiragana_suffix(raw_hiragana: &str, raw_suffix_hint: &str) -> Option<String> {
        (!raw_suffix_hint.is_empty() && raw_hiragana.ends_with(raw_suffix_hint))
            .then(|| raw_suffix_hint.to_string())
    }

    #[inline]
    fn common_suffix_char_count(left: &str, right: &str) -> usize {
        left.chars()
            .rev()
            .zip(right.chars().rev())
            .take_while(|(left, right)| left == right)
            .count()
    }

    #[inline]
    pub(super) fn recover_single_n_raw_hiragana_suffix(
        full_raw_hiragana: &str,
        server_raw_hiragana: &str,
    ) -> Option<String> {
        if server_raw_hiragana.is_empty() {
            return None;
        }

        if full_raw_hiragana.ends_with(server_raw_hiragana) {
            return None;
        }

        let common_suffix_len =
            Self::common_suffix_char_count(full_raw_hiragana, server_raw_hiragana);
        let server_len = server_raw_hiragana.chars().count();
        if common_suffix_len == 0 || common_suffix_len + 1 != server_len {
            return None;
        }

        let full_len = full_raw_hiragana.chars().count();
        if full_len <= common_suffix_len {
            return None;
        }

        Some(
            full_raw_hiragana
                .chars()
                .skip(full_len - common_suffix_len - 1)
                .collect(),
        )
    }

    #[inline]
    fn has_recoverable_single_n_raw_hiragana_suffix(
        server_raw_hiragana: &str,
        snapshot_raw_hiragana: &str,
    ) -> bool {
        !server_raw_hiragana.is_empty()
            && server_raw_hiragana.chars().count() == snapshot_raw_hiragana.chars().count()
            && Self::common_suffix_char_count(server_raw_hiragana, snapshot_raw_hiragana) + 1
                == snapshot_raw_hiragana.chars().count()
    }

    #[inline]
    #[cfg(test)]
    pub(super) fn maybe_push_split_future_clause_snapshot(
        future_clause_snapshots: &mut Vec<FutureClauseSnapshot>,
        raw_input: &str,
        raw_hiragana: &str,
        corresponding_count: i32,
        raw_suffix_hint: &str,
        allow_bootstrap_without_existing_future: bool,
        current_clause_split_group_id: Option<u64>,
    ) {
        let mut current_clause_consumed_prefix_restore = None;
        Self::maybe_push_split_future_clause_snapshot_with_restore(
            future_clause_snapshots,
            raw_input,
            raw_hiragana,
            corresponding_count,
            raw_suffix_hint,
            allow_bootstrap_without_existing_future,
            current_clause_split_group_id,
            &mut current_clause_consumed_prefix_restore,
            None,
            true,
        );
    }

    #[inline]
    fn attach_consumed_restore_tail(
        restore: ConsumedPrefixRestore,
        tail: Option<ConsumedPrefixRestore>,
    ) -> ConsumedPrefixRestore {
        let Some(tail) = tail else {
            return restore;
        };
        let mut snapshot = (*restore.snapshot).clone();
        snapshot.consumed_prefix_restore = Some(match snapshot.consumed_prefix_restore.take() {
            Some(nested) => Self::attach_consumed_restore_tail(nested, Some(tail)),
            None => tail,
        });
        ConsumedPrefixRestore {
            snapshot: Arc::new(snapshot),
            was_fully_consumed: restore.was_fully_consumed,
        }
    }

    #[inline]
    fn restore_for_consumed_snapshot(snapshot: &FutureClauseSnapshot) -> ConsumedPrefixRestore {
        if snapshot.is_conservative {
            return snapshot.consumed_prefix_restore.clone().unwrap_or_else(|| {
                let mut original = snapshot.clone();
                original.consumed_prefix_restore = None;
                ConsumedPrefixRestore {
                    snapshot: Arc::new(original),
                    was_fully_consumed: false,
                }
            });
        }

        ConsumedPrefixRestore {
            snapshot: Arc::new(snapshot.clone()),
            was_fully_consumed: false,
        }
    }

    #[inline]
    fn mark_restore_fully_consumed(mut restore: ConsumedPrefixRestore) -> ConsumedPrefixRestore {
        restore.was_fully_consumed = true;
        restore
    }

    #[inline]
    fn consumed_restore_can_materialize(restore: &ConsumedPrefixRestore) -> bool {
        restore.was_fully_consumed || restore.right_boundary_displacement <= 0
    }

    #[inline]
    fn find_consumed_restore(
        mut restore: Option<&ConsumedPrefixRestore>,
        mut predicate: impl FnMut(&ConsumedPrefixRestore) -> bool,
    ) -> Option<&ConsumedPrefixRestore> {
        while let Some(edge) = restore {
            if predicate(edge) {
                return Some(edge);
            }
            restore = edge.consumed_prefix_restore.as_ref();
        }
        None
    }

    #[inline]
    fn find_consumed_restore_origin(
        mut restore: Option<&ConsumedPrefixRestore>,
        mut predicate: impl FnMut(&FutureClauseSnapshot) -> bool,
    ) -> Option<Arc<FutureClauseSnapshot>> {
        while let Some(edge) = restore {
            if let Some(origin) = edge.right_boundary_origin.as_ref() {
                if predicate(origin) {
                    return Some(origin.clone());
                }
            }
            restore = edge.consumed_prefix_restore.as_ref();
        }
        None
    }

    #[inline]
    pub(super) fn reset_boundary_restored_snapshot_selection(snapshot: &mut FutureClauseSnapshot) {
        let saved_selection_is_candidate_backed = (0..snapshot.candidates.texts.len())
            .filter_map(|index| Self::select_candidate(&snapshot.candidates, index as i32))
            .any(|candidate| {
                candidate.text == snapshot.selected_text
                    && candidate.sub_text == snapshot.selected_sub_text
                    && candidate.corresponding_count == snapshot.corresponding_count
            });
        if !saved_selection_is_candidate_backed {
            return;
        }

        let Some(selected) = (0..snapshot.candidates.texts.len())
            .filter_map(|index| Self::select_candidate(&snapshot.candidates, index as i32))
            .find(|candidate| candidate.corresponding_count == snapshot.corresponding_count)
        else {
            return;
        };
        snapshot.selection_index = selected.index;
        snapshot.clause_preview = selected.text.clone();
        snapshot.suffix = selected.sub_text.clone();
        snapshot.selected_text = selected.text;
        snapshot.selected_sub_text = selected.sub_text;
    }

    #[inline]
    fn future_snapshot_has_distinct_selected_candidate(snapshot: &FutureClauseSnapshot) -> bool {
        (0..snapshot.candidates.texts.len())
            .rev()
            .filter_map(|index| Self::select_candidate(&snapshot.candidates, index as i32))
            .find(|candidate| candidate.corresponding_count == snapshot.corresponding_count)
            .is_some_and(|reading_candidate| reading_candidate.text != snapshot.selected_text)
    }

    #[inline]
    fn future_snapshot_restores_unadjusted_clause(snapshot: &FutureClauseSnapshot) -> bool {
        snapshot
            .consumed_prefix_restore
            .as_deref()
            .is_some_and(|source| {
                !source.is_conservative
                    && !source.is_split_derived
                    && !Self::future_snapshot_crosses_own_unadjusted_clause_boundary(source)
            })
            || snapshot
                .right_boundary_origin
                .as_deref()
                .is_some_and(|source| {
                    !source.is_conservative
                        && !source.is_split_derived
                        && !Self::future_snapshot_crosses_own_unadjusted_clause_boundary(source)
                })
    }

    #[inline]
    fn future_snapshot_restore_source_stays_within_unadjusted_clause(
        snapshot: &FutureClauseSnapshot,
    ) -> bool {
        let Some(source) = snapshot.consumed_prefix_restore.as_deref() else {
            return false;
        };
        if !source.is_conservative && !source.is_split_derived {
            return source
                .right_boundary_origin
                .as_deref()
                .is_some_and(|origin| {
                    !origin.is_conservative
                        && !origin.is_split_derived
                        && Self::has_same_following_raw_input_boundary(source, origin)
                });
        }
        let mut candidate = Some(source);
        while let Some(restored) = candidate {
            if !restored.is_conservative && !restored.is_split_derived {
                return Self::has_same_following_raw_input_boundary(source, restored);
            }
            if let Some(origin) = restored.right_boundary_origin.as_deref() {
                if !origin.is_conservative && !origin.is_split_derived {
                    return Self::has_same_following_raw_input_boundary(source, origin);
                }
            }
            candidate = restored.consumed_prefix_restore.as_deref();
        }
        false
    }

    #[inline]
    fn future_snapshot_crosses_own_unadjusted_clause_boundary(
        snapshot: &FutureClauseSnapshot,
    ) -> bool {
        snapshot
            .right_boundary_origin
            .as_deref()
            .filter(|origin| !origin.is_conservative && !origin.is_split_derived)
            .is_some_and(|origin| {
                snapshot.raw_input == origin.raw_input
                    && snapshot.corresponding_count > origin.corresponding_count
            })
    }

    #[inline]
    fn future_snapshot_restore_crosses_unadjusted_clause_boundary(
        snapshot: &FutureClauseSnapshot,
    ) -> bool {
        let mut candidate = Some(snapshot);
        while let Some(restored) = candidate {
            if Self::future_snapshot_crosses_own_unadjusted_clause_boundary(restored) {
                return true;
            }
            candidate = restored.consumed_prefix_restore.as_deref();
        }
        false
    }

    #[inline]
    fn future_snapshot_materialization_crosses_unadjusted_clause_boundary(
        snapshot: &FutureClauseSnapshot,
    ) -> bool {
        if snapshot.is_split_derived {
            Self::future_snapshot_restore_crosses_unadjusted_clause_boundary(snapshot)
        } else {
            Self::future_snapshot_crosses_own_unadjusted_clause_boundary(snapshot)
        }
    }

    #[inline]
    pub(super) fn rebase_restored_future_snapshot(
        snapshot: &mut FutureClauseSnapshot,
        downstream: Option<&FutureClauseSnapshot>,
    ) {
        let downstream_display = downstream
            .map(Self::future_clause_display)
            .unwrap_or_default();
        let previous_suffix = snapshot.suffix.clone();
        snapshot.suffix = downstream_display.clone();
        if let Some(prefix) = snapshot.selected_sub_text.strip_suffix(&previous_suffix) {
            snapshot.selected_sub_text = format!("{prefix}{downstream_display}");
        }
        for sub_text in snapshot.candidates.sub_texts.iter_mut() {
            if let Some(prefix) = sub_text.strip_suffix(&previous_suffix) {
                *sub_text = format!("{prefix}{downstream_display}");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn maybe_push_split_future_clause_snapshot_with_restore(
        future_clause_snapshots: &mut Vec<FutureClauseSnapshot>,
        raw_input: &str,
        raw_hiragana: &str,
        corresponding_count: i32,
        raw_suffix_hint: &str,
        allow_bootstrap_without_existing_future: bool,
        current_clause_split_group_id: Option<u64>,
        current_clause_consumed_prefix_restore: &mut Option<ConsumedPrefixRestore>,
        released_remainder_origin: Option<Arc<str>>,
        allow_released_origin_coalesce: bool,
    ) {
        // Legacy single-n recovery needs a Japanese suffix hint, not merely
        // the spelling of a literal English boundary such as inp|ut.
        let split_at = Self::byte_index_after_chars(raw_input, corresponding_count.max(0) as usize);
        let split_at = if raw_hiragana
            .strip_suffix(raw_suffix_hint)
            .is_some_and(|prefix| prefix.ends_with('ん'))
        {
            Self::adjust_single_n_raw_input_boundary(raw_input, split_at)
        } else {
            split_at
        };
        let raw_input_suffix = raw_input[split_at..].to_string();
        let normalized_raw_suffix_hint = future_clause_snapshots
            .iter()
            .rev()
            .find_map(|snapshot| {
                Self::restore_raw_suffix_from_snapshot_chain(raw_suffix_hint, snapshot)
            })
            .or_else(|| {
                current_clause_consumed_prefix_restore
                    .as_deref()
                    .and_then(|snapshot| {
                        Self::restore_raw_suffix_from_snapshot_chain(raw_suffix_hint, snapshot)
                    })
            })
            .unwrap_or_else(|| raw_suffix_hint.to_string());
        let mut raw_suffix = if let Some(snapshot) = future_clause_snapshots
            .iter()
            .rev()
            .find(|snapshot| !raw_input_suffix.is_empty() && raw_input_suffix == snapshot.raw_input)
        {
            snapshot.raw_hiragana.clone()
        } else if let Some(raw_suffix) =
            Self::trusted_raw_hiragana_suffix(raw_hiragana, &normalized_raw_suffix_hint)
        {
            raw_suffix
        } else if let Some(snapshot) = future_clause_snapshots.last().filter(|snapshot| {
            Self::future_snapshot_matches_raw_suffix(snapshot, &normalized_raw_suffix_hint)
        }) {
            snapshot.raw_hiragana.clone()
        } else if !future_clause_snapshots.is_empty() && !allow_bootstrap_without_existing_future {
            if raw_input.chars().count() == raw_hiragana.chars().count() {
                Self::current_raw_suffix(raw_hiragana, corresponding_count)
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        if raw_suffix.is_empty() && !raw_input_suffix.is_empty() {
            return;
        }
        if raw_suffix.is_empty() {
            while let Some(snapshot) = future_clause_snapshots.pop() {
                let restore = Self::restore_for_consumed_snapshot(&snapshot);
                let restore = Self::mark_restore_fully_consumed(restore);
                *current_clause_consumed_prefix_restore = Some(Self::attach_consumed_restore_tail(
                    restore,
                    current_clause_consumed_prefix_restore.take(),
                ));
            }
            return;
        }

        let contracted_origin = Self::find_consumed_restore_origin(
            current_clause_consumed_prefix_restore.as_ref(),
            |origin| origin.right_boundary_displacement <= 0 && origin.raw_hiragana == raw_suffix,
        );
        if let Some(origin) = contracted_origin {
            let mut restored = (*origin).clone();
            restored.is_pending_remainder |= future_clause_snapshots.is_empty()
                || future_clause_snapshots
                    .last()
                    .is_some_and(|snapshot| snapshot.is_pending_remainder);
            if Self::truncate_future_snapshots_to_restored_boundary(
                future_clause_snapshots,
                &restored,
                Some(1),
            ) {
                let _ = current_clause_consumed_prefix_restore
                    .take()
                    .expect("checked consumed-prefix restore");
                *current_clause_consumed_prefix_restore = restored.consumed_prefix_restore.take();
                restored.is_split_derived = current_clause_split_group_id.is_some();
                restored.is_direct_split_remainder = true;
                restored.has_split_left_neighbor = true;
                restored.split_group_id = current_clause_split_group_id;
                Self::reset_boundary_restored_snapshot_selection(&mut restored);
                Self::rebase_restored_future_snapshot(
                    &mut restored,
                    future_clause_snapshots.last(),
                );
                future_clause_snapshots.push(restored);
                return;
            }
        }

        if let Some(restore) = Self::find_consumed_restore(
            current_clause_consumed_prefix_restore.as_ref(),
            |restored| {
                Self::consumed_restore_can_materialize(restored)
                    && restored.raw_hiragana == raw_suffix
                    && !Self::future_snapshot_materialization_crosses_unadjusted_clause_boundary(
                        restored,
                    )
            },
        )
        .cloned()
        {
            let mut restored = (*restore).clone();
            restored.is_pending_remainder |= future_clause_snapshots.is_empty()
                || future_clause_snapshots
                    .last()
                    .is_some_and(|snapshot| snapshot.is_pending_remainder);
            if Self::truncate_future_snapshots_to_restored_boundary(
                future_clause_snapshots,
                &restored,
                None,
            ) {
                let _ = current_clause_consumed_prefix_restore.take();
                *current_clause_consumed_prefix_restore = restored.consumed_prefix_restore.take();
                Self::reset_boundary_restored_snapshot_selection(&mut restored);
                Self::rebase_restored_future_snapshot(
                    &mut restored,
                    future_clause_snapshots.last(),
                );
                future_clause_snapshots.push(restored);
                return;
            }
        }

        if future_clause_snapshots.is_empty() {
            let can_bootstrap_from_consumed_restore = current_clause_consumed_prefix_restore
                .as_ref()
                .is_some_and(|restored| {
                    Self::consumed_restore_owns_reappearing_suffix(raw_input, &raw_suffix, restored)
                });
            if !allow_bootstrap_without_existing_future && !can_bootstrap_from_consumed_restore {
                return;
            }

            let split_preview = if raw_suffix_hint.is_empty() {
                raw_suffix.clone()
            } else {
                raw_suffix_hint.to_string()
            };
            let split_raw_input = if raw_input_suffix.is_empty() {
                raw_suffix.clone()
            } else {
                raw_input_suffix.clone()
            };
            let mut split_snapshot = Self::build_conservative_future_clause_snapshot(
                &split_preview,
                "",
                &split_raw_input,
                &raw_suffix,
                split_raw_input.chars().count() as i32,
            );
            split_snapshot.remainder_origin = current_clause_consumed_prefix_restore
                .as_deref()
                .map(Self::future_snapshot_origin)
                .or_else(|| released_remainder_origin.clone());
            split_snapshot.is_split_derived = current_clause_split_group_id.is_some();
            split_snapshot.is_direct_split_remainder = true;
            split_snapshot.is_pending_remainder = true;
            split_snapshot.split_group_id = current_clause_split_group_id;
            if current_clause_consumed_prefix_restore
                .as_ref()
                .is_some_and(|restored| {
                    Self::consumed_restore_owns_reappearing_suffix(raw_input, &raw_suffix, restored)
                })
            {
                split_snapshot.consumed_prefix_restore =
                    current_clause_consumed_prefix_restore.take();
            }
            diagnostic_log_lazy(|| {
                format!(
                "kind=future-cache\tevent=bootstrap-split\traw_suffix={}\traw_input_suffix={}\tpushed={}",
                Self::sanitize_log_field(&raw_suffix),
                Self::sanitize_log_field(&split_raw_input),
                Self::sanitize_log_field(&format!(
                    "{}|{}|{}|{}",
                    split_snapshot.clause_preview,
                    split_snapshot.suffix,
                    split_snapshot.raw_hiragana,
                    split_snapshot.corresponding_count,
                )),
            )
            });
            future_clause_snapshots.push(split_snapshot);
            return;
        }

        if let Some(restore) = future_clause_snapshots.last().and_then(|snapshot| {
            Self::find_consumed_restore(snapshot.consumed_prefix_restore.as_ref(), |restored| {
                Self::consumed_restore_can_materialize(restored)
                    && restored.raw_hiragana == raw_suffix
                    && Self::has_same_following_raw_input_boundary(restored, snapshot)
                    && !Self::future_snapshot_materialization_crosses_unadjusted_clause_boundary(
                        restored,
                    )
                    && (restored.split_group_id.is_none()
                        || restored.split_group_id == current_clause_split_group_id
                        || restored.was_fully_consumed)
                    && (Self::future_snapshot_has_distinct_selected_candidate(restored)
                        || Self::future_snapshot_restores_unadjusted_clause(restored)
                        || !restored.is_conservative)
            })
            .cloned()
        }) {
            let mut restored = (*restore).clone();
            restored.is_pending_remainder |= future_clause_snapshots
                .last()
                .is_some_and(|snapshot| snapshot.is_pending_remainder);
            if Self::truncate_future_snapshots_to_restored_boundary(
                future_clause_snapshots,
                &restored,
                None,
            ) {
                *current_clause_consumed_prefix_restore = restored.consumed_prefix_restore.take();
                Self::reset_boundary_restored_snapshot_selection(&mut restored);
                diagnostic_log_lazy(|| {
                    format!(
                    "kind=future-cache\tevent=restore-consumed-prefix\traw_suffix={}\trestored={}",
                    Self::sanitize_log_field(&raw_suffix),
                    Self::sanitize_log_field(&format!(
                        "{}|{}|{}|{}",
                        restored.clause_preview,
                        restored.suffix,
                        restored.raw_hiragana,
                        restored.corresponding_count,
                    )),
                )
                });
                Self::rebase_restored_future_snapshot(
                    &mut restored,
                    future_clause_snapshots.last(),
                );
                future_clause_snapshots.push(restored);
                return;
            }
        }

        if let Some(origin) = future_clause_snapshots.last().and_then(|snapshot| {
            Self::find_consumed_restore_origin(
                snapshot.consumed_prefix_restore.as_ref(),
                |origin| {
                    origin.right_boundary_displacement <= 0 && origin.raw_hiragana == raw_suffix
                },
            )
            .or_else(|| {
                snapshot
                    .right_boundary_origin
                    .as_deref()
                    .and_then(|boundary_origin| {
                        Self::find_consumed_restore_origin(
                            boundary_origin.consumed_prefix_restore.as_ref(),
                            |origin| {
                                origin.right_boundary_displacement <= 0
                                    && origin.raw_hiragana == raw_suffix
                            },
                        )
                    })
            })
        }) {
            let mut restored = (*origin).clone();
            restored.is_pending_remainder |= future_clause_snapshots
                .last()
                .is_some_and(|snapshot| snapshot.is_pending_remainder);
            if Self::truncate_future_snapshots_to_restored_boundary(
                future_clause_snapshots,
                &restored,
                Some(1),
            ) {
                *current_clause_consumed_prefix_restore = restored.consumed_prefix_restore.take();
                restored.is_split_derived = current_clause_split_group_id.is_some();
                restored.is_direct_split_remainder = true;
                restored.is_pending_remainder = false;
                restored.has_split_left_neighbor = true;
                restored.split_group_id = current_clause_split_group_id;
                Self::reset_boundary_restored_snapshot_selection(&mut restored);
                Self::rebase_restored_future_snapshot(
                    &mut restored,
                    future_clause_snapshots.last(),
                );
                diagnostic_log_lazy(|| {
                    format!(
                    "kind=future-cache\tevent=restore-boundary-origin\traw_suffix={}\trestored={}",
                    Self::sanitize_log_field(&raw_suffix),
                    Self::sanitize_log_field(&format!(
                        "{}|{}|{}|{}",
                        restored.clause_preview,
                        restored.suffix,
                        restored.raw_hiragana,
                        restored.corresponding_count,
                    )),
                )
                });
                future_clause_snapshots.push(restored);
                return;
            }
        }

        while let Some(snapshot) = future_clause_snapshots.last() {
            if Self::future_snapshot_matches_raw_suffix(snapshot, &raw_suffix) {
                break;
            }
            let earlier_snapshot_matches = future_clause_snapshots
                .iter()
                .rev()
                .skip(1)
                .any(|earlier| earlier.raw_hiragana == raw_suffix);
            if snapshot.raw_hiragana.ends_with(&raw_suffix) && earlier_snapshot_matches {
                let restore = Self::restore_for_consumed_snapshot(snapshot);
                let restore = Self::mark_restore_fully_consumed(restore);
                *current_clause_consumed_prefix_restore = Some(Self::attach_consumed_restore_tail(
                    restore,
                    current_clause_consumed_prefix_restore.take(),
                ));
                future_clause_snapshots.pop();
                continue;
            }
            if snapshot.raw_hiragana.ends_with(&raw_suffix) && !earlier_snapshot_matches {
                break;
            }
            diagnostic_log_lazy(|| {
                format!(
                    "kind=future-cache\tevent=trim-stale-split\traw_suffix={}\tdropped={}",
                    Self::sanitize_log_field(&raw_suffix),
                    Self::sanitize_log_field(&format!(
                        "{}|{}|{}|{}",
                        snapshot.clause_preview,
                        snapshot.suffix,
                        snapshot.raw_hiragana,
                        snapshot.corresponding_count,
                    )),
                )
            });
            future_clause_snapshots.pop();
        }

        if !raw_suffix_hint.is_empty() {
            if let Some(snapshot) = future_clause_snapshots.last() {
                if let Some(restored) =
                    Self::restore_raw_suffix_from_sub_text(raw_suffix_hint, snapshot).or_else(
                        || {
                            (raw_suffix_hint == Self::future_clause_display(snapshot)
                                || raw_suffix_hint == snapshot.raw_hiragana)
                                .then(|| snapshot.raw_hiragana.clone())
                        },
                    )
                {
                    raw_suffix = restored;
                }
            }
        }

        let existing_future = future_clause_snapshots.last().cloned();
        let Some(snapshot) = existing_future.as_ref() else {
            return;
        };

        let trailing_raw_hiragana = future_clause_snapshots
            .iter()
            .rev()
            .nth(1)
            .map(|snapshot| snapshot.raw_hiragana.clone());
        let trailing_raw_input = future_clause_snapshots
            .iter()
            .rev()
            .nth(1)
            .map(|snapshot| snapshot.raw_input.clone());
        let has_reappearing_restore_with_adjusted_right_boundary = snapshot
            .consumed_prefix_restore
            .as_deref()
            .is_some_and(|restored| {
                restored.raw_hiragana == raw_suffix
                    && !Self::has_same_following_raw_input_boundary(restored, snapshot)
            });
        let has_right_expanded_partial_restore_for_raw_suffix = snapshot
            .consumed_prefix_restore
            .as_ref()
            .is_some_and(|restored| {
                !restored.was_fully_consumed
                    && restored.right_boundary_displacement > 0
                    && Self::consumed_restore_owns_reappearing_suffix(
                        raw_input,
                        &raw_suffix,
                        restored,
                    )
            });
        let can_coalesce_by_provenance = allow_released_origin_coalesce
            || snapshot.right_boundary_displacement < 0
            || Self::find_consumed_restore(snapshot.consumed_prefix_restore.as_ref(), |source| {
                source.right_boundary_displacement < 0
            })
            .is_some()
                && !Self::future_snapshot_restore_crosses_unadjusted_clause_boundary(snapshot)
            || Self::future_snapshot_restores_unadjusted_clause(snapshot)
            || Self::future_snapshot_restore_source_stays_within_unadjusted_clause(snapshot);
        let has_matching_remainder_origin = released_remainder_origin.is_some()
            && released_remainder_origin == snapshot.remainder_origin;
        let has_same_remainder_origin = has_matching_remainder_origin
            && (can_coalesce_by_provenance
                || (snapshot.consumed_prefix_restore.is_none()
                    && snapshot.right_boundary_origin.is_none()));
        let pending_remainder_can_coalesce = snapshot.is_pending_remainder
            && (has_same_remainder_origin
                || snapshot.consumed_prefix_restore.is_some()
                || trailing_raw_hiragana.is_some());
        let direct_restore_owns_reappearing_suffix = snapshot.is_direct_split_remainder
            && snapshot
                .consumed_prefix_restore
                .as_ref()
                .is_some_and(|restored| {
                    !Self::future_snapshot_restore_crosses_unadjusted_clause_boundary(restored)
                        && Self::consumed_restore_owns_reappearing_suffix(
                            raw_input,
                            &raw_suffix,
                            restored,
                        )
                });
        let can_coalesce_released_prefix = pending_remainder_can_coalesce
            || direct_restore_owns_reappearing_suffix
            || has_same_remainder_origin
            || (can_coalesce_by_provenance && has_reappearing_restore_with_adjusted_right_boundary);
        let is_pending_remainder = snapshot.is_pending_remainder;
        let preserves_navigated_same_origin_boundary = has_same_remainder_origin
            && snapshot.is_direct_split_remainder
            && !snapshot.is_pending_remainder
            && snapshot.right_boundary_displacement == 0
            && snapshot.consumed_prefix_restore.is_none()
            && trailing_raw_hiragana.is_none()
            && snapshot.remainder_origin.as_deref() != Some(raw_input_suffix.as_str());

        if snapshot.raw_hiragana != raw_suffix && snapshot.raw_hiragana.ends_with(&raw_suffix) {
            let trailing_raw_hiragana = trailing_raw_hiragana.unwrap_or_default();
            let trailing_raw_input = trailing_raw_input.unwrap_or_default();
            let split_preview = if trailing_raw_hiragana.is_empty() {
                raw_suffix.clone()
            } else {
                raw_suffix
                    .strip_suffix(&trailing_raw_hiragana)
                    .unwrap_or(&raw_suffix)
                    .to_string()
            };
            let split_corresponding_count = if trailing_raw_input.is_empty() {
                raw_input_suffix.chars().count() as i32
            } else {
                raw_input_suffix
                    .strip_suffix(&trailing_raw_input)
                    .unwrap_or(&raw_input_suffix)
                    .chars()
                    .count() as i32
            };
            if split_preview.is_empty() || split_corresponding_count <= 0 {
                return;
            }
            let mut replaced_snapshot = Self::build_conservative_future_clause_snapshot(
                &split_preview,
                &snapshot.suffix,
                &raw_input_suffix,
                &raw_suffix,
                split_corresponding_count,
            );
            replaced_snapshot.is_split_derived = current_clause_split_group_id.is_some();
            replaced_snapshot.is_direct_split_remainder = true;
            replaced_snapshot.is_pending_remainder = snapshot.is_pending_remainder
                || (!snapshot.is_split_derived && released_remainder_origin.is_some());
            replaced_snapshot.has_split_left_neighbor = true;
            replaced_snapshot.split_group_id = current_clause_split_group_id;
            replaced_snapshot.remainder_origin = Some(Self::future_snapshot_origin(snapshot));
            let restore = Self::restore_for_consumed_snapshot(snapshot);
            replaced_snapshot.consumed_prefix_restore = Some(Self::attach_consumed_restore_tail(
                restore,
                current_clause_consumed_prefix_restore.take(),
            ));
            diagnostic_log_lazy(|| {
                format!(
                "kind=future-cache\tevent=replace-consumed-prefix\traw_suffix={}\traw_input_suffix={}\treplaced={}",
                Self::sanitize_log_field(&raw_suffix),
                Self::sanitize_log_field(&raw_input_suffix),
                Self::sanitize_log_field(&format!(
                    "{}|{}|{}|{}",
                    replaced_snapshot.clause_preview,
                    replaced_snapshot.suffix,
                    replaced_snapshot.raw_hiragana,
                    replaced_snapshot.corresponding_count,
                )),
            )
            });
            future_clause_snapshots.pop();
            future_clause_snapshots.push(replaced_snapshot);
            return;
        }

        if snapshot.raw_hiragana != raw_suffix
            && !snapshot.is_conservative
            && !has_right_expanded_partial_restore_for_raw_suffix
            && !preserves_navigated_same_origin_boundary
            && can_coalesce_released_prefix
            && (snapshot.split_group_id == current_clause_split_group_id
                || is_pending_remainder
                || has_same_remainder_origin)
            && (trailing_raw_hiragana.is_some()
                || is_pending_remainder
                || direct_restore_owns_reappearing_suffix
                || has_same_remainder_origin)
        {
            let trailing_raw_hiragana = trailing_raw_hiragana.unwrap_or_default();
            let trailing_raw_input = trailing_raw_input.unwrap_or_default();
            let joined_preview = if trailing_raw_hiragana.is_empty() {
                raw_suffix.clone()
            } else {
                raw_suffix
                    .strip_suffix(&trailing_raw_hiragana)
                    .unwrap_or(&raw_suffix)
                    .to_string()
            };
            let joined_corresponding_count = if trailing_raw_input.is_empty() {
                raw_input_suffix.chars().count() as i32
            } else {
                raw_input_suffix
                    .strip_suffix(&trailing_raw_input)
                    .unwrap_or(&raw_input_suffix)
                    .chars()
                    .count() as i32
            };
            let mut replaced_snapshot = Self::build_conservative_future_clause_snapshot(
                &joined_preview,
                &snapshot.suffix,
                &raw_input_suffix,
                &raw_suffix,
                joined_corresponding_count,
            );
            replaced_snapshot.is_split_derived = true;
            replaced_snapshot.is_direct_split_remainder = true;
            replaced_snapshot.is_pending_remainder = snapshot.is_pending_remainder;
            replaced_snapshot.has_split_left_neighbor = true;
            replaced_snapshot.split_group_id = current_clause_split_group_id;
            replaced_snapshot.consumed_prefix_restore = snapshot.consumed_prefix_restore.clone();
            replaced_snapshot.remainder_origin = Some(Self::future_snapshot_origin(snapshot));
            diagnostic_log_lazy(|| {
                format!(
                "kind=future-cache\tevent=replace-actual-direct-remainder\traw_suffix={}\traw_input_suffix={}\treplaced={}",
                Self::sanitize_log_field(&raw_suffix),
                Self::sanitize_log_field(&raw_input_suffix),
                Self::sanitize_log_field(&format!(
                    "{}|{}|{}|{}",
                    replaced_snapshot.clause_preview,
                    replaced_snapshot.suffix,
                    replaced_snapshot.raw_hiragana,
                    replaced_snapshot.corresponding_count,
                )),
            )
            });
            future_clause_snapshots.pop();
            future_clause_snapshots.push(replaced_snapshot);
            return;
        }

        if snapshot.is_conservative
            && !has_right_expanded_partial_restore_for_raw_suffix
            && can_coalesce_released_prefix
        {
            let trailing_raw_hiragana = trailing_raw_hiragana.unwrap_or_default();
            let trailing_raw_input = trailing_raw_input.unwrap_or_default();
            let split_preview = if trailing_raw_hiragana.is_empty() {
                raw_suffix.clone()
            } else {
                raw_suffix
                    .strip_suffix(&trailing_raw_hiragana)
                    .unwrap_or(&raw_suffix)
                    .to_string()
            };
            let split_corresponding_count = if trailing_raw_input.is_empty() {
                raw_input_suffix.chars().count() as i32
            } else {
                raw_input_suffix
                    .strip_suffix(&trailing_raw_input)
                    .unwrap_or(&raw_input_suffix)
                    .chars()
                    .count() as i32
            };
            let mut replaced_snapshot = Self::build_conservative_future_clause_snapshot(
                &split_preview,
                &snapshot.suffix,
                &raw_input_suffix,
                &raw_suffix,
                split_corresponding_count,
            );
            replaced_snapshot.is_split_derived = current_clause_split_group_id.is_some();
            replaced_snapshot.is_direct_split_remainder = true;
            replaced_snapshot.is_pending_remainder = snapshot.is_pending_remainder;
            replaced_snapshot.split_group_id = current_clause_split_group_id;
            replaced_snapshot.consumed_prefix_restore = snapshot.consumed_prefix_restore.clone();
            replaced_snapshot.remainder_origin = Some(Self::future_snapshot_origin(snapshot));
            diagnostic_log_lazy(|| {
                format!(
                "kind=future-cache\tevent=replace-derived-split\traw_suffix={}\traw_input_suffix={}\tcurrent_clause_split_group_id={}\treplaced={}",
                Self::sanitize_log_field(&raw_suffix),
                Self::sanitize_log_field(&raw_input_suffix),
                current_clause_split_group_id
                    .map(|group_id| group_id.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                Self::sanitize_log_field(&format!(
                    "{}|{}|{}|{}",
                    replaced_snapshot.clause_preview,
                    replaced_snapshot.suffix,
                    replaced_snapshot.raw_hiragana,
                    replaced_snapshot.corresponding_count,
                )),
            )
            });
            future_clause_snapshots.pop();
            future_clause_snapshots.push(replaced_snapshot);
            return;
        }

        let Some(split_preview) = raw_suffix.strip_suffix(&snapshot.raw_hiragana) else {
            return;
        };
        if split_preview.is_empty() {
            return;
        }

        let split_corresponding_count = raw_input_suffix
            .strip_suffix(&snapshot.raw_input)
            .map(|prefix| prefix.chars().count() as i32)
            .unwrap_or(split_preview.chars().count() as i32);
        let mut split_snapshot = Self::build_conservative_future_clause_snapshot(
            split_preview,
            &Self::future_clause_display(snapshot),
            &raw_input_suffix,
            &raw_suffix,
            split_corresponding_count,
        );
        split_snapshot.is_split_derived = current_clause_split_group_id.is_some();
        split_snapshot.is_direct_split_remainder = true;
        split_snapshot.is_pending_remainder = true;
        split_snapshot.split_group_id = current_clause_split_group_id;
        split_snapshot.remainder_origin = released_remainder_origin;
        if current_clause_consumed_prefix_restore
            .as_ref()
            .is_some_and(|restored| {
                Self::consumed_restore_owns_reappearing_suffix(raw_input, &raw_suffix, restored)
            })
        {
            split_snapshot.consumed_prefix_restore = current_clause_consumed_prefix_restore.take();
        }
        diagnostic_log_lazy(|| {
            format!(
            "kind=future-cache\tevent=push-split\traw_suffix={}\traw_input_suffix={}\tpushed={}",
            Self::sanitize_log_field(&raw_suffix),
            Self::sanitize_log_field(&raw_input_suffix),
            Self::sanitize_log_field(&format!(
                "{}|{}|{}|{}",
                split_snapshot.clause_preview,
                split_snapshot.suffix,
                split_snapshot.raw_hiragana,
                split_snapshot.corresponding_count,
            )),
        )
        });
        future_clause_snapshots.push(split_snapshot);
    }

    pub(super) fn rebuild_future_clause_snapshots_from_prepared(
        state: &mut ClauseActionStateMut<'_>,
        prepared: Vec<ClauseAdvance>,
    ) -> Result<()> {
        if state.suffix.is_empty() {
            state.future_clause_snapshots.clear();
            return Ok(());
        }

        let mut backend = PreparedClauseBackend {
            advances: prepared.into(),
        };
        let mut temp_preview = state.preview.clone();
        let mut temp_suffix = state.suffix.clone();
        let mut temp_raw_input = state.raw_input.clone();
        let mut temp_raw_hiragana = state.raw_hiragana.clone();
        let mut temp_fixed_prefix = state.fixed_prefix.clone();
        let mut temp_corresponding_count = *state.corresponding_count;
        let mut temp_selection_index = *state.selection_index;
        let mut temp_candidates = state.candidates.clone();
        let mut temp_clause_snapshots = Vec::new();
        let mut temp_future_clause_snapshots = Vec::new();
        let mut temp_current_clause_is_split_derived = *state.current_clause_is_split_derived;
        let mut temp_current_clause_is_direct_split_remainder =
            *state.current_clause_is_direct_split_remainder;
        let mut temp_current_clause_is_pending_remainder =
            *state.current_clause_is_pending_remainder;
        let mut temp_current_clause_has_split_left_neighbor =
            *state.current_clause_has_split_left_neighbor;
        let mut temp_current_clause_right_boundary_displacement =
            *state.current_clause_right_boundary_displacement;
        let mut temp_current_clause_right_boundary_origin =
            state.current_clause_right_boundary_origin.clone();
        let mut temp_current_clause_split_group_id = *state.current_clause_split_group_id;
        let mut temp_current_clause_consumed_prefix_restore =
            state.current_clause_consumed_prefix_restore.clone();
        let mut temp_current_clause_remainder_origin =
            state.current_clause_remainder_origin.clone();
        let mut temp_next_split_group_id = *state.next_split_group_id;
        let initial_suffix = state.suffix.clone();
        let initial_raw_input_suffix =
            Self::current_raw_input_suffix(state.raw_input, *state.corresponding_count);
        let initial_raw_hiragana = state.raw_hiragana.clone();
        let auto_split_group_id = *state.current_clause_split_group_id;
        let mut collected = Vec::new();

        while !backend.advances.is_empty() {
            let (effect, made_progress) = {
                let mut temp_state = ClauseActionStateMut {
                    preview: &mut temp_preview,
                    suffix: &mut temp_suffix,
                    raw_input: &mut temp_raw_input,
                    raw_hiragana: &mut temp_raw_hiragana,
                    fixed_prefix: &mut temp_fixed_prefix,
                    corresponding_count: &mut temp_corresponding_count,
                    selection_index: &mut temp_selection_index,
                    candidates: &mut temp_candidates,
                    clause_snapshots: &mut temp_clause_snapshots,
                    future_clause_snapshots: &mut temp_future_clause_snapshots,
                    current_clause_is_split_derived: &mut temp_current_clause_is_split_derived,
                    current_clause_is_direct_split_remainder:
                        &mut temp_current_clause_is_direct_split_remainder,
                    current_clause_is_pending_remainder:
                        &mut temp_current_clause_is_pending_remainder,
                    current_clause_has_split_left_neighbor:
                        &mut temp_current_clause_has_split_left_neighbor,
                    current_clause_right_boundary_displacement:
                        &mut temp_current_clause_right_boundary_displacement,
                    current_clause_right_boundary_origin:
                        &mut temp_current_clause_right_boundary_origin,
                    current_clause_split_group_id: &mut temp_current_clause_split_group_id,
                    current_clause_consumed_prefix_restore:
                        &mut temp_current_clause_consumed_prefix_restore,
                    current_clause_remainder_origin: &mut temp_current_clause_remainder_origin,
                    next_split_group_id: &mut temp_next_split_group_id,
                };
                let before = clause_state::MoveClauseProgressMarker::from_state(&temp_state);
                let effect = ClauseState::transition_with_backend(
                    &mut temp_state,
                    ClauseCommand::MoveRight,
                    ClauseTransitionInput::default(),
                    &mut backend,
                )?
                .effect;
                let after = clause_state::MoveClauseProgressMarker::from_state(&temp_state);
                (effect, before != after)
            };
            if !effect.applied || !made_progress {
                break;
            }

            let mut snapshot = Self::build_future_clause_snapshot(
                &temp_preview,
                &temp_suffix,
                &temp_raw_input,
                &temp_raw_hiragana,
                &temp_fixed_prefix,
                temp_corresponding_count,
                temp_selection_index,
                &temp_candidates,
            );
            if collected.is_empty() {
                snapshot.is_split_derived = true;
                snapshot.is_direct_split_remainder = true;
                snapshot.has_split_left_neighbor = true;
                snapshot.split_group_id = *state.current_clause_split_group_id;
                if temp_suffix.is_empty()
                    && !initial_suffix.is_empty()
                    && !initial_raw_input_suffix.is_empty()
                    && temp_raw_input == initial_raw_input_suffix
                {
                    if let Some(raw_hiragana_suffix) = Self::recover_single_n_raw_hiragana_suffix(
                        &initial_raw_hiragana,
                        &snapshot.raw_hiragana,
                    ) {
                        let mut repaired_snapshot = Self::build_conservative_future_clause_snapshot(
                            &initial_suffix,
                            "",
                            &initial_raw_input_suffix,
                            &raw_hiragana_suffix,
                            initial_raw_input_suffix.chars().count() as i32,
                        );
                        repaired_snapshot.split_group_id = *state.current_clause_split_group_id;
                        snapshot = repaired_snapshot;
                    }
                }
            } else {
                snapshot.is_split_derived = temp_current_clause_is_split_derived;
                snapshot.is_direct_split_remainder = temp_current_clause_is_direct_split_remainder;
                snapshot.is_pending_remainder = temp_current_clause_is_pending_remainder;
                snapshot.has_split_left_neighbor = temp_current_clause_has_split_left_neighbor;
                snapshot.right_boundary_displacement =
                    temp_current_clause_right_boundary_displacement;
                snapshot.right_boundary_origin = temp_current_clause_right_boundary_origin.clone();
                snapshot.split_group_id = temp_current_clause_split_group_id;
                snapshot.remainder_origin = temp_current_clause_remainder_origin.clone();
            }
            if let Some(split_group_id) = auto_split_group_id {
                snapshot.is_split_derived = true;
                snapshot.is_direct_split_remainder = false;
                snapshot.is_pending_remainder = false;
                snapshot.has_split_left_neighbor = true;
                snapshot.right_boundary_displacement = 0;
                snapshot.right_boundary_origin = None;
                snapshot.split_group_id = Some(split_group_id);
            }
            collected.push(snapshot);

            if temp_suffix.is_empty() {
                break;
            }
        }

        state.future_clause_snapshots.clear();
        state
            .future_clause_snapshots
            .extend(collected.into_iter().rev());
        Ok(())
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn restore_future_clause_snapshot(
        preview: &mut String,
        suffix: &mut String,
        raw_input: &mut String,
        raw_hiragana: &mut String,
        corresponding_count: &mut i32,
        selection_index: &mut i32,
        current_clause_is_split_derived: &mut bool,
        current_clause_is_direct_split_remainder: &mut bool,
        current_clause_is_pending_remainder: &mut bool,
        current_clause_has_split_left_neighbor: &mut bool,
        current_clause_right_boundary_displacement: &mut i32,
        current_clause_right_boundary_origin: &mut Option<Arc<FutureClauseSnapshot>>,
        current_clause_split_group_id: &mut Option<u64>,
        current_clause_consumed_prefix_restore: &mut Option<ConsumedPrefixRestore>,
        current_clause_remainder_origin: &mut Option<Arc<str>>,
        candidates: &mut Candidates,
        fixed_prefix: &str,
        snapshot: &FutureClauseSnapshot,
    ) {
        *preview = Self::merge_preview_with_prefix(fixed_prefix, &snapshot.clause_preview);
        *suffix = snapshot.suffix.clone();
        *raw_input = snapshot.raw_input.clone();
        *raw_hiragana = snapshot.raw_hiragana.clone();
        *corresponding_count = snapshot.corresponding_count;
        *current_clause_is_split_derived = snapshot.is_split_derived;
        *current_clause_is_direct_split_remainder = snapshot.is_direct_split_remainder;
        *current_clause_is_pending_remainder = snapshot.is_pending_remainder;
        *current_clause_has_split_left_neighbor = snapshot.has_split_left_neighbor;
        *current_clause_right_boundary_displacement = snapshot.right_boundary_displacement;
        *current_clause_right_boundary_origin = snapshot.right_boundary_origin.clone();
        *current_clause_split_group_id = if *current_clause_is_split_derived {
            snapshot.split_group_id
        } else {
            None
        };
        *current_clause_consumed_prefix_restore = snapshot.consumed_prefix_restore.clone();
        *current_clause_remainder_origin = snapshot.remainder_origin.clone();
        *selection_index = Self::resolve_selection_index(
            &snapshot.candidates,
            &snapshot.selected_text,
            &snapshot.selected_sub_text,
            snapshot.corresponding_count,
            snapshot.selection_index,
        );
        *candidates = snapshot.candidates.clone();
        diagnostic_log_lazy(|| {
            format!(
            "kind=future-cache\tevent=restore\tpreview={}\tsuffix={}\traw_input={}\traw_hiragana={}\tselection_index={}\tcorresponding_count={}\tis_split_derived={}\tis_direct_split_remainder={}\tsplit_group_id={}",
            Self::sanitize_log_field(preview),
            Self::sanitize_log_field(suffix),
            Self::sanitize_log_field(raw_input),
            Self::sanitize_log_field(raw_hiragana),
            *selection_index,
            *corresponding_count,
            *current_clause_is_split_derived,
            *current_clause_is_direct_split_remainder,
            current_clause_split_group_id
                .map(|group_id| group_id.to_string())
                .unwrap_or_else(|| "-".to_string()),
        )
        });
    }

    #[inline]
    pub(super) fn resolve_selection_index(
        candidates: &Candidates,
        selected_text: &str,
        selected_sub_text: &str,
        corresponding_count: i32,
        fallback_index: i32,
    ) -> i32 {
        if let Some(index) = candidates
            .texts
            .iter()
            .zip(candidates.sub_texts.iter())
            .zip(candidates.corresponding_count.iter())
            .position(|((text, sub_text), candidate_corresponding_count)| {
                text == selected_text
                    && sub_text == selected_sub_text
                    && *candidate_corresponding_count == corresponding_count
            })
        {
            return index as i32;
        }

        let max_index = candidates.texts.len().saturating_sub(1) as i32;
        fallback_index.clamp(0, max_index)
    }

    #[inline]
    pub(super) fn future_snapshot_matches_server(
        future_clause_snapshots: &[FutureClauseSnapshot],
        server_raw_input: Option<&str>,
        server_candidates: &Candidates,
    ) -> bool {
        future_clause_snapshots
            .last()
            .map(|snapshot| {
                server_raw_input.is_none_or(|raw_input| snapshot.raw_input == raw_input)
                    && (server_candidates.hiragana == snapshot.raw_hiragana
                        || server_candidates
                            .hiragana
                            .starts_with(&snapshot.raw_hiragana)
                        || server_candidates.hiragana.ends_with(&snapshot.raw_hiragana)
                        || snapshot.raw_hiragana.ends_with(&server_candidates.hiragana)
                        || Self::has_recoverable_single_n_raw_hiragana_suffix(
                            &server_candidates.hiragana,
                            &snapshot.raw_hiragana,
                        ))
            })
            .unwrap_or(false)
    }

    #[inline]
    pub(super) fn rehydrate_future_clause_snapshot_candidates(
        snapshot: &FutureClauseSnapshot,
        live_candidates: &Candidates,
    ) -> FutureClauseSnapshot {
        let mut hydrated = snapshot.clone();
        if live_candidates.texts.is_empty() || live_candidates.hiragana != snapshot.raw_hiragana {
            return hydrated;
        }

        for index in 0..live_candidates.texts.len() {
            let Some(candidate) = Self::select_candidate(live_candidates, index as i32) else {
                continue;
            };
            if candidate.corresponding_count != snapshot.corresponding_count {
                continue;
            }
            let already_present = hydrated
                .candidates
                .texts
                .iter()
                .any(|text| text == &candidate.text);
            if already_present {
                continue;
            }
            hydrated.candidates.texts.push(candidate.text);
            hydrated.candidates.sub_texts.push(candidate.sub_text);
            hydrated
                .candidates
                .corresponding_count
                .push(candidate.corresponding_count);
            hydrated
                .candidates
                .candidate_ids
                .push(candidate.candidate_id);
        }
        hydrated
    }

    #[inline]
    pub(super) fn sync_backend_current_clause_to_future_snapshot<B: ClauseActionBackend>(
        backend: &mut B,
        candidates: &mut Candidates,
        snapshot: &FutureClauseSnapshot,
    ) -> Result<ClauseBoundarySync> {
        Self::sync_backend_current_clause_to_target(
            backend,
            candidates,
            &snapshot.raw_hiragana,
            &snapshot.selected_sub_text,
            snapshot.corresponding_count,
        )
    }

    #[inline]
    pub(super) fn sync_backend_current_clause_to_target<B: ClauseActionBackend>(
        backend: &mut B,
        candidates: &mut Candidates,
        target_raw_hiragana: &str,
        target_sub_text: &str,
        target_corresponding_count: i32,
    ) -> Result<ClauseBoundarySync> {
        let original_candidates = candidates.clone();
        let mut applied_directions = Vec::new();
        let mut seen_signatures = HashSet::new();
        if let Some(signature) = Self::clause_boundary_sync_signature(candidates) {
            seen_signatures.insert(signature);
        }
        let max_steps = candidates.hiragana.chars().count().max(1);
        let target_raw_suffix =
            Self::current_raw_suffix(target_raw_hiragana, target_corresponding_count);

        for _ in 0..max_steps {
            let Some(selected) = Self::select_candidate(candidates, 0) else {
                return Ok(ClauseBoundarySync::Unavailable);
            };
            let candidate_raw_suffix =
                Self::current_raw_suffix(&candidates.hiragana, selected.corresponding_count);
            let exact_match = selected.corresponding_count == target_corresponding_count
                && (selected.sub_text == target_sub_text
                    || candidates.hiragana == target_raw_hiragana
                    || candidate_raw_suffix == target_raw_suffix);
            if exact_match {
                return Ok(ClauseBoundarySync::Synchronized);
            }
            let direction = match selected
                .corresponding_count
                .cmp(&target_corresponding_count)
            {
                std::cmp::Ordering::Greater => -1,
                std::cmp::Ordering::Less => 1,
                std::cmp::Ordering::Equal => return Ok(ClauseBoundarySync::Unavailable),
            };

            let previous_candidates = candidates.clone();
            let _ = backend.move_cursor(direction)?;
            let next_candidates = backend.move_cursor(0)?;
            if next_candidates.texts.is_empty() {
                return Ok(ClauseBoundarySync::BackendDesynchronized);
            }

            if Self::clause_boundary_sync_signature(&previous_candidates)
                != Self::clause_boundary_sync_signature(&next_candidates)
            {
                applied_directions.push(direction);
            }
            let Some(signature) = Self::clause_boundary_sync_signature(&next_candidates) else {
                let rolled_back = Self::rollback_backend_clause_cursor_moves(
                    backend,
                    candidates,
                    &original_candidates,
                    &applied_directions,
                )?;
                return Ok(if rolled_back {
                    ClauseBoundarySync::Unavailable
                } else {
                    ClauseBoundarySync::BackendDesynchronized
                });
            };

            *candidates = next_candidates;
            if !seen_signatures.insert(signature) {
                let rolled_back = Self::rollback_backend_clause_cursor_moves(
                    backend,
                    candidates,
                    &original_candidates,
                    &applied_directions,
                )?;
                return Ok(if rolled_back {
                    ClauseBoundarySync::Unavailable
                } else {
                    ClauseBoundarySync::BackendDesynchronized
                });
            }
        }

        let rolled_back = Self::rollback_backend_clause_cursor_moves(
            backend,
            candidates,
            &original_candidates,
            &applied_directions,
        )?;
        Ok(if rolled_back {
            ClauseBoundarySync::Unavailable
        } else {
            ClauseBoundarySync::BackendDesynchronized
        })
    }

    #[inline]
    fn clause_boundary_sync_signature(candidates: &Candidates) -> Option<(String, i32, String)> {
        Self::select_candidate(candidates, 0).map(|selected| {
            (
                candidates.hiragana.clone(),
                selected.corresponding_count,
                selected.sub_text,
            )
        })
    }

    #[inline]
    fn rollback_backend_clause_cursor_moves<B: ClauseActionBackend>(
        backend: &mut B,
        candidates: &mut Candidates,
        original_candidates: &Candidates,
        applied_directions: &[i32],
    ) -> Result<bool> {
        for direction in applied_directions.iter().rev() {
            let _ = backend.move_cursor(-direction)?;
            let restored_candidates = backend.move_cursor(0)?;
            if restored_candidates.texts.is_empty() {
                return Ok(false);
            }
            *candidates = restored_candidates;
        }

        if applied_directions.is_empty() {
            return Ok(true);
        }
        let restored = Self::select_candidate(candidates, 0);
        let original = Self::select_candidate(original_candidates, 0);
        let missed_start = restored
            .as_ref()
            .map(|candidate| candidate.corresponding_count)
            != original
                .as_ref()
                .map(|candidate| candidate.corresponding_count)
            || candidates.hiragana != original_candidates.hiragana;
        Ok(!missed_start)
    }

    #[inline]
    pub(super) fn sync_clause_snapshot_suffixes(
        clause_snapshots: &mut [ClauseSnapshot],
        preview: &str,
        suffix: &str,
    ) {
        if clause_snapshots.is_empty() {
            return;
        }

        let mut full_text = String::with_capacity(preview.len() + suffix.len());
        full_text.push_str(preview);
        full_text.push_str(suffix);

        for snapshot in clause_snapshots.iter_mut() {
            if let Some(updated_suffix) = full_text.strip_prefix(&snapshot.preview) {
                let previous_suffix = snapshot.suffix.clone();
                let updated_suffix = updated_suffix.to_string();
                snapshot.suffix = updated_suffix.clone();

                for sub_text in snapshot.candidates.sub_texts.iter_mut() {
                    if let Some(prefix_part) = sub_text.strip_suffix(&previous_suffix) {
                        *sub_text = format!("{prefix_part}{updated_suffix}");
                    }
                }

                if let Some((sub_text, _)) = snapshot
                    .candidates
                    .sub_texts
                    .iter_mut()
                    .zip(snapshot.candidates.corresponding_count.iter())
                    .find(|(_, candidate_corresponding_count)| {
                        **candidate_corresponding_count == snapshot.corresponding_count
                    })
                {
                    *sub_text = updated_suffix;
                }
            }
        }
    }
}
