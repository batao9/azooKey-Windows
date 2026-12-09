use std::{
    cell::{Ref, RefCell, RefMut},
    collections::HashMap,
    time::{Duration, Instant},
};

use windows::{
    core::{Interface, GUID},
    Win32::UI::TextServices::{ITfContext, ITfTextInputProcessor, ITfThreadMgr},
};

use anyhow::{Context, Result};

use crate::engine::{
    composition::Composition, input_mode::InputMode, window_state::CandidateWindowSyncState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdatePosState {
    #[default]
    Idle,
    Updating {
        suppress_layout_until: Instant,
    },
    SuppressingLayoutChange {
        until: Instant,
    },
}

impl UpdatePosState {
    const LAYOUT_CHANGE_SUPPRESSION: Duration = Duration::from_millis(200);

    pub fn try_begin_update(&mut self, now: Instant) -> bool {
        if matches!(self, Self::Updating { .. }) {
            return false;
        }

        *self = Self::Updating {
            suppress_layout_until: now + Self::LAYOUT_CHANGE_SUPPRESSION,
        };

        true
    }

    pub fn finish_update(&mut self, now: Instant) {
        *self = match *self {
            Self::Updating {
                suppress_layout_until,
            } if now <= suppress_layout_until => Self::SuppressingLayoutChange {
                until: suppress_layout_until,
            },
            Self::Updating { .. } => Self::Idle,
            state => state,
        };
    }

    pub fn should_skip_layout_change(&mut self, now: Instant) -> bool {
        match *self {
            Self::Idle => false,
            Self::Updating { .. } => true,
            Self::SuppressingLayoutChange { until } if now <= until => true,
            Self::SuppressingLayoutChange { .. } => {
                *self = Self::Idle;
                false
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CandidateWindowPositionState {
    last_attempt_at: Option<Instant>,
}

impl CandidateWindowPositionState {
    const THROTTLE_INTERVAL: Duration = Duration::from_millis(50);

    pub fn should_throttle(&self, now: Instant) -> bool {
        self.last_attempt_at
            .is_some_and(|last| now.duration_since(last) < Self::THROTTLE_INTERVAL)
    }

    pub fn mark_attempt(&mut self, now: Instant) {
        self.last_attempt_at = Some(now);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CandidateWindowVisibilityState {
    visible: bool,
}

impl CandidateWindowVisibilityState {
    pub fn apply_visibility_update(&mut self, visible: Option<bool>) {
        if let Some(visible) = visible {
            self.visible = visible;
        }
    }

    pub fn should_update_position(&self, update_pos: bool, visible: Option<bool>) -> bool {
        if !update_pos {
            return false;
        }

        match visible {
            Some(true) => true,
            Some(false) => false,
            None => self.visible,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SurroundingTextContextState {
    connection_id: Option<(u64, u64)>,
    context: String,
    right_context: String,
    active_composition_scope: Option<(usize, usize)>,
    pub(crate) generation: u64,
}

impl SurroundingTextContextState {
    pub fn should_send(
        &self,
        connection_id: (u64, u64),
        context: &str,
        right_context: &str,
    ) -> bool {
        self.connection_id != Some(connection_id)
            || self.context != context
            || self.right_context != right_context
    }

    pub fn remember(&mut self, connection_id: (u64, u64), context: &str, right_context: &str) {
        self.remember_active_composition_read(connection_id, None, context, right_context);
    }

    pub(crate) fn remember_active_composition_read(
        &mut self,
        connection_id: (u64, u64),
        active_composition_scope: Option<(usize, usize)>,
        context: &str,
        right_context: &str,
    ) {
        self.connection_id = Some(connection_id);
        self.active_composition_scope = active_composition_scope;
        self.context.clear();
        self.context.push_str(context);
        self.right_context.clear();
        self.right_context.push_str(right_context);
    }

    pub(crate) fn remember_active_composition_scope(
        &mut self,
        connection_id: (u64, u64),
        active_composition_scope: Option<(usize, usize)>,
    ) {
        if self.connection_id == Some(connection_id) {
            self.active_composition_scope = active_composition_scope;
        }
    }

    pub(crate) fn can_reuse_for_active_composition(
        &self,
        connection_id: (u64, u64),
        context_raw: usize,
        tip_composition_raw: usize,
    ) -> bool {
        self.connection_id == Some(connection_id)
            && self.active_composition_scope == Some((context_raw, tip_composition_raw))
    }

    pub(crate) fn cached_context(&self) -> &str {
        &self.context
    }

    pub(crate) fn invalidate(&mut self) {
        self.connection_id = None;
        self.context.clear();
        self.right_context.clear();
        self.active_composition_scope = None;
        self.generation = self.generation.wrapping_add(1);
    }
}

#[derive(Default, Debug)]
pub struct TextService {
    pub tid: u32,
    pub thread_mgr: Option<ITfThreadMgr>,
    pub context: Option<ITfContext>,
    pub layout_sink_context: Option<ITfContext>,
    pub composition: RefCell<Composition>,
    pub update_pos_state: UpdatePosState,
    pub update_pos_generation: u64,
    pub mode_switch_generation: u64,
    pending_mode_switch: Option<InputMode>,
    pub candidate_window_position_state: CandidateWindowPositionState,
    pub candidate_window_visibility_state: CandidateWindowVisibilityState,
    pub(crate) candidate_window_sync_state: CandidateWindowSyncState,
    pub surrounding_text_context_state: SurroundingTextContextState,
    pub sink_cookies: HashMap<GUID, u32>,
    pub display_attribute_atom: HashMap<GUID, u32>,
    pub mode: InputMode,
    pub this: Option<ITfTextInputProcessor>,
    pub shift_key_down: bool,
    pub shift_key_used_in_chord: bool,
    pub disabled_context_observed: bool,
    // (virtual key, selection was non-empty). A matched empty Space skips a
    // second selection edit session in OnKeyDown and follows the normal path.
    pub reconversion_test_result: Option<(usize, bool)>,
    pub(crate) native_dispatch: std::rc::Rc<super::native_replay::NativeDispatch>,
    pub(crate) native_replay: Option<super::native_replay::NativeReplay>,
    pub(crate) native_preview_commit_generation: u64,
    #[cfg(test)]
    pub(crate) native_replay_creation_failure_for_test: bool,
}

impl TextService {
    pub fn this<I: Interface>(&self) -> Result<I> {
        if let Some(this) = self.this.as_ref() {
            Ok(this.cast()?)
        } else {
            anyhow::bail!("this is null");
        }
    }

    pub fn thread_mgr(&self) -> Result<ITfThreadMgr> {
        self.thread_mgr.clone().context("Thread manager is null")
    }

    pub fn context<I: Interface>(&self) -> Result<I> {
        let context = self.context.as_ref().context("Context is null")?;
        Ok(context.cast()?)
    }

    pub fn borrow_composition(&self) -> Result<Ref<'_, Composition>> {
        Ok(self.composition.try_borrow()?)
    }

    pub fn borrow_mut_composition(&self) -> Result<RefMut<'_, Composition>> {
        Ok(self.composition.try_borrow_mut()?)
    }

    fn advance_mode_switch_generation(&mut self) -> u64 {
        self.mode_switch_generation = self.mode_switch_generation.wrapping_add(1);
        self.mode_switch_generation
    }

    pub(crate) fn begin_mode_switch(&mut self, mode: InputMode) -> u64 {
        let generation = self.advance_mode_switch_generation();
        self.pending_mode_switch = Some(mode);
        generation
    }

    pub(crate) fn invalidate_mode_switch_requests(&mut self) {
        self.advance_mode_switch_generation();
        self.pending_mode_switch = None;
        self.surrounding_text_context_state.invalidate();
        // These are composition-lifetime boundaries, including reentrant focus
        // loss. Neither late acknowledgements nor repairs may revive old rows.
        self.candidate_window_sync_state.invalidate();
        self.candidate_window_sync_state.visible = false;
        self.candidate_window_sync_state.position = None;
    }

    pub(crate) fn pending_mode_switch(&self) -> Option<InputMode> {
        self.pending_mode_switch.clone()
    }

    pub(crate) fn clear_pending_mode_switch(&mut self, generation: u64) -> bool {
        if self.mode_switch_generation != generation || self.pending_mode_switch.is_none() {
            return false;
        }
        self.pending_mode_switch = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CandidateWindowPositionState, CandidateWindowVisibilityState, SurroundingTextContextState,
        TextService,
    };
    use crate::engine::input_mode::InputMode;
    use std::time::{Duration, Instant};

    #[test]
    fn surrounding_text_context_state_resends_after_connection_change() {
        let mut state = SurroundingTextContextState::default();

        assert!(state.should_send((1, 0), "context", "right"));
        state.remember((1, 0), "context", "right");

        assert!(!state.should_send((1, 0), "context", "right"));
        assert!(state.should_send((2, 0), "context", "right"));
        assert!(state.should_send((1, 1), "context", "right"));
        assert!(state.should_send((1, 0), "changed", "right"));
        assert!(state.should_send((1, 0), "context", "changed"));
        assert!(state.should_send((1, 0), "", ""));
        state.remember((1, 0), "", "");
        state.invalidate();
        assert!(state.should_send((1, 0), "", ""));
    }

    #[test]
    fn surrounding_text_context_state_reuses_only_matching_active_composition_scope() {
        let mut state = SurroundingTextContextState::default();

        assert!(!state.can_reuse_for_active_composition((1, 1), 0x1000, 0x2000));

        // Recording without an active composition scope (e.g. failed read or no composition)
        // must not allow skipping subsequent edit sessions.
        state.remember_active_composition_read((1, 1), None, "", "");
        assert!(!state.can_reuse_for_active_composition((1, 1), 0x1000, 0x2000));

        // Recording a valid active composition scope enables reuse for the exact same
        // (connection/epoch, ITfContext, ITfComposition) tuple.
        state.remember_active_composition_read((1, 1), Some((0x1000, 0x2000)), "前の文", "後の文");
        assert!(state.can_reuse_for_active_composition((1, 1), 0x1000, 0x2000));
        assert_eq!(state.cached_context(), "前の文");

        // Any change in IPC connection, context epoch, ITfContext, or ITfComposition forces a read.
        assert!(!state.can_reuse_for_active_composition((2, 1), 0x1000, 0x2000));
        assert!(!state.can_reuse_for_active_composition((1, 2), 0x1000, 0x2000));
        assert!(!state.can_reuse_for_active_composition((1, 1), 0x1001, 0x2000));
        assert!(!state.can_reuse_for_active_composition((1, 1), 0x1000, 0x2001));

        // Invalidating (composition start/end/shift_start/focus change) clears reuse immediately.
        state.invalidate();
        assert!(!state.can_reuse_for_active_composition((1, 1), 0x1000, 0x2000));
    }

    #[test]
    fn candidate_window_position_state_throttles_recent_attempts() {
        let mut state = CandidateWindowPositionState::default();
        let now = Instant::now();

        assert!(!state.should_throttle(now));
        state.mark_attempt(now);

        assert!(state.should_throttle(now + Duration::from_millis(10)));
        assert!(!state.should_throttle(now + Duration::from_millis(60)));
    }

    #[test]
    fn candidate_window_visibility_state_keeps_none_updates_dependent_on_known_visibility() {
        let mut state = CandidateWindowVisibilityState::default();

        assert!(!state.should_update_position(true, None));
        assert!(state.should_update_position(true, Some(true)));
        assert!(!state.should_update_position(true, Some(false)));
        assert!(!state.should_update_position(false, Some(true)));

        state.apply_visibility_update(Some(true));
        assert!(state.should_update_position(true, None));

        state.apply_visibility_update(Some(false));
        assert!(!state.should_update_position(true, None));
    }

    #[test]
    fn pending_mode_switch_tracks_the_latest_toggle_generation() {
        let mut text_service = TextService::default();

        let first = text_service.begin_mode_switch(InputMode::Kana);
        let second = text_service.begin_mode_switch(InputMode::Latin);

        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_eq!(text_service.pending_mode_switch(), Some(InputMode::Latin));
        assert!(!text_service.clear_pending_mode_switch(first));
        assert_eq!(text_service.pending_mode_switch(), Some(InputMode::Latin));
        assert!(text_service.clear_pending_mode_switch(second));
        assert!(!text_service.clear_pending_mode_switch(second));
        assert_eq!(text_service.pending_mode_switch(), None);
    }

    #[test]
    fn composition_lifecycle_invalidates_pending_mode_switches() {
        let mut text_service = TextService::default();
        let generation = text_service.begin_mode_switch(InputMode::Kana);
        text_service.candidate_window_sync_state.visible = true;
        text_service.candidate_window_sync_state.revision =
            Some(crate::engine::window_state::CandidateWindowRevision {
                server_session_id: 1,
                candidate_revision: 2,
            });

        text_service.invalidate_mode_switch_requests();

        assert_eq!(generation, 1);
        assert_eq!(text_service.mode_switch_generation, 2);
        assert_eq!(text_service.pending_mode_switch(), None);
        assert!(!text_service.candidate_window_sync_state.visible);
        assert_eq!(text_service.candidate_window_sync_state.revision, None);
        assert_eq!(text_service.candidate_window_sync_state.generation, 1);
    }
}
