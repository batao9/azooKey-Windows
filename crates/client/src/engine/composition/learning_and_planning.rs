use super::{
    reconversion_action_requires_reading_state, CandidateSelection, ClauseActionEffect,
    ClauseNavigationReadyUiSync, ClauseSnapshot, ClauseState, Composition, CompositionState,
    DeferredClientAction, DeferredInputEvent, DeferredProjection, DeferredUserAction,
    FutureClauseSnapshot, KeyEventPhase, PendingLearningCommit,
};
use crate::engine::client_action::ClientAction;
use crate::engine::client_action::LearningCommitKind;
use crate::engine::client_action::LearningCommitScope;
use crate::engine::client_action::PreviewInputKind;
use crate::engine::client_action::SetSelectionType;
use crate::engine::full_width::convert_kana_symbol;
use crate::engine::input_mode::InputMode;
use crate::engine::ipc_service::Candidates;
use crate::engine::ipc_service::IPCService;
use crate::engine::romaji_lookup::RomajiLookup;
use crate::engine::state::AppConfigSnapshot;
use crate::engine::state::IMEState;
use crate::engine::user_action::Navigation;
use crate::engine::user_action::UserAction;
use crate::tsf::edit_session::read_edit_session;
use crate::tsf::factory::TextServiceFactory;
use anyhow::Result;
use shared::AppConfig;
use shared::SpaceInputMode;
use std::collections::HashSet;
use std::rc::Rc;
use windows::core::IUnknown;
use windows::core::Interface as _;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::TextServices::ITfContext;
use windows::Win32::UI::TextServices::ITfInputScope;
use windows::Win32::UI::TextServices::InputScope;
use windows::Win32::UI::TextServices::GUID_PROP_INPUTSCOPE;
use windows::Win32::UI::TextServices::IS_ALPHANUMERIC_PIN;
use windows::Win32::UI::TextServices::IS_ALPHANUMERIC_PIN_SET;
use windows::Win32::UI::TextServices::IS_NUMERIC_PASSWORD;
use windows::Win32::UI::TextServices::IS_NUMERIC_PIN;
use windows::Win32::UI::TextServices::IS_PASSWORD;
use windows::Win32::UI::TextServices::IS_PRIVATE;
use windows::Win32::UI::TextServices::TF_DEFAULT_SELECTION;
use windows::Win32::UI::TextServices::TF_SELECTION;

impl TextServiceFactory {
    #[inline]
    fn selected_learning_candidate_from_snapshot(
        snapshot: &ClauseSnapshot,
    ) -> Option<CandidateSelection> {
        Self::select_candidate(&snapshot.candidates, snapshot.selection_index)
    }

    #[inline]
    fn selected_learning_candidate_from_future_snapshot(
        snapshot: &FutureClauseSnapshot,
    ) -> Option<CandidateSelection> {
        Self::select_candidate(&snapshot.candidates, snapshot.selection_index)
    }

    #[inline]
    fn learning_candidate_reading(selection: &CandidateSelection) -> String {
        selection
            .hiragana
            .chars()
            .take(selection.corresponding_count.max(0) as usize)
            .collect()
    }

    #[inline]
    fn reading_has_japanese_kana(reading: &str) -> bool {
        reading
            .chars()
            .any(|ch| matches!(ch, '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}'))
    }

    #[inline]
    fn should_commit_learning_candidate(
        selection: &CandidateSelection,
        temporary_latin: bool,
    ) -> bool {
        if temporary_latin || selection.candidate_id == 0 || selection.text.is_empty() {
            return false;
        }

        let reading = Self::learning_candidate_reading(selection);
        reading.chars().count() >= 2 && Self::reading_has_japanese_kana(&reading)
    }

    #[inline]
    pub(super) fn clear_current_learning_candidate_ids(candidates: &mut Candidates) {
        candidates.candidate_ids.fill(0);
    }

    pub(super) fn remember_explicit_script_choice(candidates: &mut Candidates, surface: &str) {
        candidates.explicit_selection = Some(crate::engine::ipc_service::ExplicitSelection {
            surface: surface.to_owned(),
            allow_learning: false,
        });
        Self::clear_current_learning_candidate_ids(candidates);
    }

    pub(super) fn collect_learning_candidate_ids(
        scope: LearningCommitScope,
        selection_index: i32,
        candidates: &Candidates,
        clause_snapshots: &[ClauseSnapshot],
        future_clause_snapshots: &[FutureClauseSnapshot],
        temporary_latin: bool,
    ) -> Vec<u64> {
        let mut candidate_ids = Vec::new();
        let mut seen = HashSet::new();

        let mut push_candidate = |selection: Option<CandidateSelection>| {
            let Some(selection) = selection else {
                return;
            };
            if !Self::should_commit_learning_candidate(&selection, temporary_latin) {
                return;
            }
            if seen.insert(selection.candidate_id) {
                candidate_ids.push(selection.candidate_id);
            }
        };

        match scope {
            LearningCommitScope::CurrentClause => {
                push_candidate(Self::select_candidate(candidates, selection_index));
            }
            LearningCommitScope::Composition => {
                for snapshot in clause_snapshots {
                    push_candidate(Self::selected_learning_candidate_from_snapshot(snapshot));
                }
                push_candidate(Self::select_candidate(candidates, selection_index));
                for snapshot in future_clause_snapshots.iter().rev() {
                    push_candidate(Self::selected_learning_candidate_from_future_snapshot(
                        snapshot,
                    ));
                }
            }
        }

        candidate_ids
    }

    pub(super) fn flush_pending_learning_commits(
        ipc_service: &mut IPCService,
        pending_learning_commits: &mut Vec<PendingLearningCommit>,
    ) {
        let commits = pending_learning_commits
            .drain(..)
            .map(|commit| (commit.candidate_id, commit.kind.proto_value()))
            .collect::<Vec<_>>();
        if let Err(error) = ipc_service.commit_learning_candidates(&commits) {
            tracing::warn!(
                ?error,
                candidate_count = commits.len(),
                "Failed to commit conversion learning candidates"
            );
        }
    }

    pub(super) fn flush_pending_learning_commits_and_clear_text(
        ipc_service: &mut IPCService,
        pending_learning_commits: &mut Vec<PendingLearningCommit>,
    ) -> Result<()> {
        let commits = pending_learning_commits
            .drain(..)
            .map(|commit| (commit.candidate_id, commit.kind.proto_value()))
            .collect::<Vec<_>>();
        ipc_service.commit_learning_candidates_and_clear_text(&commits)
    }

    #[inline]
    pub(super) fn is_sensitive_input_scope(scope: InputScope) -> bool {
        matches!(
            scope,
            IS_PASSWORD
                | IS_NUMERIC_PASSWORD
                | IS_PRIVATE
                | IS_NUMERIC_PIN
                | IS_ALPHANUMERIC_PIN
                | IS_ALPHANUMERIC_PIN_SET
        )
    }

    fn input_scope_list_contains_sensitive(input_scope: &ITfInputScope) -> bool {
        unsafe {
            let mut scopes_ptr: *mut InputScope = std::ptr::null_mut();
            let mut scope_count = 0;
            if input_scope
                .GetInputScopes(&mut scopes_ptr, &mut scope_count)
                .is_err()
            {
                CoTaskMemFree(Some(scopes_ptr.cast()));
                return true;
            }
            if scopes_ptr.is_null() {
                return scope_count != 0;
            }

            let scopes = std::slice::from_raw_parts(scopes_ptr, scope_count as usize);
            let sensitive = scopes.iter().copied().any(Self::is_sensitive_input_scope);
            CoTaskMemFree(Some(scopes_ptr.cast()));
            sensitive
        }
    }

    fn context_has_sensitive_input_scope(tid: u32, context: ITfContext) -> Result<bool> {
        read_edit_session::<bool>(
            tid,
            context.clone(),
            Rc::new({
                move |cookie| {
                    let mut selection: [TF_SELECTION; 1] = [TF_SELECTION::default()];
                    let mut fetched = 0;
                    unsafe {
                        context.GetSelection(
                            cookie,
                            TF_DEFAULT_SELECTION,
                            &mut selection,
                            &mut fetched,
                        )?;
                    }
                    if fetched == 0 {
                        return Ok(true);
                    }

                    let range = match selection[0].range.as_ref() {
                        Some(range) => unsafe { range.Clone()? },
                        None => return Ok(true),
                    };
                    let input_scope_property =
                        unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE)? };
                    let value = unsafe { input_scope_property.GetValue(cookie, &range)? };
                    // A successfully read empty scope is the application's
                    // default scope, not a failed/unknown scope lookup.
                    if value.is_empty() {
                        return Ok(false);
                    }
                    let unknown = IUnknown::try_from(&value)?;
                    let input_scope = unknown.cast::<ITfInputScope>()?;
                    Ok(Self::input_scope_list_contains_sensitive(&input_scope))
                }
            }),
        )
    }

    pub(super) fn current_context_has_sensitive_input_scope(&self) -> bool {
        let (tid, context) = match self.borrow() {
            Ok(text_service) => {
                let tid = text_service.tid;
                match text_service.context::<ITfContext>() {
                    Ok(context) => (tid, context),
                    Err(error) => {
                        tracing::debug!(
                            ?error,
                            "Skip learning input scope check because context is unavailable"
                        );
                        return true;
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    ?error,
                    "Skip learning input scope check because text service borrow failed"
                );
                return true;
            }
        };

        match Self::context_has_sensitive_input_scope(tid, context) {
            Ok(value) => value,
            Err(error) => {
                tracing::debug!(
                    ?error,
                    "Skip learning input scope check because input scope could not be read"
                );
                true
            }
        }
    }

    #[inline]
    fn commit_current_clause_actions(
        composition: &Composition,
    ) -> (CompositionState, Vec<ClientAction>) {
        if composition.suffix.is_empty() {
            (CompositionState::None, vec![ClientAction::EndComposition])
        } else {
            (
                CompositionState::Composing,
                vec![ClientAction::ShrinkText("".to_string())],
            )
        }
    }

    #[inline]
    fn commit_enter_actions(composition: &Composition) -> (CompositionState, Vec<ClientAction>) {
        if ClauseState::is_active_for_composition(composition) {
            (
                CompositionState::None,
                vec![
                    ClientAction::CommitLearning {
                        scope: LearningCommitScope::Composition,
                        kind: LearningCommitKind::Normal,
                        was_temporary_latin: composition.temporary_latin,
                    },
                    ClientAction::EndComposition,
                ],
            )
        } else {
            let (state, mut actions) = Self::commit_current_clause_actions(composition);
            let kind = if composition.suffix.is_empty() {
                LearningCommitKind::Normal
            } else {
                LearningCommitKind::Partial
            };
            actions.insert(
                0,
                ClientAction::CommitLearning {
                    scope: if composition.suffix.is_empty() {
                        LearningCommitScope::Composition
                    } else {
                        LearningCommitScope::CurrentClause
                    },
                    kind,
                    was_temporary_latin: composition.temporary_latin,
                },
            );
            (state, actions)
        }
    }

    #[inline]
    fn commit_first_clause_actions(
        composition: &Composition,
    ) -> (CompositionState, Vec<ClientAction>) {
        let mut actions = Vec::with_capacity(composition.clause_snapshots.len() + 1);

        for _ in 0..composition.clause_snapshots.len() {
            actions.push(ClientAction::MoveClause(-1));
        }

        let first_suffix_is_empty = composition
            .clause_snapshots
            .first()
            .map(|snapshot| snapshot.suffix.is_empty())
            .unwrap_or(composition.suffix.is_empty());

        if first_suffix_is_empty {
            actions.push(ClientAction::EndComposition);
            (CompositionState::None, actions)
        } else {
            actions.push(ClientAction::ShrinkText("".to_string()));
            (CompositionState::Composing, actions)
        }
    }

    #[inline]
    fn is_punctuation_commit_char(c: char) -> bool {
        matches!(c, ',' | '.' | '、' | '。' | '，' | '．')
    }

    #[inline]
    fn is_exclamation_commit_char(c: char) -> bool {
        matches!(c, '!' | '！')
    }

    #[inline]
    fn is_question_commit_char(c: char) -> bool {
        matches!(c, '?' | '？')
    }

    #[inline]
    fn punctuation_commit_target_enabled(c: char, app_config: &AppConfig) -> bool {
        (Self::is_punctuation_commit_char(c) && app_config.general.punctuation_commit_punctuation)
            || (Self::is_exclamation_commit_char(c)
                && app_config.general.punctuation_commit_exclamation)
            || (Self::is_question_commit_char(c) && app_config.general.punctuation_commit_question)
    }

    #[inline]
    fn punctuation_commit_text_for_action(
        action: &UserAction,
        mode: &InputMode,
        raw_input_before: &str,
        app_config: &AppConfig,
        romaji_lookup: &RomajiLookup,
    ) -> Option<String> {
        if !Self::punctuation_commit_action_target_enabled(
            action,
            mode,
            raw_input_before,
            app_config,
            romaji_lookup,
        ) {
            return None;
        }

        match action {
            UserAction::Input(ch) => {
                let input = ch.to_string();
                Some(Self::punctuation_commit_text_for_input(
                    &input,
                    app_config,
                    romaji_lookup,
                ))
            }
            UserAction::NumpadSymbol(symbol) => Some(
                Self::numpad_text_for_mode(*symbol, app_config.general.numpad_input, false)
                    .unwrap_or_else(|| symbol.to_string()),
            ),
            _ => None,
        }
    }

    #[inline]
    fn punctuation_commit_text_for_input(
        input: &str,
        app_config: &AppConfig,
        romaji_lookup: &RomajiLookup,
    ) -> String {
        if Self::effective_zenzai_runtime_enabled(app_config) {
            if let Some(mapped) =
                Self::single_symbol_romaji_output_with_lookup(input, romaji_lookup)
            {
                return mapped;
            }
        }

        convert_kana_symbol(
            input,
            &app_config.general,
            &app_config.character_width,
            &app_config.romaji_table.rows,
        )
    }

    #[inline]
    fn punctuation_commit_action_target_enabled(
        action: &UserAction,
        mode: &InputMode,
        raw_input_before: &str,
        app_config: &AppConfig,
        romaji_lookup: &RomajiLookup,
    ) -> bool {
        if !app_config.general.punctuation_commit || *mode != InputMode::Kana {
            return false;
        }

        match action {
            UserAction::Input(ch) => {
                Self::punctuation_commit_target_enabled(*ch, app_config)
                    && !Self::has_multi_character_romaji_context_with_lookup(
                        raw_input_before,
                        *ch,
                        romaji_lookup,
                    )
            }
            UserAction::NumpadSymbol(symbol) => {
                Self::punctuation_commit_target_enabled(*symbol, app_config)
                    && !Self::has_multi_character_romaji_context_with_lookup(
                        raw_input_before,
                        *symbol,
                        romaji_lookup,
                    )
            }
            _ => false,
        }
    }

    #[inline]
    fn punctuation_commit_actions(text: String) -> (CompositionState, Vec<ClientAction>) {
        (
            CompositionState::None,
            vec![
                ClientAction::EndComposition,
                ClientAction::CommitTextDirect(text),
            ],
        )
    }

    #[inline]
    fn candidate_preview_actions(app_config: &AppConfig) -> Vec<ClientAction> {
        let mut actions = Vec::with_capacity(2);
        if app_config.general.show_candidate_window_after_space {
            actions.push(ClientAction::ShowCandidateWindow);
        }
        actions.push(ClientAction::SetSelection(SetSelectionType::Down));
        actions
    }

    #[inline]
    fn commit_preview_then_append_actions(
        composition: &Composition,
        text: String,
        kind: PreviewInputKind,
        temporary_latin: bool,
    ) -> (CompositionState, Vec<ClientAction>) {
        (
            CompositionState::Composing,
            vec![ClientAction::CommitPreviewAndAppend {
                // Keep the selected script/candidate even if preparation fails
                // and server recovery rebuilds a different first candidate.
                committed: format!("{}{}", composition.preview, composition.suffix),
                text,
                kind,
                temporary_latin,
            }],
        )
    }

    #[inline]
    fn clause_navigation_actions(composition: &Composition, direction: i32) -> Vec<ClientAction> {
        if ClauseState::is_active_for_composition(composition) || !composition.suffix.is_empty() {
            return vec![
                ClientAction::EnsureClauseNavigationReady {
                    prepare_future_clauses: true,
                },
                ClientAction::MoveClause(direction),
            ];
        }

        if direction < 0 {
            vec![
                ClientAction::EnsureClauseNavigationReady {
                    prepare_future_clauses: false,
                },
                ClientAction::MoveClause(Self::MOVE_CLAUSE_TO_LAST),
            ]
        } else {
            vec![ClientAction::EnsureClauseNavigationReady {
                prepare_future_clauses: true,
            }]
        }
    }

    #[inline]
    pub(super) fn should_defer_clause_navigation_ready_sync(
        actions: &[ClientAction],
        index: usize,
    ) -> bool {
        matches!(
            (actions.get(index), actions.get(index + 1)),
            (
                Some(ClientAction::EnsureClauseNavigationReady { .. }),
                Some(ClientAction::MoveClause(direction)),
            ) if *direction == Self::MOVE_CLAUSE_TO_LAST
        )
    }

    #[inline]
    pub(super) fn clause_navigation_ready_ui_sync(
        effect: ClauseActionEffect,
    ) -> Option<ClauseNavigationReadyUiSync> {
        effect.applied.then_some(ClauseNavigationReadyUiSync {
            update_pos: effect.update_pos,
            visible: Some(true),
        })
    }

    #[inline]
    pub(super) fn deferred_clause_navigation_ready_ui_sync_after_move(
        deferred_sync: Option<ClauseNavigationReadyUiSync>,
        move_effect: ClauseActionEffect,
    ) -> Option<ClauseNavigationReadyUiSync> {
        if move_effect.server_reset {
            return None;
        }

        if move_effect.applied {
            deferred_sync.map(|sync| ClauseNavigationReadyUiSync {
                update_pos: move_effect.update_pos,
                visible: sync.visible,
            })
        } else {
            deferred_sync
        }
    }

    #[inline]
    #[cfg(test)]
    pub(super) fn plan_actions_for_user_action(
        composition: &Composition,
        action: &UserAction,
        mode: &InputMode,
        is_shift_pressed: bool,
        app_config: &AppConfig,
        start_temporary_latin: bool,
    ) -> Option<(CompositionState, Vec<ClientAction>)> {
        let romaji_lookup = RomajiLookup::from_rows(&app_config.romaji_table.rows);
        Self::plan_actions_for_user_action_with_lookup(
            composition,
            action,
            mode,
            is_shift_pressed,
            app_config,
            &romaji_lookup,
            start_temporary_latin,
        )
    }

    #[inline]
    pub(super) fn plan_actions_for_user_action_with_lookup(
        composition: &Composition,
        action: &UserAction,
        mode: &InputMode,
        is_shift_pressed: bool,
        app_config: &AppConfig,
        romaji_lookup: &RomajiLookup,
        start_temporary_latin: bool,
    ) -> Option<(CompositionState, Vec<ClientAction>)> {
        if composition.reconversion_original.is_some()
            && reconversion_action_requires_reading_state(action)
        {
            // Candidates can come from several inferred readings, while the converter keeps
            // only one active reading. Consume reading-edit operations instead of applying
            // them to a different candidate's state. Candidate selection, commit, Escape,
            // mode changes, and commit-then-append input remain safe.
            return Some((composition.state.clone(), Vec::new()));
        }
        if app_config.general.jev_conversion
            && composition.state == CompositionState::Composing
            && matches!(
                action,
                UserAction::Space | UserAction::Tab | UserAction::Reconvert
            )
            && Self::jev_composition_eligible(composition, false)
        {
            return Some((
                CompositionState::Previewing,
                vec![
                    ClientAction::SetSelection(SetSelectionType::Number(0)),
                    ClientAction::ShowCandidateWindow,
                    ClientAction::StartJevConversion,
                ],
            ));
        }
        let result = match composition.state {
            CompositionState::None => match action {
                _ if (composition.temporary_latin || start_temporary_latin)
                    && Self::direct_text_for_action(action).is_some() =>
                {
                    let text = Self::direct_text_for_action(action)?;
                    let mut actions = vec![ClientAction::StartComposition];
                    if start_temporary_latin {
                        actions.push(ClientAction::SetTemporaryLatin(true));
                    }
                    actions.push(ClientAction::AppendTextDirect(text));
                    Some((CompositionState::Composing, actions))
                }
                UserAction::NumpadSymbol(symbol) if *mode == InputMode::Kana => {
                    let text =
                        Self::numpad_text_for_mode(*symbol, app_config.general.numpad_input, true)?;
                    Some((
                        CompositionState::Composing,
                        vec![
                            ClientAction::StartComposition,
                            ClientAction::AppendTextRaw(text),
                        ],
                    ))
                }
                UserAction::Input(char) if *mode == InputMode::Kana => Some((
                    CompositionState::Composing,
                    vec![
                        ClientAction::StartComposition,
                        ClientAction::AppendText(Self::input_text_for_mode(*char, mode)),
                    ],
                )),
                UserAction::Number {
                    value,
                    is_numpad: true,
                } if *mode == InputMode::Kana => {
                    let digit = char::from_digit(*value as u32, 10).unwrap_or('0');
                    let text =
                        Self::numpad_text_for_mode(digit, app_config.general.numpad_input, true)?;

                    Some((
                        CompositionState::Composing,
                        vec![
                            ClientAction::StartComposition,
                            ClientAction::AppendTextRaw(text),
                        ],
                    ))
                }
                UserAction::Number {
                    value,
                    is_numpad: false,
                } if *mode == InputMode::Kana => Some((
                    CompositionState::Composing,
                    vec![
                        ClientAction::StartComposition,
                        ClientAction::AppendText(value.to_string()),
                    ],
                )),
                UserAction::Space if *mode == InputMode::Kana => {
                    let mut use_halfwidth =
                        matches!(app_config.general.space_input, SpaceInputMode::AlwaysHalf);
                    if is_shift_pressed {
                        use_halfwidth = !use_halfwidth;
                    }
                    let space = if use_halfwidth { " " } else { "　" };
                    Some((
                        CompositionState::None,
                        vec![
                            ClientAction::StartComposition,
                            ClientAction::AppendText(space.to_string()),
                            ClientAction::EndComposition,
                        ],
                    ))
                }
                UserAction::ToggleInputMode => Some((
                    CompositionState::None,
                    vec![match mode {
                        InputMode::Kana => ClientAction::SetIMEMode(InputMode::Latin),
                        InputMode::Latin => ClientAction::SetIMEMode(InputMode::Kana),
                    }],
                )),
                UserAction::InputModeOn => Some((
                    CompositionState::None,
                    vec![ClientAction::SetIMEMode(InputMode::Kana)],
                )),
                UserAction::InputModeOff => Some((
                    CompositionState::None,
                    vec![ClientAction::SetIMEMode(InputMode::Latin)],
                )),
                _ => None,
            },
            CompositionState::Composing => match action {
                _ if !composition.temporary_latin
                    && !start_temporary_latin
                    && Self::punctuation_commit_action_target_enabled(
                        action,
                        mode,
                        &composition.raw_input,
                        app_config,
                        romaji_lookup,
                    ) =>
                {
                    let text = Self::punctuation_commit_text_for_action(
                        action,
                        mode,
                        &composition.raw_input,
                        app_config,
                        romaji_lookup,
                    )?;
                    Some(Self::punctuation_commit_actions(text))
                }
                _ if (composition.temporary_latin || start_temporary_latin)
                    && Self::direct_text_for_action(action).is_some() =>
                {
                    let text = Self::direct_text_for_action(action)?;
                    let mut actions = vec![];
                    if start_temporary_latin {
                        actions.push(ClientAction::SetTemporaryLatin(true));
                    }
                    if Self::should_shrink_before_direct_append(composition, start_temporary_latin)
                    {
                        actions.push(ClientAction::ShrinkTextDirect(text));
                    } else {
                        actions.push(ClientAction::AppendTextDirect(text));
                    }
                    Some((CompositionState::Composing, actions))
                }
                UserAction::NumpadSymbol(symbol) if *mode == InputMode::Kana => {
                    let text =
                        Self::numpad_text_for_mode(*symbol, app_config.general.numpad_input, false)
                            .unwrap_or_else(|| symbol.to_string());
                    Some((
                        CompositionState::Composing,
                        vec![ClientAction::AppendTextRaw(text)],
                    ))
                }
                UserAction::Input(char) => Some((
                    CompositionState::Composing,
                    vec![ClientAction::AppendText(Self::input_text_for_mode(
                        *char, mode,
                    ))],
                )),
                UserAction::Number {
                    value,
                    is_numpad: true,
                } if *mode == InputMode::Kana => {
                    let digit = char::from_digit(*value as u32, 10).unwrap_or('0');
                    let text =
                        Self::numpad_text_for_mode(digit, app_config.general.numpad_input, false)
                            .unwrap_or_else(|| digit.to_string());
                    Some((
                        CompositionState::Composing,
                        vec![ClientAction::AppendTextRaw(text)],
                    ))
                }
                UserAction::Number { value, .. } => Some((
                    CompositionState::Composing,
                    vec![ClientAction::AppendText(value.to_string())],
                )),
                UserAction::Backspace | UserAction::Delete => {
                    if composition.raw_input.chars().count() <= 1 {
                        Some((
                            CompositionState::None,
                            vec![ClientAction::RemoveText, ClientAction::EndComposition],
                        ))
                    } else {
                        Some((CompositionState::Composing, vec![ClientAction::RemoveText]))
                    }
                }
                UserAction::Enter => Some(Self::commit_enter_actions(composition)),
                UserAction::CommitAndNextClause => {
                    Some(Self::commit_current_clause_actions(composition))
                }
                UserAction::CommitFirstClause => {
                    Some(Self::commit_first_clause_actions(composition))
                }
                UserAction::AdjustClauseBoundary(direction) => Some((
                    CompositionState::Composing,
                    vec![ClientAction::AdjustBoundary(*direction)],
                )),
                UserAction::Escape => Some((
                    CompositionState::None,
                    if composition.reconversion_original.is_some() {
                        vec![
                            ClientAction::RestoreReconversionOriginal,
                            ClientAction::EndComposition,
                        ]
                    } else {
                        vec![ClientAction::RemoveText, ClientAction::EndComposition]
                    },
                )),
                UserAction::Navigation(direction) => match direction {
                    Navigation::Right => Some((
                        CompositionState::Composing,
                        Self::clause_navigation_actions(composition, 1),
                    )),
                    Navigation::Left => Some((
                        CompositionState::Composing,
                        Self::clause_navigation_actions(composition, -1),
                    )),
                    Navigation::Up => Some((
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Up)],
                    )),
                    Navigation::Down => Some((
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Down)],
                    )),
                },
                UserAction::ToggleInputMode => Some((
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Latin),
                    ],
                )),
                UserAction::InputModeOn => Some((
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Kana),
                    ],
                )),
                UserAction::InputModeOff => Some((
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Latin),
                    ],
                )),
                UserAction::Space | UserAction::Tab | UserAction::Reconvert => Some((
                    CompositionState::Previewing,
                    Self::candidate_preview_actions(app_config),
                )),
                UserAction::Function(key) => Some((
                    CompositionState::Previewing,
                    vec![ClientAction::SetTextWithType(
                        Self::set_text_type_for_function(*key),
                    )],
                )),
                _ => None,
            },
            CompositionState::Previewing => match action {
                _ if !composition.temporary_latin
                    && !start_temporary_latin
                    && Self::punctuation_commit_action_target_enabled(
                        action,
                        mode,
                        &composition.raw_input,
                        app_config,
                        romaji_lookup,
                    ) =>
                {
                    let text = Self::punctuation_commit_text_for_action(
                        action,
                        mode,
                        &composition.raw_input,
                        app_config,
                        romaji_lookup,
                    )?;
                    Some(Self::punctuation_commit_actions(text))
                }
                _ if (composition.temporary_latin || start_temporary_latin)
                    && Self::direct_text_for_action(action).is_some() =>
                {
                    let text = Self::direct_text_for_action(action)?;
                    Some(Self::commit_preview_then_append_actions(
                        composition,
                        text,
                        PreviewInputKind::Direct,
                        composition.temporary_latin || start_temporary_latin,
                    ))
                }
                UserAction::NumpadSymbol(symbol) if *mode == InputMode::Kana => {
                    let text =
                        Self::numpad_text_for_mode(*symbol, app_config.general.numpad_input, false)
                            .unwrap_or_else(|| symbol.to_string());
                    Some(Self::commit_preview_then_append_actions(
                        composition,
                        text,
                        PreviewInputKind::Raw,
                        false,
                    ))
                }
                UserAction::Input(char) => Some(Self::commit_preview_then_append_actions(
                    composition,
                    Self::input_text_for_mode(*char, mode),
                    PreviewInputKind::Romaji,
                    false,
                )),
                UserAction::Number {
                    value,
                    is_numpad: true,
                } if *mode == InputMode::Kana => {
                    let digit = char::from_digit(*value as u32, 10).unwrap_or('0');
                    let text =
                        Self::numpad_text_for_mode(digit, app_config.general.numpad_input, false)
                            .unwrap_or_else(|| digit.to_string());
                    Some(Self::commit_preview_then_append_actions(
                        composition,
                        text,
                        PreviewInputKind::Raw,
                        false,
                    ))
                }
                UserAction::Number { value, .. } => Some(Self::commit_preview_then_append_actions(
                    composition,
                    value.to_string(),
                    PreviewInputKind::Romaji,
                    false,
                )),
                UserAction::Backspace | UserAction::Delete => {
                    if composition.raw_input.chars().count() <= 1 {
                        Some((
                            CompositionState::None,
                            vec![ClientAction::RemoveText, ClientAction::EndComposition],
                        ))
                    } else {
                        Some((CompositionState::Composing, vec![ClientAction::RemoveText]))
                    }
                }
                UserAction::Enter => Some(Self::commit_enter_actions(composition)),
                UserAction::CommitAndNextClause => {
                    Some(Self::commit_current_clause_actions(composition))
                }
                UserAction::CommitFirstClause => {
                    Some(Self::commit_first_clause_actions(composition))
                }
                UserAction::AdjustClauseBoundary(direction) => Some((
                    CompositionState::Previewing,
                    vec![ClientAction::AdjustBoundary(*direction)],
                )),
                UserAction::Escape => Some((
                    CompositionState::None,
                    if composition.reconversion_original.is_some() {
                        vec![
                            ClientAction::RestoreReconversionOriginal,
                            ClientAction::EndComposition,
                        ]
                    } else {
                        vec![ClientAction::RemoveText, ClientAction::EndComposition]
                    },
                )),
                UserAction::Navigation(direction) => match direction {
                    Navigation::Right => Some((
                        CompositionState::Composing,
                        Self::clause_navigation_actions(composition, 1),
                    )),
                    Navigation::Left => Some((
                        CompositionState::Composing,
                        Self::clause_navigation_actions(composition, -1),
                    )),
                    Navigation::Up => Some((
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Up)],
                    )),
                    Navigation::Down => Some((
                        CompositionState::Previewing,
                        vec![ClientAction::SetSelection(SetSelectionType::Down)],
                    )),
                },
                UserAction::ToggleInputMode => Some((
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Latin),
                    ],
                )),
                UserAction::InputModeOn => Some((
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Kana),
                    ],
                )),
                UserAction::InputModeOff => Some((
                    CompositionState::None,
                    vec![
                        ClientAction::EndComposition,
                        ClientAction::SetIMEMode(InputMode::Latin),
                    ],
                )),
                UserAction::Space | UserAction::Tab | UserAction::Reconvert => Some((
                    CompositionState::Previewing,
                    Self::candidate_preview_actions(app_config),
                )),
                UserAction::Function(key) => Some((
                    CompositionState::Previewing,
                    vec![ClientAction::SetTextWithType(
                        Self::set_text_type_for_function(*key),
                    )],
                )),
                _ => None,
            },
            CompositionState::Selecting => None,
        };

        result
    }

    pub(super) fn plan_deferred_user_action(
        composition: &Composition,
        deferred: &DeferredUserAction,
        mode: &InputMode,
        app_config: &AppConfig,
        romaji_lookup: &RomajiLookup,
    ) -> Option<(CompositionState, Vec<ClientAction>)> {
        let start_temporary_latin = !composition.temporary_latin
            && *mode == InputMode::Kana
            && deferred.shift_alphabet_shortcut;
        let (transition, mut actions) = Self::plan_actions_for_user_action_with_lookup(
            composition,
            &deferred.action,
            mode,
            deferred.is_shift_pressed,
            app_config,
            romaji_lookup,
            start_temporary_latin,
        )?;

        if composition.temporary_latin {
            let should_reset_on_confirm = matches!(
                deferred.action,
                UserAction::Enter | UserAction::CommitAndNextClause | UserAction::CommitFirstClause
            );
            let should_reset_on_end = transition == CompositionState::None
                || actions.iter().any(|action| {
                    matches!(
                        action,
                        ClientAction::EndComposition | ClientAction::SetIMEMode(_)
                    )
                });

            if (should_reset_on_confirm || should_reset_on_end)
                && !actions
                    .iter()
                    .any(|action| matches!(action, ClientAction::SetTemporaryLatin(false)))
            {
                actions.insert(0, ClientAction::SetTemporaryLatin(false));
            }
        }

        if composition.temporary_latin_shift_pending
            && !deferred.is_shift_key
            && !actions
                .iter()
                .any(|action| matches!(action, ClientAction::SetTemporaryLatinShiftPending(_)))
        {
            actions.insert(0, ClientAction::SetTemporaryLatinShiftPending(false));
        }

        Some((transition, actions))
    }

    pub(super) fn apply_actions_to_deferred_projection(
        projection: &mut DeferredProjection,
        actions: &[DeferredClientAction],
    ) {
        for deferred in actions {
            projection.state = deferred.transition.clone();
            match &deferred.action {
                ClientAction::AppendText(text)
                | ClientAction::AppendTextRaw(text)
                | ClientAction::AppendTextDirect(text) => projection.raw_input.push_str(text),
                ClientAction::CommitPreviewAndAppend {
                    text,
                    temporary_latin,
                    ..
                } => {
                    projection.raw_input.clone_from(text);
                    projection.temporary_latin = *temporary_latin;
                    projection.temporary_latin_shift_pending = false;
                    projection.reliable = true;
                }
                ClientAction::RemoveText => {
                    projection.raw_input.pop();
                    // A mapped kana can consume more than one raw input element.
                    // Execution will replace this estimate with the server identity.
                    projection.reliable = false;
                }
                ClientAction::ShrinkText(text)
                | ClientAction::ShrinkTextRaw(text)
                | ClientAction::ShrinkTextDirect(text) => {
                    projection.raw_input = text.clone();
                    projection.reliable = false;
                }
                ClientAction::EnsureClauseNavigationReady { .. }
                | ClientAction::MoveClause(_)
                | ClientAction::AdjustBoundary(_)
                | ClientAction::SetSelection(_)
                | ClientAction::SetTextWithType(_) => projection.reliable = false,
                ClientAction::SetIMEMode(mode) => {
                    projection.mode = mode.clone();
                    if projection.state == CompositionState::None {
                        projection.raw_input.clear();
                        projection.reliable = true;
                    }
                }
                ClientAction::SetTemporaryLatin(value) => projection.temporary_latin = *value,
                ClientAction::SetTemporaryLatinShiftPending(value) => {
                    projection.temporary_latin_shift_pending = *value;
                }
                ClientAction::EndComposition => {
                    projection.raw_input.clear();
                    projection.temporary_latin = false;
                    projection.temporary_latin_shift_pending = false;
                    projection.reliable = true;
                }
                _ => {}
            }
        }
    }

    pub(super) fn deferred_projection(
        composition: &Composition,
        mode: InputMode,
    ) -> DeferredProjection {
        if let Some(projection) = composition.deferred_projection.clone() {
            return projection;
        }
        let mut projection = DeferredProjection {
            mode,
            state: composition.state.clone(),
            raw_input: composition.raw_input.clone(),
            temporary_latin: composition.temporary_latin,
            temporary_latin_shift_pending: composition.temporary_latin_shift_pending,
            reliable: true,
        };
        Self::apply_actions_to_deferred_projection(&mut projection, &composition.deferred_actions);
        projection
    }

    pub(super) fn enqueue_deferred_user_action(
        &self,
        composition: &Composition,
        input: DeferredUserAction,
        config_snapshot: &AppConfigSnapshot,
        replace_pending_mode_switch: bool,
    ) -> Result<bool> {
        self.process_deferred_user_action(
            composition,
            input,
            config_snapshot,
            replace_pending_mode_switch,
            KeyEventPhase::Handle,
        )
    }

    pub(super) fn process_deferred_user_action(
        &self,
        composition: &Composition,
        input: DeferredUserAction,
        config_snapshot: &AppConfigSnapshot,
        replace_pending_mode_switch: bool,
        phase: KeyEventPhase,
    ) -> Result<bool> {
        let mut projection = Self::deferred_projection(composition, IMEState::input_mode()?);
        let mut projected_composition = composition.clone();
        projected_composition.state = projection.state.clone();
        projected_composition.raw_input = projection.raw_input.clone();
        projected_composition.temporary_latin = projection.temporary_latin;
        projected_composition.temporary_latin_shift_pending =
            projection.temporary_latin_shift_pending;
        projected_composition.deferred_actions.clear();
        projected_composition.deferred_inputs.clear();
        projected_composition.deferred_projection = None;

        let mut planned = Self::plan_deferred_user_action(
            &projected_composition,
            &input,
            &projection.mode,
            config_snapshot.app_config(),
            config_snapshot.romaji_lookup(),
        );
        if planned.is_none() && !projection.reliable {
            for state in [
                CompositionState::Composing,
                CompositionState::Previewing,
                CompositionState::None,
            ] {
                projected_composition.state = state;
                if let Some(alternative) = Self::plan_deferred_user_action(
                    &projected_composition,
                    &input,
                    &projection.mode,
                    config_snapshot.app_config(),
                    config_snapshot.romaji_lookup(),
                ) {
                    planned = Some(alternative);
                    break;
                }
            }
        }
        let Some((transition, actions)) = planned else {
            return Ok(false);
        };
        if phase == KeyEventPhase::Test {
            return Ok(true);
        }
        let fallback = actions
            .into_iter()
            .map(|action| DeferredClientAction {
                action,
                transition: transition.clone(),
            })
            .collect::<Vec<_>>();
        Self::apply_actions_to_deferred_projection(&mut projection, &fallback);

        let mut text_service = self.borrow_mut()?;
        let mut persisted = text_service.borrow_mut_composition()?;
        persisted
            .deferred_inputs
            .push_back(DeferredInputEvent::User { input, fallback });
        persisted.deferred_projection = Some(projection);
        drop(persisted);
        if replace_pending_mode_switch {
            // Queueing and invalidating the superseded async request happen under the same
            // TextService borrow. Any earlier error leaves the pending request untouched.
            text_service.invalidate_mode_switch_requests();
        }
        Ok(true)
    }

    pub(super) fn enqueue_deferred_actions(
        &self,
        composition: &Composition,
        actions: Vec<DeferredClientAction>,
    ) -> Result<()> {
        let mut projection = Self::deferred_projection(composition, IMEState::input_mode()?);
        Self::apply_actions_to_deferred_projection(&mut projection, &actions);
        let text_service = self.borrow()?;
        let mut persisted = text_service.borrow_mut_composition()?;
        persisted
            .deferred_inputs
            .push_back(DeferredInputEvent::Actions(actions));
        persisted.deferred_projection = Some(projection);
        Ok(())
    }
}
