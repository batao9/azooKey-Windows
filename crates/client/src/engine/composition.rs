use crate::engine::client_action::ClientAction;
use crate::engine::client_action::LearningCommitKind;
use crate::engine::input_mode::InputMode;
use crate::engine::ipc_service::is_ipc_permission_denied;
use crate::engine::ipc_service::requires_ipc_recovery;
use crate::engine::ipc_service::Candidates;
#[cfg(test)]
use crate::engine::romaji_lookup::RomajiLookup;
use crate::engine::state::AppConfigSnapshot;
use crate::engine::user_action::Navigation;
use crate::engine::user_action::UserAction;
use crate::tsf::edit_session::is_edit_session_error;
use crate::tsf::factory::TextServiceFactory;
use crate::tsf::factory::TextServiceFactory_Impl;
use anyhow::Context;
use anyhow::Result;
#[cfg(test)]
use shared::AppConfig;
use shared::ReconversionKey;
use std::collections::VecDeque;
use std::sync::Arc;
use windows::Win32::UI::TextServices::ITfComposition;
use windows::Win32::UI::TextServices::ITfCompositionSink_Impl;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClauseBoundarySync {
    Synchronized,
    Unavailable,
    BackendDesynchronized,
}

const VK_CAPITAL_KEY_CODE: usize = 0x14;
const VK_TRANSLATED_CAPSLOCK_KEY_CODE: usize = 0xF0;
const CAPSLOCK_SCAN_CODE: isize = 0x3A;
const KEYBOARD_TYPE_ENHANCED_101_OR_102: i32 = 0x4;
const KEYBOARD_TYPE_JAPANESE: i32 = 0x7;
const VK_CONVERT_KEY_CODE: usize = 0x1C;
const VK_SPACE_KEY_CODE: usize = 0x20;
const VK_OEM_SLASH_KEY_CODE: usize = 0xBF;
const MAX_RECONVERSION_SURFACE_COUNT: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ModifierState {
    shift: bool,
    ctrl: bool,
    alt: bool,
    win: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct CandidateWindowRequestScope {
    composition_generation: u64,
    candidate_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShiftKeyState {
    physical: bool,
    tracked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyEventPhase {
    Test,
    Handle,
}

impl ShiftKeyState {
    #[inline]
    fn for_regular_key(self) -> bool {
        self.physical
    }

    #[inline]
    fn for_eisu_shortcut(self) -> bool {
        self.physical || self.tracked
    }
}

fn reconversion_shortcut_matches(
    preset: ReconversionKey,
    key_code: usize,
    modifiers: ModifierState,
) -> bool {
    match preset {
        ReconversionKey::Convert => {
            key_code == VK_CONVERT_KEY_CODE
                && modifiers
                    == (ModifierState {
                        shift: false,
                        ctrl: false,
                        alt: false,
                        win: false,
                    })
        }
        ReconversionKey::ShiftConvert => {
            key_code == VK_CONVERT_KEY_CODE
                && modifiers
                    == (ModifierState {
                        shift: true,
                        ctrl: false,
                        alt: false,
                        win: false,
                    })
        }
        ReconversionKey::Space => {
            key_code == VK_SPACE_KEY_CODE
                && modifiers
                    == (ModifierState {
                        shift: false,
                        ctrl: false,
                        alt: false,
                        win: false,
                    })
        }
        ReconversionKey::WinSlash => {
            key_code == VK_OEM_SLASH_KEY_CODE
                && modifiers
                    == (ModifierState {
                        shift: false,
                        ctrl: false,
                        alt: false,
                        win: true,
                    })
        }
        ReconversionKey::Disabled => false,
    }
}

fn standard_reconversion_available(preset: ReconversionKey, state: &CompositionState) -> bool {
    preset == ReconversionKey::WinSlash && *state == CompositionState::None
}

fn reconversion_action_requires_reading_state(action: &UserAction) -> bool {
    matches!(
        action,
        UserAction::Backspace
            | UserAction::Delete
            | UserAction::CommitAndNextClause
            | UserAction::CommitFirstClause
            | UserAction::AdjustClauseBoundary(_)
            | UserAction::Navigation(Navigation::Left | Navigation::Right)
            | UserAction::Function(_)
    )
}

fn deferred_action_suffix(
    actions: &[DeferredClientAction],
    failed_index: usize,
) -> Vec<DeferredClientAction> {
    actions.get(failed_index..).unwrap_or_default().to_vec()
}

fn requires_action_recovery(error: &anyhow::Error) -> bool {
    requires_ipc_recovery(error) || is_ipc_permission_denied(error) || is_edit_session_error(error)
}

fn requires_server_resynchronization(error: &anyhow::Error) -> bool {
    is_edit_session_error(error)
}

fn language_bar_toggle_requires_deferred_replay(composition: &Composition) -> bool {
    !composition.deferred_actions.is_empty() || !composition.deferred_inputs.is_empty()
}

fn language_bar_deferred_action(
    mode: &InputMode,
    replaces_pending_mode_switch: bool,
) -> UserAction {
    if replaces_pending_mode_switch {
        match mode {
            InputMode::Kana => UserAction::InputModeOn,
            InputMode::Latin => UserAction::InputModeOff,
        }
    } else {
        UserAction::ToggleInputMode
    }
}

fn mode_switch_request_is_current(
    requested_generation: u64,
    current_generation: u64,
    context_matches: bool,
    composition_matches: bool,
) -> bool {
    requested_generation == current_generation && context_matches && composition_matches
}

fn idle_mode_switch_request_is_current(
    requested_generation: u64,
    current_generation: u64,
    context_matches: bool,
    composition_is_empty: bool,
) -> bool {
    requested_generation == current_generation && context_matches && composition_is_empty
}

mod clause_state;
pub(super) use clause_state::{
    CandidateSelection, ClauseActionBackend, ClauseActionEffect, ClauseActionStateMut,
    ClauseAdvance, ClauseAdvanceRawInput, ClauseBoundaryAdjustment, ClauseCommand, ClauseState,
    ClauseTransitionInput,
};

struct PreparedClauseBackend {
    advances: VecDeque<ClauseAdvance>,
}

impl ClauseActionBackend for PreparedClauseBackend {
    fn move_cursor(&mut self, _offset: i32) -> Result<Candidates> {
        anyhow::bail!("prepared clause navigation unexpectedly requested move_cursor")
    }

    fn shrink_text(&mut self, _offset: i32) -> Result<Candidates> {
        anyhow::bail!("prepared clause navigation unexpectedly requested shrink_text")
    }

    fn advance_clause(
        &mut self,
        _offset: i32,
        _previous_candidates: &Candidates,
        _selected_candidate_id: u64,
    ) -> Result<ClauseAdvance> {
        self.advances
            .pop_front()
            .context("prepared clause navigation response was exhausted")
    }
}

#[cfg(test)]
pub(crate) struct CompositionReducer;

#[cfg(test)]
impl CompositionReducer {
    pub(crate) fn plan_actions_for_user_action(
        composition: &Composition,
        action: &UserAction,
        mode: &InputMode,
        is_shift_pressed: bool,
        app_config: &AppConfig,
        start_temporary_latin: bool,
    ) -> Option<(CompositionState, Vec<ClientAction>)> {
        let romaji_lookup = RomajiLookup::from_rows(&app_config.romaji_table.rows);
        TextServiceFactory::plan_actions_for_user_action_with_lookup(
            composition,
            action,
            mode,
            is_shift_pressed,
            app_config,
            &romaji_lookup,
            start_temporary_latin,
        )
    }
}

#[derive(Default, Clone, PartialEq, Debug)]
pub enum CompositionState {
    #[default]
    None,
    Composing,
    Previewing,
    Selecting,
}

pub(crate) type ProcessKeyResult = Option<(Vec<ClientAction>, CompositionState, AppConfigSnapshot)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReconversionKeyTestResult {
    Unrelated,
    Owned,
    MatchedEmpty,
    NotHandled,
}

#[derive(Default, Clone, Debug)]
pub struct Composition {
    pub preview: String, // text to be previewed
    pub suffix: String,  // text to be appended after preview
    pub raw_input: String,
    pub raw_hiragana: String,
    pub fixed_prefix: String,

    pub corresponding_count: i32, // corresponding count of the preview

    pub selection_index: i32,
    pub candidates: Candidates,
    pub clause_snapshots: Vec<ClauseSnapshot>,
    pub future_clause_snapshots: Vec<FutureClauseSnapshot>,
    pub current_clause_is_split_derived: bool,
    pub current_clause_is_direct_split_remainder: bool,
    current_clause_is_pending_remainder: bool,
    pub current_clause_has_split_left_neighbor: bool,
    pub current_clause_right_boundary_displacement: i32,
    current_clause_right_boundary_origin: Option<Arc<FutureClauseSnapshot>>,
    pub current_clause_split_group_id: Option<u64>,
    current_clause_consumed_prefix_restore: Option<ConsumedPrefixRestore>,
    current_clause_remainder_origin: Option<Arc<str>>,
    pub next_split_group_id: u64,

    pub state: CompositionState,
    pub temporary_latin: bool,
    pub temporary_latin_shift_pending: bool,
    pub reconversion_original: Option<String>,
    pub tip_composition: Option<ITfComposition>,
    deferred_actions: Vec<DeferredClientAction>,
    deferred_inputs: VecDeque<DeferredInputEvent>,
    deferred_projection: Option<DeferredProjection>,
}

#[derive(Clone, Debug, PartialEq)]
struct DeferredClientAction {
    action: ClientAction,
    transition: CompositionState,
}

#[derive(Clone, Debug, PartialEq)]
struct DeferredUserAction {
    action: UserAction,
    is_shift_pressed: bool,
    is_shift_key: bool,
    shift_alphabet_shortcut: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum DeferredInputEvent {
    User {
        input: DeferredUserAction,
        fallback: Vec<DeferredClientAction>,
    },
    Actions(Vec<DeferredClientAction>),
}

#[derive(Clone, Debug, PartialEq)]
struct DeferredProjection {
    mode: InputMode,
    state: CompositionState,
    raw_input: String,
    temporary_latin: bool,
    temporary_latin_shift_pending: bool,
    reliable: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum CapsLockKeyboardLayout {
    Japanese,
    English,
}

#[derive(Clone, Debug)]
pub struct ClauseSnapshot {
    preview: String,
    suffix: String,
    raw_input: String,
    raw_hiragana: String,
    fixed_prefix: String,
    corresponding_count: i32,
    selection_index: i32,
    is_split_derived: bool,
    is_direct_split_remainder: bool,
    is_pending_remainder: bool,
    has_split_left_neighbor: bool,
    right_boundary_displacement: i32,
    right_boundary_origin: Option<Arc<FutureClauseSnapshot>>,
    split_group_id: Option<u64>,
    candidates: Candidates,
    consumed_prefix_restore: Option<ConsumedPrefixRestore>,
    remainder_origin: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConsumedPrefixRestore {
    snapshot: Arc<FutureClauseSnapshot>,
    was_fully_consumed: bool,
}

impl std::ops::Deref for ConsumedPrefixRestore {
    type Target = FutureClauseSnapshot;

    fn deref(&self) -> &Self::Target {
        self.snapshot.as_ref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FutureClauseSnapshot {
    clause_preview: String,
    suffix: String,
    raw_input: String,
    raw_hiragana: String,
    is_conservative: bool,
    corresponding_count: i32,
    selection_index: i32,
    is_split_derived: bool,
    is_direct_split_remainder: bool,
    is_pending_remainder: bool,
    has_split_left_neighbor: bool,
    right_boundary_displacement: i32,
    right_boundary_origin: Option<Arc<FutureClauseSnapshot>>,
    split_group_id: Option<u64>,
    selected_text: String,
    selected_sub_text: String,
    candidates: Candidates,
    consumed_prefix_restore: Option<ConsumedPrefixRestore>,
    remainder_origin: Option<Arc<str>>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct PendingLearningCommit {
    candidate_id: u64,
    kind: LearningCommitKind,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct ClauseNavigationReadyUiSync {
    update_pos: bool,
    visible: Option<bool>,
}

impl ITfCompositionSink_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        pcomposition: Option<&ITfComposition>,
    ) -> Result<()> {
        // if user clicked outside the composition, the composition will be terminated
        tracing::debug!("OnCompositionTerminated");

        self.handle_external_composition_terminated(pcomposition);

        Ok(())
    }
}

impl TextServiceFactory {
    const MOVE_CLAUSE_TO_LAST: i32 = i32::MAX;
}

mod action_clauses;
mod action_executor;
mod action_text;
mod candidate_ui;
mod clause_debug;
mod clause_sync;
mod jev;
mod key_and_lifecycle;
mod keyboard;
mod learning_and_planning;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use crate::engine::client_action::{LearningCommitKind, LearningCommitScope};

    #[test]
    fn authorization_denial_defers_actions_without_server_resynchronization() {
        let error = anyhow::Error::new(tonic::Status::permission_denied("another live owner"));
        assert!(requires_action_recovery(&error));
        assert!(!requires_server_resynchronization(&error));
        let actions = vec![DeferredClientAction {
            action: ClientAction::AppendText("k".into()),
            transition: CompositionState::Composing,
        }];
        assert_eq!(deferred_action_suffix(&actions, 0), actions);
    }

    #[test]
    fn terminal_suffix_does_not_relearn_commits_during_reentrant_focus_loss() {
        let actions = vec![
            DeferredClientAction {
                action: ClientAction::CommitLearning {
                    scope: LearningCommitScope::Composition,
                    kind: LearningCommitKind::Normal,
                    was_temporary_latin: false,
                },
                transition: CompositionState::None,
            },
            DeferredClientAction {
                action: ClientAction::EndComposition,
                transition: CompositionState::None,
            },
        ];
        let suffix = deferred_action_suffix(&actions, 1);
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].action, ClientAction::EndComposition);
    }
}
