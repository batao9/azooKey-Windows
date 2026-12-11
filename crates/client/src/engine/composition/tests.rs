use super::{
    deferred_action_suffix, idle_mode_switch_request_is_current, language_bar_deferred_action,
    language_bar_toggle_requires_deferred_replay, mode_switch_request_is_current,
    reconversion_action_requires_reading_state, reconversion_shortcut_matches,
    requires_action_recovery, requires_server_resynchronization, standard_reconversion_available,
    Candidates, CapsLockKeyboardLayout, ClauseActionBackend, ClauseActionEffect,
    ClauseActionStateMut, ClauseAdvance, ClauseAdvanceRawInput, ClauseBoundaryAdjustment,
    ClauseBoundarySync, ClauseNavigationReadyUiSync, ClauseSnapshot, ClauseState, Composition,
    CompositionReducer, CompositionState, ConsumedPrefixRestore, DeferredClientAction,
    DeferredInputEvent, DeferredProjection, DeferredUserAction, FutureClauseSnapshot,
    ModifierState, ShiftKeyState, TextServiceFactory,
};
use crate::engine::{
    client_action::{
        ClientAction, LearningCommitKind, LearningCommitScope, PreviewInputKind, SetSelectionType,
        SetTextType,
    },
    input_mode::InputMode,
    ipc_service::{ClauseSnapshotOperation, WindowRpcDelivery},
    user_action::{Function, Navigation, UserAction},
};
use crate::tsf::edit_session::EditSessionFailure;
use shared::{
    get_default_romaji_rows, AppConfig, PunctuationStyle, ReconversionKey, RomajiRule, WidthMode,
};
use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    UI::TextServices::TF_E_LOCKED,
};

#[test]
fn deadline_recovery_defers_all_actions_from_failure_point() {
    let actions = vec![
        DeferredClientAction {
            action: ClientAction::AppendText("a".to_string()),
            transition: CompositionState::Composing,
        },
        DeferredClientAction {
            action: ClientAction::RemoveText,
            transition: CompositionState::Composing,
        },
        DeferredClientAction {
            action: ClientAction::MoveCursor(-1),
            transition: CompositionState::Selecting,
        },
        DeferredClientAction {
            action: ClientAction::ShrinkText("k".to_string()),
            transition: CompositionState::Composing,
        },
        DeferredClientAction {
            action: ClientAction::EndComposition,
            transition: CompositionState::None,
        },
    ];

    let deferred = deferred_action_suffix(&actions, 1);
    assert_eq!(deferred, actions[1..]);
    assert_eq!(deferred[1].transition, CompositionState::Selecting);
    assert_eq!(deferred[3].transition, CompositionState::None);
}

#[test]
fn edit_session_lock_failure_defers_mutated_action_for_server_resynchronization() {
    let actions = vec![
        DeferredClientAction {
            action: ClientAction::AppendText("a".to_string()),
            transition: CompositionState::Composing,
        },
        DeferredClientAction {
            action: ClientAction::AppendText("i".to_string()),
            transition: CompositionState::Composing,
        },
    ];
    let error = anyhow::Error::new(EditSessionFailure::Session(TF_E_LOCKED));

    assert!(requires_action_recovery(&error));
    assert_eq!(deferred_action_suffix(&actions, 0), actions);
}

#[test]
fn edit_session_callback_failure_requires_server_resynchronization_before_replay() {
    let error = anyhow::Error::new(EditSessionFailure::Callback(TF_E_LOCKED));

    assert!(requires_action_recovery(&error));
    assert!(requires_server_resynchronization(&error));
}

#[test]
fn final_remove_does_not_materialize_a_stale_non_empty_server_candidate() {
    let stale_candidates = candidates(&["亜"], &[""], "あ", &[1]);

    assert!(
        TextServiceFactory::select_candidate_for_remove_text_transition(
            &stale_candidates,
            0,
            &CompositionState::None,
        )
        .is_none()
    );
    assert!(
        TextServiceFactory::select_candidate_for_remove_text_transition(
            &stale_candidates,
            0,
            &CompositionState::Composing,
        )
        .is_some()
    );
}

#[test]
fn final_remove_leaves_terminal_end_to_the_followup_action() {
    let actions = vec![
        DeferredClientAction {
            action: ClientAction::RemoveText,
            transition: CompositionState::None,
        },
        DeferredClientAction {
            action: ClientAction::EndComposition,
            transition: CompositionState::None,
        },
    ];

    assert!(TextServiceFactory::followup_owns_terminal_end(&actions, 0));
    assert!(!TextServiceFactory::followup_owns_terminal_end(&actions, 1));

    let composing_remove = vec![DeferredClientAction {
        action: ClientAction::RemoveText,
        transition: CompositionState::Composing,
    }];
    assert!(!TextServiceFactory::followup_owns_terminal_end(
        &composing_remove,
        0,
    ));
}

#[test]
fn first_clause_partial_commit_defers_only_its_preparatory_moves_ui() {
    let batch = |steps: Vec<ClientAction>| {
        steps
            .into_iter()
            .map(|action| DeferredClientAction {
                action,
                transition: CompositionState::Composing,
            })
            .collect::<Vec<_>>()
    };
    let actions = batch(vec![
        ClientAction::MoveClause(-1),
        ClientAction::MoveClause(-1),
        ClientAction::ShrinkText(String::new()),
    ]);
    assert!(TextServiceFactory::followup_owns_partial_commit_ui(
        &actions, 0
    ));
    assert!(TextServiceFactory::followup_owns_partial_commit_ui(
        &actions, 1
    ));
    assert!(!TextServiceFactory::followup_owns_partial_commit_ui(
        &actions, 2
    ));
    assert!(!TextServiceFactory::followup_owns_partial_commit_ui(
        &actions, 3
    ));

    for steps in [
        vec![ClientAction::MoveClause(-1)],
        vec![ClientAction::MoveClause(-1), ClientAction::EndComposition],
        vec![
            ClientAction::MoveClause(1),
            ClientAction::ShrinkText(String::new()),
        ],
        vec![
            ClientAction::MoveClause(-1),
            ClientAction::AppendText(String::new()),
            ClientAction::ShrinkText(String::new()),
        ],
        vec![
            ClientAction::MoveClause(-1),
            ClientAction::ShrinkText(String::new()),
            ClientAction::EndComposition,
        ],
    ] {
        assert!(!TextServiceFactory::followup_owns_partial_commit_ui(
            &batch(steps),
            0
        ));
    }
}

#[test]
fn terminal_end_reuses_only_a_delivered_preceding_ui_cleanup() {
    assert!(TextServiceFactory::preceding_action_sent_terminal_ui_cleanup(Some(0), 1));
    assert!(
        !TextServiceFactory::preceding_action_sent_terminal_ui_cleanup(None, 1),
        "an unavailable first hide must be retried by EndComposition"
    );
    assert!(
        !TextServiceFactory::preceding_action_sent_terminal_ui_cleanup(Some(0), 2),
        "only the immediately preceding delivery can suppress the retry"
    );
    assert!(!TextServiceFactory::preceding_action_sent_terminal_ui_cleanup(Some(0), 0,));
}

#[test]
fn direct_commit_followup_owns_terminal_ui_cleanup_only_for_terminal_transition() {
    let terminal_direct_commit = vec![
        DeferredClientAction {
            action: ClientAction::EndComposition,
            transition: CompositionState::None,
        },
        DeferredClientAction {
            action: ClientAction::CommitTextDirect("、".to_string()),
            transition: CompositionState::None,
        },
    ];
    assert!(TextServiceFactory::followup_owns_terminal_ui_cleanup(
        &terminal_direct_commit,
        0,
    ));

    let composing_direct_commit = vec![
        terminal_direct_commit[0].clone(),
        DeferredClientAction {
            action: ClientAction::CommitTextDirect("、".to_string()),
            transition: CompositionState::Composing,
        },
    ];
    assert!(!TextServiceFactory::followup_owns_terminal_ui_cleanup(
        &composing_direct_commit,
        0,
    ));

    let ordinary_followup = vec![
        terminal_direct_commit[0].clone(),
        DeferredClientAction {
            action: ClientAction::SetIMEMode(InputMode::Latin),
            transition: CompositionState::None,
        },
    ];
    assert!(!TextServiceFactory::followup_owns_terminal_ui_cleanup(
        &ordinary_followup,
        0,
    ));
    assert!(!TextServiceFactory::followup_owns_terminal_ui_cleanup(
        &terminal_direct_commit,
        1,
    ));
}

#[test]
fn punctuation_terminal_cleanup_runs_once_after_direct_commit() {
    let actions = vec![
        DeferredClientAction {
            action: ClientAction::EndComposition,
            transition: CompositionState::None,
        },
        DeferredClientAction {
            action: ClientAction::CommitTextDirect("、".to_string()),
            transition: CompositionState::None,
        },
    ];
    let order = std::cell::RefCell::new(Vec::new());

    TextServiceFactory::run_terminal_action_cleanup(
        TextServiceFactory::followup_owns_terminal_ui_cleanup(&actions, 0),
        || {
            order.borrow_mut().push("end-current");
            Ok(())
        },
        || {
            order.borrow_mut().push("hide");
            Ok(WindowRpcDelivery::Sent)
        },
    )
    .expect("the current composition should end");
    TextServiceFactory::run_terminal_action_cleanup(
        false,
        || {
            order
                .borrow_mut()
                .extend(["start-direct", "set-direct", "end-direct"]);
            Ok(())
        },
        || {
            order.borrow_mut().push("hide");
            Ok(WindowRpcDelivery::Sent)
        },
    )
    .expect("the standalone punctuation composition should commit");

    assert_eq!(
        *order.borrow(),
        [
            "end-current",
            "start-direct",
            "set-direct",
            "end-direct",
            "hide"
        ]
    );
}

#[test]
fn delegated_terminal_ui_cleanup_is_reclaimed_after_sequence_failure() {
    assert!(
        TextServiceFactory::terminal_ui_cleanup_required_after_failure(
            &CompositionState::Composing,
            true,
        )
    );
    assert!(
        TextServiceFactory::terminal_ui_cleanup_required_after_failure(
            &CompositionState::None,
            false,
        )
    );
    assert!(
        !TextServiceFactory::terminal_ui_cleanup_required_after_failure(
            &CompositionState::Composing,
            false,
        ),
        "a non-terminal failure without delegated ownership must preserve its UI"
    );
}

#[test]
fn terminal_end_commits_tsf_before_waiting_for_ui_cleanup() {
    let order = std::cell::RefCell::new(Vec::new());

    TextServiceFactory::run_terminal_action_cleanup(
        false,
        || {
            order.borrow_mut().push("end");
            Ok(())
        },
        || {
            order.borrow_mut().push("hide");
            Ok(WindowRpcDelivery::Sent)
        },
    )
    .expect("terminal cleanup should succeed");

    assert_eq!(*order.borrow(), ["end", "hide"]);
}

#[test]
fn terminal_end_still_hides_ui_after_tsf_failure_and_preserves_the_tsf_error() {
    let order = std::cell::RefCell::new(Vec::new());

    let error = TextServiceFactory::run_terminal_action_cleanup(
        false,
        || {
            order.borrow_mut().push("end");
            anyhow::bail!("tsf end failed")
        },
        || {
            order.borrow_mut().push("hide");
            Ok(WindowRpcDelivery::Sent)
        },
    )
    .expect_err("TSF failure must remain visible to recovery");

    assert_eq!(*order.borrow(), ["end", "hide"]);
    assert!(error.to_string().contains("tsf end failed"));
}

#[test]
fn terminal_direct_commit_still_hides_ui_after_tsf_failure() {
    let order = std::cell::RefCell::new(Vec::new());

    let error = TextServiceFactory::run_terminal_action_cleanup(
        false,
        || {
            order.borrow_mut().extend(["start-direct", "set-direct"]);
            anyhow::bail!("direct set failed")
        },
        || {
            order.borrow_mut().push("hide");
            Ok(WindowRpcDelivery::Sent)
        },
    )
    .expect_err("the TSF failure must remain visible to recovery");

    assert_eq!(*order.borrow(), ["start-direct", "set-direct", "hide"]);
    assert!(error.to_string().contains("direct set failed"));
}

#[test]
fn terminal_end_skips_duplicate_ui_cleanup_after_terminal_remove() {
    let order = std::cell::RefCell::new(Vec::new());

    TextServiceFactory::run_terminal_action_cleanup(
        true,
        || {
            order.borrow_mut().push("end");
            Ok(())
        },
        || {
            order.borrow_mut().push("hide");
            Ok(WindowRpcDelivery::Sent)
        },
    )
    .expect("terminal cleanup should succeed");

    assert_eq!(*order.borrow(), ["end"]);
}

#[test]
fn terminal_end_does_not_replay_after_ui_cleanup_failure() {
    let order = std::cell::RefCell::new(Vec::new());

    TextServiceFactory::run_terminal_action_cleanup(
        false,
        || {
            order.borrow_mut().push("end");
            Ok(())
        },
        || -> anyhow::Result<WindowRpcDelivery> {
            order.borrow_mut().push("hide");
            anyhow::bail!("candidate window unavailable")
        },
    )
    .expect("an irreversible TSF commit must not be replayed after a UI failure");

    assert_eq!(*order.borrow(), ["end", "hide"]);
}

#[test]
fn language_bar_toggle_joins_deferred_action_and_input_replay() {
    let deferred_action = DeferredClientAction {
        action: ClientAction::AppendText("a".to_string()),
        transition: CompositionState::Composing,
    };
    let mut composition = Composition::default();
    assert!(!language_bar_toggle_requires_deferred_replay(&composition));

    composition.deferred_actions.push(deferred_action.clone());
    assert!(language_bar_toggle_requires_deferred_replay(&composition));

    composition.deferred_actions.clear();
    composition
        .deferred_inputs
        .push_back(DeferredInputEvent::Actions(vec![deferred_action]));
    assert!(language_bar_toggle_requires_deferred_replay(&composition));
}

#[test]
fn second_language_bar_click_preserves_absolute_target_during_deferred_replay() {
    // Actual mode is Latin, while the first click has a pending Kana request. The language-bar
    // computes Latin for the second click. Replaying that click must therefore set Latin
    // absolutely instead of toggling the still-actual Latin state to Kana again.
    let target = InputMode::Latin;
    assert_eq!(
        language_bar_deferred_action(&target, true),
        UserAction::InputModeOff
    );

    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let deferred = DeferredUserAction {
        action: language_bar_deferred_action(&target, true),
        is_shift_pressed: false,
        is_shift_key: false,
        shift_alphabet_shortcut: false,
    };
    let (_, actions) = TextServiceFactory::plan_deferred_user_action(
        &Composition::default(),
        &deferred,
        &InputMode::Latin,
        &app_config,
        &romaji_lookup,
    )
    .expect("an absolute mode target must remain plannable");

    assert_eq!(actions, vec![ClientAction::SetIMEMode(InputMode::Latin)]);
}

#[test]
fn queued_language_bar_clicks_without_pending_request_preserve_toggle_parity() {
    assert_eq!(
        language_bar_deferred_action(&InputMode::Kana, false),
        UserAction::ToggleInputMode
    );

    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let deferred = DeferredUserAction {
        action: language_bar_deferred_action(&InputMode::Kana, false),
        is_shift_pressed: false,
        is_shift_key: false,
        shift_alphabet_shortcut: false,
    };
    let mut projection = DeferredProjection {
        // The first queued click already projected actual Latin to Kana.
        mode: InputMode::Kana,
        state: CompositionState::None,
        raw_input: String::new(),
        temporary_latin: false,
        temporary_latin_shift_pending: false,
        reliable: true,
    };
    let (_, actions) = TextServiceFactory::plan_deferred_user_action(
        &Composition::default(),
        &deferred,
        &projection.mode,
        &app_config,
        &romaji_lookup,
    )
    .expect("the second queued click must remain plannable");
    let deferred_actions = actions
        .into_iter()
        .map(|action| DeferredClientAction {
            action,
            transition: CompositionState::None,
        })
        .collect::<Vec<_>>();
    TextServiceFactory::apply_actions_to_deferred_projection(&mut projection, &deferred_actions);

    assert_eq!(projection.mode, InputMode::Latin);
}

#[test]
fn deferred_mode_switch_rejects_focus_composition_and_generation_changes() {
    assert!(mode_switch_request_is_current(7, 7, true, true));
    assert!(!mode_switch_request_is_current(7, 7, false, true));
    assert!(!mode_switch_request_is_current(7, 7, true, false));
    assert!(!mode_switch_request_is_current(7, 8, true, true));
}

#[test]
fn idle_mode_switch_rejects_focus_new_composition_and_generation_changes() {
    assert!(idle_mode_switch_request_is_current(7, 7, true, true));
    assert!(!idle_mode_switch_request_is_current(7, 7, false, true));
    assert!(!idle_mode_switch_request_is_current(7, 7, true, false));
    assert!(!idle_mode_switch_request_is_current(7, 8, true, true));
}

#[test]
fn deferred_backspace_is_replanned_against_recovered_input() {
    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let composition = Composition {
        state: CompositionState::Composing,
        raw_input: "ka".to_string(),
        ..Composition::default()
    };
    let deferred = DeferredUserAction {
        action: UserAction::Backspace,
        is_shift_pressed: false,
        is_shift_key: false,
        shift_alphabet_shortcut: false,
    };

    let (transition, actions) = TextServiceFactory::plan_deferred_user_action(
        &composition,
        &deferred,
        &InputMode::Kana,
        &app_config,
        &romaji_lookup,
    )
    .expect("backspace should remain handled after recovery");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(actions, vec![ClientAction::RemoveText]);
}

#[test]
fn deferred_projection_decides_handledness_after_queued_mode_change() {
    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let composition = Composition::default();
    let input = DeferredUserAction {
        action: UserAction::Input('a'),
        is_shift_pressed: false,
        is_shift_key: false,
        shift_alphabet_shortcut: false,
    };
    let mut projection = DeferredProjection {
        mode: InputMode::Kana,
        state: CompositionState::None,
        raw_input: String::new(),
        temporary_latin: false,
        temporary_latin_shift_pending: false,
        reliable: true,
    };
    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &[DeferredClientAction {
            action: ClientAction::SetIMEMode(InputMode::Latin),
            transition: CompositionState::None,
        }],
    );

    assert!(TextServiceFactory::plan_deferred_user_action(
        &composition,
        &input,
        &projection.mode,
        &app_config,
        &romaji_lookup,
    )
    .is_none());

    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &[DeferredClientAction {
            action: ClientAction::SetIMEMode(InputMode::Kana),
            transition: CompositionState::None,
        }],
    );
    assert!(TextServiceFactory::plan_deferred_user_action(
        &composition,
        &input,
        &projection.mode,
        &app_config,
        &romaji_lookup,
    )
    .is_some());
}

#[test]
fn deferred_projection_preserves_shift_transition_order() {
    let mut projection = DeferredProjection {
        mode: InputMode::Kana,
        state: CompositionState::Composing,
        raw_input: String::new(),
        temporary_latin: true,
        temporary_latin_shift_pending: false,
        reliable: true,
    };
    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &[
            DeferredClientAction {
                action: ClientAction::SetTemporaryLatinShiftPending(true),
                transition: CompositionState::Composing,
            },
            DeferredClientAction {
                action: ClientAction::SetTemporaryLatin(false),
                transition: CompositionState::Composing,
            },
            DeferredClientAction {
                action: ClientAction::SetTemporaryLatinShiftPending(false),
                transition: CompositionState::Composing,
            },
        ],
    );

    assert!(!projection.temporary_latin);
    assert!(!projection.temporary_latin_shift_pending);
}

#[test]
fn deferred_projection_tracks_raw_input_before_navigation() {
    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let mut projection = DeferredProjection {
        mode: InputMode::Kana,
        state: CompositionState::Composing,
        raw_input: String::new(),
        temporary_latin: false,
        temporary_latin_shift_pending: false,
        reliable: true,
    };
    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &[
            DeferredClientAction {
                action: ClientAction::AppendText("a".to_string()),
                transition: CompositionState::Composing,
            },
            DeferredClientAction {
                action: ClientAction::AppendText("b".to_string()),
                transition: CompositionState::Composing,
            },
            DeferredClientAction {
                action: ClientAction::RemoveText,
                transition: CompositionState::Composing,
            },
        ],
    );
    let projected_composition = Composition {
        state: projection.state.clone(),
        raw_input: projection.raw_input.clone(),
        ..Composition::default()
    };
    let left = DeferredUserAction {
        action: UserAction::Navigation(Navigation::Left),
        is_shift_pressed: false,
        is_shift_key: false,
        shift_alphabet_shortcut: false,
    };

    assert_eq!(projection.raw_input, "a");
    assert!(!projection.reliable);
    assert!(TextServiceFactory::plan_deferred_user_action(
        &projected_composition,
        &left,
        &projection.mode,
        &app_config,
        &romaji_lookup,
    )
    .is_some());
}

#[test]
fn deferred_projection_marks_backend_dependent_transitions_unreliable() {
    let mut projection = DeferredProjection {
        mode: InputMode::Kana,
        state: CompositionState::Composing,
        raw_input: "kana".to_string(),
        temporary_latin: false,
        temporary_latin_shift_pending: false,
        reliable: true,
    };

    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &[DeferredClientAction {
            action: ClientAction::ShrinkText(String::new()),
            transition: CompositionState::Composing,
        }],
    );

    assert!(!projection.reliable);

    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &[
            DeferredClientAction {
                action: ClientAction::EndComposition,
                transition: CompositionState::None,
            },
            DeferredClientAction {
                action: ClientAction::SetIMEMode(InputMode::Latin),
                transition: CompositionState::None,
            },
        ],
    );
    assert!(projection.reliable);
    assert_eq!(projection.state, CompositionState::None);
    assert_eq!(projection.mode, InputMode::Latin);

    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let reset_composition = Composition::default();
    for action in [
        UserAction::Navigation(Navigation::Left),
        UserAction::Input('a'),
    ] {
        let input = DeferredUserAction {
            action,
            is_shift_pressed: false,
            is_shift_key: false,
            shift_alphabet_shortcut: false,
        };
        assert!(TextServiceFactory::plan_deferred_user_action(
            &reset_composition,
            &input,
            &projection.mode,
            &app_config,
            &romaji_lookup,
        )
        .is_none());
    }
}

pub(super) fn row(input: &str, output: &str, next_input: &str) -> RomajiRule {
    RomajiRule {
        input: input.to_string(),
        output: output.to_string(),
        next_input: next_input.to_string(),
    }
}

pub(super) fn candidates(
    texts: &[&str],
    sub_texts: &[&str],
    hiragana: &str,
    corresponding_count: &[i32],
) -> Candidates {
    Candidates {
        context_epoch: 0,
        explicit_selection: None,
        texts: texts.iter().map(|value| (*value).to_string()).collect(),
        sub_texts: sub_texts.iter().map(|value| (*value).to_string()).collect(),
        hiragana: hiragana.to_string(),
        corresponding_count: corresponding_count.to_vec(),
        candidate_ids: (1..=texts.len() as u64).collect(),
        canonical_raw_input: None,
    }
}

fn learning_action(scope: LearningCommitScope, kind: LearningCommitKind) -> ClientAction {
    ClientAction::CommitLearning {
        scope,
        kind,
        was_temporary_latin: false,
    }
}

#[test]
fn mixed_input_edit_postamble_adopts_canonical_order_and_partial_commit_identity() {
    let mut inserted = candidates(&["gooxgle"], &[""], "gooxgle", &[7]);
    inserted.canonical_raw_input = Some("gooxgle".into());
    let mut local_prediction = "googlex".to_string();
    TextServiceFactory::reconcile_canonical_input_after_edit(
        &ClientAction::AppendText("x".into()),
        &inserted,
        &mut local_prediction,
    );
    assert_eq!(local_prediction, "gooxgle");

    let mut remainder = candidates(&["gleで検索"], &[""], "gleでけんさく", &[12]);
    remainder.canonical_raw_input = Some("gledekensaku".into());
    TextServiceFactory::reconcile_canonical_input_after_edit(
        &ClientAction::ShrinkTextRaw(String::new()),
        &remainder,
        &mut local_prediction,
    );
    assert_eq!(local_prediction, "gledekensaku");
    assert_eq!(local_prediction.chars().count(), 12);
    assert_eq!(
        TextServiceFactory::current_raw_input_suffix("inputdesu", 3),
        "utdesu"
    );
}

pub(super) fn actual_future_snapshot(
    clause_preview: &str,
    suffix: &str,
    raw_input: &str,
    raw_hiragana: &str,
    corresponding_count: i32,
) -> FutureClauseSnapshot {
    TextServiceFactory::build_future_clause_snapshot(
        clause_preview,
        suffix,
        raw_input,
        raw_hiragana,
        "",
        corresponding_count,
        0,
        &candidates(
            &[clause_preview],
            &[suffix],
            raw_hiragana,
            &[corresponding_count],
        ),
    )
}

mod integration_patterns;
mod key_recovery;
mod snapshot_restore;
pub(super) mod stateful_harness;
mod symbol_and_width;

#[test]
fn reducer_plans_composition_start_without_tsf_or_ipc_state() {
    let (_, actions) = CompositionReducer::plan_actions_for_user_action(
        &Composition::default(),
        &UserAction::Input('a'),
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("input should start composition");

    assert_eq!(
        actions,
        vec![
            ClientAction::StartComposition,
            ClientAction::AppendText("a".to_string())
        ]
    );
}

#[test]
fn reconversion_shortcuts_require_the_exact_configured_modifiers() {
    let none = ModifierState {
        shift: false,
        ctrl: false,
        alt: false,
        win: false,
    };
    assert!(reconversion_shortcut_matches(
        ReconversionKey::Convert,
        0x1c,
        none
    ));
    assert!(reconversion_shortcut_matches(
        ReconversionKey::ShiftConvert,
        0x1c,
        ModifierState {
            shift: true,
            ..none
        }
    ));
    assert!(reconversion_shortcut_matches(
        ReconversionKey::Space,
        0x20,
        none
    ));
    assert!(reconversion_shortcut_matches(
        ReconversionKey::WinSlash,
        0xbf,
        ModifierState { win: true, ..none }
    ));

    assert!(!reconversion_shortcut_matches(
        ReconversionKey::Convert,
        0x1c,
        ModifierState {
            shift: true,
            ..none
        }
    ));
    assert!(!reconversion_shortcut_matches(
        ReconversionKey::Space,
        0x20,
        ModifierState { ctrl: true, ..none }
    ));
    assert!(!reconversion_shortcut_matches(
        ReconversionKey::WinSlash,
        0xbf,
        ModifierState {
            ctrl: true,
            win: true,
            ..none
        }
    ));
    assert!(!reconversion_shortcut_matches(
        ReconversionKey::Disabled,
        0x1c,
        none
    ));
}

#[test]
fn standard_reconversion_is_only_exposed_for_idle_win_slash() {
    assert!(standard_reconversion_available(
        ReconversionKey::WinSlash,
        &CompositionState::None
    ));
    assert!(!standard_reconversion_available(
        ReconversionKey::Convert,
        &CompositionState::None
    ));
    assert!(!standard_reconversion_available(
        ReconversionKey::WinSlash,
        &CompositionState::Previewing
    ));
}

#[test]
fn escape_restores_the_original_text_during_reconversion() {
    for state in [CompositionState::Composing, CompositionState::Previewing] {
        let composition = Composition {
            state,
            preview: "感じ".to_string(),
            reconversion_original: Some("漢字".to_string()),
            ..Composition::default()
        };

        let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
            &composition,
            &UserAction::Escape,
            &InputMode::Kana,
            false,
            &AppConfig::default(),
            false,
        )
        .expect("escape should cancel reconversion");

        assert_eq!(transition, CompositionState::None);
        assert_eq!(
            actions,
            vec![
                ClientAction::RestoreReconversionOriginal,
                ClientAction::EndComposition
            ]
        );
    }
}

#[test]
fn escape_keeps_the_existing_removal_plan_outside_reconversion() {
    let composition = Composition {
        state: CompositionState::Previewing,
        preview: "感じ".to_string(),
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Escape,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("escape should cancel ordinary conversion");

    assert_eq!(
        actions,
        vec![ClientAction::RemoveText, ClientAction::EndComposition]
    );
}

#[test]
fn convert_key_cycles_candidates_in_an_active_composition() {
    let composition = Composition {
        state: CompositionState::Previewing,
        raw_input: "kanji".to_string(),
        ..Composition::default()
    };
    let app_config = AppConfig::default();

    let reconvert = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Reconvert,
        &InputMode::Kana,
        false,
        &app_config,
        false,
    );
    let space = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Space,
        &InputMode::Kana,
        false,
        &app_config,
        false,
    );

    assert_eq!(reconvert, space);
}

#[test]
fn reconversion_consumes_edits_that_require_an_ambiguous_server_reading() {
    let composition = Composition {
        state: CompositionState::Previewing,
        raw_input: "きょう".to_string(),
        reconversion_original: Some("橋".to_string()),
        ..Composition::default()
    };
    let app_config = AppConfig::default();

    for action in [
        UserAction::Backspace,
        UserAction::Delete,
        UserAction::Navigation(Navigation::Left),
        UserAction::Function(Function::Six),
        UserAction::AdjustClauseBoundary(1),
    ] {
        assert!(reconversion_action_requires_reading_state(&action));
        assert_eq!(
            TextServiceFactory::plan_actions_for_user_action(
                &composition,
                &action,
                &InputMode::Kana,
                false,
                &app_config,
                false,
            ),
            Some((CompositionState::Previewing, Vec::new()))
        );
    }

    let safe_candidate_cycle = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Space,
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("candidate cycling remains available");
    assert!(!safe_candidate_cycle.1.is_empty());
}

#[test]
fn append_result_indicates_server_reset_when_result_only_contains_appended_input() {
    let previous_candidates = candidates(&["感じ"], &[""], "かんじ", &[5]);
    let appended_candidates = candidates(&["k"], &[""], "k", &[1]);

    assert!(TextServiceFactory::append_result_indicates_server_reset(
        "kanji",
        &previous_candidates,
        "k",
        &appended_candidates,
    ));
}

#[test]
fn append_result_does_not_indicate_server_reset_when_result_extends_previous_input() {
    let previous_candidates = candidates(&["感じ"], &[""], "かんじ", &[5]);
    let appended_candidates = candidates(&["感じk"], &[""], "かんじk", &[6]);

    assert!(!TextServiceFactory::append_result_indicates_server_reset(
        "kanji",
        &previous_candidates,
        "k",
        &appended_candidates,
    ));
}

#[test]
fn append_result_does_not_indicate_server_reset_for_romaji_rewrite() {
    let previous_candidates = candidates(&["n"], &[""], "n", &[1]);
    let appended_candidates = candidates(&["な"], &[""], "な", &[2]);

    assert!(!TextServiceFactory::append_result_indicates_server_reset(
        "n",
        &previous_candidates,
        "a",
        &appended_candidates,
    ));
}

#[test]
fn client_composition_state_is_empty_when_all_buffers_are_empty() {
    assert!(!TextServiceFactory::has_client_composition_state(
        "",
        "",
        "",
        "",
        &Candidates::default(),
    ));
}

#[test]
fn client_composition_state_is_present_when_candidates_remain() {
    assert!(TextServiceFactory::has_client_composition_state(
        "",
        "",
        "",
        "",
        &candidates(&["漢字"], &[""], "かんじ", &[5]),
    ));
}

#[test]
fn delayed_candidate_window_does_not_show_on_composition_start() {
    let mut app_config = AppConfig::default();
    app_config.general.show_candidate_window_after_space = true;

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &Composition::default(),
        &UserAction::Input('a'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("input should start composition");

    assert_eq!(
        actions,
        vec![
            ClientAction::StartComposition,
            ClientAction::AppendText("a".to_string())
        ]
    );
}

#[test]
fn delayed_candidate_window_shows_when_space_opens_preview() {
    let mut app_config = AppConfig::default();
    app_config.general.show_candidate_window_after_space = true;
    let composition = Composition {
        state: CompositionState::Composing,
        raw_input: "a".to_string(),
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Space,
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("space should enter preview");

    assert_eq!(
        actions,
        vec![
            ClientAction::ShowCandidateWindow,
            ClientAction::SetSelection(SetSelectionType::Down)
        ]
    );
}

#[test]
fn space_preview_does_not_commit_learning() {
    let composition = Composition {
        state: CompositionState::Composing,
        raw_input: "a".to_string(),
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Space,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("space should enter preview");

    assert!(!actions
        .iter()
        .any(|action| matches!(action, ClientAction::CommitLearning { .. })));
}

#[test]
fn learning_candidate_filter_skips_short_latin_and_temporary_latin() {
    let short_reading = candidates(&["は"], &[""], "は", &[1]);
    let latin = candidates(&["abc"], &[""], "abc", &[3]);
    let japanese = candidates(&["私"], &[""], "わたし", &[3]);

    assert!(TextServiceFactory::collect_learning_candidate_ids(
        LearningCommitScope::CurrentClause,
        0,
        &short_reading,
        &[],
        &[],
        false,
    )
    .is_empty());
    assert!(TextServiceFactory::collect_learning_candidate_ids(
        LearningCommitScope::CurrentClause,
        0,
        &latin,
        &[],
        &[],
        false,
    )
    .is_empty());
    assert!(TextServiceFactory::collect_learning_candidate_ids(
        LearningCommitScope::CurrentClause,
        0,
        &japanese,
        &[],
        &[],
        true,
    )
    .is_empty());
    assert_eq!(
        TextServiceFactory::collect_learning_candidate_ids(
            LearningCommitScope::CurrentClause,
            0,
            &japanese,
            &[],
            &[],
            false,
        ),
        vec![1]
    );
}

#[test]
fn display_override_clears_learning_candidate_ids() {
    let mut current_candidates = candidates(&["私", "渡し"], &["", ""], "わたし", &[3, 3]);

    TextServiceFactory::clear_current_learning_candidate_ids(&mut current_candidates);

    assert_eq!(current_candidates.candidate_ids, vec![0, 0]);
    assert!(TextServiceFactory::collect_learning_candidate_ids(
        LearningCommitScope::CurrentClause,
        0,
        &current_candidates,
        &[],
        &[],
        false,
    )
    .is_empty());
}

#[test]
fn candidate_suffix_sync_updates_only_candidates_at_the_active_boundary() {
    let mut current_candidates = candidates(
        &["発表", "はっぴょう", "発表に"],
        &["はっぴょうにのぞむ", "はっぴょうにのぞむ", "のぞむ"],
        "はっぴょうにのぞむ",
        &[8, 8, 10],
    );

    TextServiceFactory::sync_candidate_suffixes_for_boundary(
        &mut current_candidates,
        8,
        "発表に臨む",
    );

    assert_eq!(
        current_candidates.sub_texts,
        vec!["発表に臨む", "発表に臨む", "のぞむ"]
    );
}

#[test]
fn skipped_candidate_window_update_does_not_remember_visibility() {
    assert_eq!(
        TextServiceFactory::delivered_candidate_window_visibility(
            WindowRpcDelivery::SkippedUnavailable,
            Some(true),
        ),
        None
    );
    assert_eq!(
        TextServiceFactory::delivered_candidate_window_visibility(
            WindowRpcDelivery::SkippedUnavailable,
            Some(false),
        ),
        None
    );
    assert_eq!(
        TextServiceFactory::delivered_candidate_window_visibility(WindowRpcDelivery::Sent, None),
        None
    );
    assert_eq!(
        TextServiceFactory::delivered_candidate_window_visibility(
            WindowRpcDelivery::Sent,
            Some(true),
        ),
        Some(true)
    );
}

#[test]
fn input_after_space_conversion_commits_preview_without_ending_tsf_composition() {
    let composition = Composition {
        state: CompositionState::Previewing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('a'),
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("input should commit preview and keep a live TSF composition");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(
        actions,
        vec![ClientAction::CommitPreviewAndAppend {
            committed: "今日は".into(),
            text: "a".to_string(),
            kind: PreviewInputKind::Romaji,
            temporary_latin: false,
        }]
    );
}

#[test]
fn temporary_latin_after_space_conversion_starts_new_direct_composition() {
    let composition = Composition {
        state: CompositionState::Previewing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('Ａ'),
        &InputMode::Kana,
        true,
        &AppConfig::default(),
        true,
    )
    .expect("temporary latin should commit preview and start direct composition");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(
        actions,
        vec![ClientAction::CommitPreviewAndAppend {
            committed: "今日は".into(),
            text: "A".to_string(),
            kind: PreviewInputKind::Direct,
            temporary_latin: true,
        }]
    );
}

#[test]
fn existing_temporary_latin_after_space_conversion_preserves_direct_composition() {
    let composition = Composition {
        state: CompositionState::Previewing,
        temporary_latin: true,
        preview: "AB".to_string(),
        raw_input: "AB".to_string(),
        raw_hiragana: "AB".to_string(),
        corresponding_count: 2,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('c'),
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("existing temporary latin should stay direct after committing preview");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(
        actions,
        vec![ClientAction::CommitPreviewAndAppend {
            committed: "AB".into(),
            text: "c".to_string(),
            kind: PreviewInputKind::Direct,
            temporary_latin: true,
        }]
    );
}

#[test]
fn f10_api_continuation_projects_only_the_uncommitted_w_then_wo() {
    let config = AppConfig::default();
    let lookup = crate::engine::romaji_lookup::RomajiLookup::from_rows(&config.romaji_table.rows);
    let mut composition = Composition {
        state: CompositionState::Composing,
        preview: "あぴ".into(),
        raw_input: "api".into(),
        raw_hiragana: "あぴ".into(),
        corresponding_count: 3,
        ..Composition::default()
    };
    let (state, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Function(Function::Ten),
        &InputMode::Kana,
        false,
        &config,
        false,
    )
    .expect("F10");
    assert_eq!(
        actions,
        [ClientAction::SetTextWithType(SetTextType::HalfLatin)]
    );
    composition.state = state;
    composition.preview = "api".into();
    let (state, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('w'),
        &InputMode::Kana,
        false,
        &config,
        false,
    )
    .expect("continue after F10");
    assert_eq!(
        actions,
        [ClientAction::CommitPreviewAndAppend {
            committed: "api".into(),
            text: "w".into(),
            kind: PreviewInputKind::Romaji,
            temporary_latin: false,
        }]
    );
    composition.deferred_actions = actions
        .into_iter()
        .map(|action| DeferredClientAction {
            action,
            transition: state.clone(),
        })
        .collect();
    let mut projection = TextServiceFactory::deferred_projection(&composition, InputMode::Kana);
    assert_eq!(projection.raw_input, "w");
    assert!(projection.reliable);
    assert!(!projection.temporary_latin);
    let mut projected = composition.clone();
    projected.state = projection.state.clone();
    projected.raw_input.clone_from(&projection.raw_input);
    let (state, actions) = TextServiceFactory::plan_deferred_user_action(
        &projected,
        &DeferredUserAction {
            action: UserAction::Input('o'),
            is_shift_pressed: false,
            is_shift_key: false,
            shift_alphabet_shortcut: false,
        },
        &InputMode::Kana,
        &config,
        &lookup,
    )
    .expect("o extends the new composition");
    assert_eq!(actions, [ClientAction::AppendText("o".into())]);
    TextServiceFactory::apply_actions_to_deferred_projection(
        &mut projection,
        &actions
            .into_iter()
            .map(|action| DeferredClientAction {
                action,
                transition: state.clone(),
            })
            .collect::<Vec<_>>(),
    );
    assert_eq!(projection.raw_input, "wo");
    assert_eq!(
        composition.raw_input, "api",
        "the old document remains intact until execution"
    );
}

#[test]
fn delete_uses_remove_text_path_while_composing() {
    let composition = Composition {
        state: CompositionState::Composing,
        raw_input: "ab".to_string(),
        ..Composition::default()
    };

    let (next_state, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Delete,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("delete should remove composing text");

    assert_eq!(next_state, CompositionState::Composing);
    assert_eq!(actions, vec![ClientAction::RemoveText]);
}

#[test]
fn delete_ends_composition_after_last_character() {
    let composition = Composition {
        state: CompositionState::Previewing,
        raw_input: "a".to_string(),
        ..Composition::default()
    };

    let (next_state, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Delete,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("delete should clear the final composing character");

    assert_eq!(next_state, CompositionState::None);
    assert_eq!(
        actions,
        vec![ClientAction::RemoveText, ClientAction::EndComposition]
    );
}

#[test]
fn live_conversion_reading_respects_setting_and_composition_state() {
    let mut app_config = AppConfig::default();
    let candidates = candidates(&["今位置"], &[""], "こんにちは", &[5]);

    assert_eq!(
        TextServiceFactory::live_conversion_reading(
            &app_config,
            &candidates,
            &CompositionState::Composing,
        ),
        Some("こんにちは")
    );

    app_config.general.show_live_conversion_reading = false;
    assert_eq!(
        TextServiceFactory::live_conversion_reading(
            &app_config,
            &candidates,
            &CompositionState::Composing,
        ),
        None
    );
    assert_eq!(
        TextServiceFactory::live_conversion_reading_update(
            &app_config,
            &candidates,
            &CompositionState::Composing,
        ),
        Some("")
    );

    app_config.general.show_live_conversion_reading = true;
    assert_eq!(
        TextServiceFactory::live_conversion_reading(
            &app_config,
            &candidates,
            &CompositionState::None,
        ),
        None
    );
    assert_eq!(
        TextServiceFactory::live_conversion_reading(
            &app_config,
            &Candidates::default(),
            &CompositionState::Composing,
        ),
        None
    );
}

#[test]
fn ctrl_conversion_shortcuts_are_handled_as_function_keys() {
    let cases = [
        (0x55, Function::Six, SetTextType::Hiragana),
        (0x49, Function::Seven, SetTextType::Katakana),
        (0x4F, Function::Eight, SetTextType::HalfKatakana),
        (0x50, Function::Nine, SetTextType::FullLatin),
        (0x54, Function::Ten, SetTextType::HalfLatin),
    ];

    for (key_code, function, set_text_type) in cases {
        assert_eq!(
            TextServiceFactory::ctrl_conversion_shortcut_function(key_code, true, false),
            Some(function)
        );
        assert_eq!(
            TextServiceFactory::set_text_type_for_function(function),
            set_text_type
        );
    }
}

#[test]
fn ctrl_conversion_shortcuts_do_not_capture_non_ctrl_or_alt_modified_keys() {
    assert_eq!(
        TextServiceFactory::ctrl_conversion_shortcut_function(0x55, false, false),
        None
    );
    assert_eq!(
        TextServiceFactory::ctrl_conversion_shortcut_function(0x55, true, true),
        None
    );
    assert_eq!(
        TextServiceFactory::ctrl_conversion_shortcut_function(0x41, true, false),
        None
    );
}

#[test]
fn eisu_shortcut_matches_ms_ime_capslock_rules_by_keyboard_layout() {
    assert!(TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        false,
        false,
        false,
        CapsLockKeyboardLayout::Japanese
    ));
    assert!(TextServiceFactory::is_eisu_shortcut(
        0xF0,
        LPARAM(0x003A0000),
        false,
        false,
        false,
        CapsLockKeyboardLayout::Japanese
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0xF0,
        LPARAM(0x003A0000),
        true,
        false,
        false,
        CapsLockKeyboardLayout::Japanese
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        true,
        false,
        false,
        CapsLockKeyboardLayout::Japanese
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        false,
        false,
        false,
        CapsLockKeyboardLayout::English
    ));
    assert!(TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        true,
        false,
        false,
        CapsLockKeyboardLayout::English
    ));
    assert!(TextServiceFactory::is_eisu_shortcut(
        0xF0,
        LPARAM(0x003A0000),
        true,
        false,
        false,
        CapsLockKeyboardLayout::English
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0xF0,
        LPARAM(0x002A0000),
        true,
        false,
        false,
        CapsLockKeyboardLayout::English
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0xF0,
        LPARAM(0x003A0000),
        false,
        false,
        false,
        CapsLockKeyboardLayout::English
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        false,
        true,
        false,
        CapsLockKeyboardLayout::Japanese
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        false,
        false,
        true,
        CapsLockKeyboardLayout::Japanese
    ));
    assert!(!TextServiceFactory::is_eisu_shortcut(
        0x41,
        LPARAM(0),
        false,
        false,
        false,
        CapsLockKeyboardLayout::Japanese
    ));
}

#[test]
fn stale_tracked_shift_is_limited_to_eisu_shortcut_fallback() {
    let stale_state = ShiftKeyState {
        physical: false,
        tracked: true,
    };

    let shift_alphabet_shortcut =
        TextServiceFactory::is_shift_alphabet_shortcut(WPARAM(0x41), stale_state.for_regular_key());
    assert!(!shift_alphabet_shortcut);

    let app_config = AppConfig::default();
    let romaji_lookup =
        crate::engine::romaji_lookup::RomajiLookup::from_rows(&app_config.romaji_table.rows);
    let (_, actions) = TextServiceFactory::plan_deferred_user_action(
        &Composition::default(),
        &DeferredUserAction {
            action: UserAction::Input('a'),
            is_shift_pressed: stale_state.for_regular_key(),
            is_shift_key: false,
            shift_alphabet_shortcut,
        },
        &InputMode::Kana,
        &app_config,
        &romaji_lookup,
    )
    .expect("ordinary alphabet input should remain plannable after a stale tracked Shift");
    assert_eq!(
        actions,
        vec![
            ClientAction::StartComposition,
            ClientAction::AppendText("a".to_string())
        ]
    );

    assert!(TextServiceFactory::is_eisu_shortcut(
        0x14,
        LPARAM(0),
        stale_state.for_eisu_shortcut(),
        false,
        false,
        CapsLockKeyboardLayout::English
    ));

    let pressed_state = ShiftKeyState {
        physical: true,
        tracked: false,
    };
    assert!(TextServiceFactory::is_shift_alphabet_shortcut(
        WPARAM(0x41),
        pressed_state.for_regular_key()
    ));
}

#[test]
fn keyboard_layout_uses_current_keyboard_type_before_legacy_registry_override() {
    assert_eq!(
        TextServiceFactory::caps_lock_keyboard_layout_from_sources(
            Some(4),
            Some("kbd106.dll"),
            Some("PCAT_106KEY")
        ),
        CapsLockKeyboardLayout::English
    );
    assert_eq!(
        TextServiceFactory::caps_lock_keyboard_layout_from_sources(
            Some(7),
            Some("kbd101.dll"),
            Some("PCAT_101KEY")
        ),
        CapsLockKeyboardLayout::Japanese
    );
}

#[test]
fn keyboard_layout_falls_back_to_hardware_registry_for_unknown_keyboard_type() {
    assert_eq!(
        TextServiceFactory::caps_lock_keyboard_layout_from_sources(None, None, None),
        CapsLockKeyboardLayout::Japanese
    );
    assert_eq!(
        TextServiceFactory::caps_lock_keyboard_layout_from_sources(
            Some(0x51),
            Some("kbd106.dll"),
            Some("PCAT_106KEY")
        ),
        CapsLockKeyboardLayout::Japanese
    );
    assert_eq!(
        TextServiceFactory::caps_lock_keyboard_layout_from_sources(
            Some(0x51),
            Some("kbd101.dll"),
            Some("PCAT_101KEY")
        ),
        CapsLockKeyboardLayout::English
    );
    assert_eq!(
        TextServiceFactory::caps_lock_keyboard_layout_from_sources(
            Some(0x51),
            None,
            Some("PCAT_101KEY")
        ),
        CapsLockKeyboardLayout::English
    );
}

#[test]
fn kana_input_lowercases_ascii_uppercase_from_capslock() {
    assert_eq!(
        TextServiceFactory::input_text_for_mode('A', &InputMode::Kana),
        "a"
    );
    assert_eq!(
        TextServiceFactory::input_text_for_mode('A', &InputMode::Latin),
        "A"
    );
    assert_eq!(
        TextServiceFactory::input_text_for_mode('Ａ', &InputMode::Kana),
        "Ａ"
    );
}

#[test]
fn right_arrow_prepares_clause_navigation_without_initial_move() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "いい加減統一しろ".to_string(),
        raw_input: "iikagentouitusiro".to_string(),
        raw_hiragana: "いいかげんとういつしろ".to_string(),
        corresponding_count: 17,
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Navigation(Navigation::Right),
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("right arrow should prepare clause navigation");

    assert_eq!(
        actions,
        vec![ClientAction::EnsureClauseNavigationReady {
            prepare_future_clauses: true,
        }]
    );
}

#[test]
fn initial_left_arrow_defers_batch_move_ui_sync_until_last_clause() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "いい加減統一しろ".to_string(),
        raw_input: "iikagentouitusiro".to_string(),
        raw_hiragana: "いいかげんとういつしろ".to_string(),
        corresponding_count: 17,
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Navigation(Navigation::Left),
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("left arrow should prepare navigation and move to the last clause");

    assert_eq!(
        actions,
        vec![
            ClientAction::EnsureClauseNavigationReady {
                prepare_future_clauses: false,
            },
            ClientAction::MoveClause(TextServiceFactory::MOVE_CLAUSE_TO_LAST),
        ]
    );

    assert!(TextServiceFactory::should_defer_clause_navigation_ready_sync(&actions, 0));
    assert!(!TextServiceFactory::should_defer_clause_navigation_ready_sync(&actions, 1));
}

#[test]
fn applied_clause_navigation_ready_sync_shows_candidate_window() {
    assert_eq!(
        TextServiceFactory::clause_navigation_ready_ui_sync(ClauseActionEffect::applied(true)),
        Some(ClauseNavigationReadyUiSync {
            update_pos: true,
            visible: Some(true),
        })
    );
    assert_eq!(
        TextServiceFactory::clause_navigation_ready_ui_sync(ClauseActionEffect::skipped()),
        None
    );
}

#[test]
fn deferred_clause_navigation_ready_sync_preserves_candidate_window_show_request() {
    let deferred_sync = Some(ClauseNavigationReadyUiSync {
        update_pos: true,
        visible: Some(true),
    });

    assert_eq!(
        TextServiceFactory::deferred_clause_navigation_ready_ui_sync_after_move(
            deferred_sync,
            ClauseActionEffect::skipped()
        ),
        deferred_sync
    );
    assert_eq!(
        TextServiceFactory::deferred_clause_navigation_ready_ui_sync_after_move(
            deferred_sync,
            ClauseActionEffect::applied(false)
        ),
        Some(ClauseNavigationReadyUiSync {
            update_pos: false,
            visible: Some(true),
        })
    );
}

#[test]
fn enter_commits_all_when_clause_navigation_is_active() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "加減".to_string(),
        raw_input: "kagentouitu".to_string(),
        raw_hiragana: "かげんとういつ".to_string(),
        corresponding_count: 5,
        future_clause_snapshots: vec![actual_future_snapshot("統一", "", "touitu", "とういつ", 6)],
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Enter,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("enter should commit active clause navigation");

    assert_eq!(transition, CompositionState::None);
    assert_eq!(
        actions,
        vec![
            ClientAction::CommitLearning {
                scope: LearningCommitScope::Composition,
                kind: LearningCommitKind::Normal,
                was_temporary_latin: false,
            },
            ClientAction::EndComposition,
        ]
    );
}

#[test]
fn enter_learning_preserves_temporary_latin_state() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "私A".to_string(),
        raw_input: "watasiA".to_string(),
        raw_hiragana: "わたしA".to_string(),
        corresponding_count: 4,
        temporary_latin: true,
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Enter,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("enter should commit temporary latin composition");

    assert!(matches!(
        actions.first(),
        Some(ClientAction::CommitLearning {
            was_temporary_latin: true,
            ..
        })
    ));
}

#[test]
fn enter_learns_only_current_clause_when_suffix_remains() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "加減".to_string(),
        suffix: "統一".to_string(),
        raw_input: "kagentouitu".to_string(),
        raw_hiragana: "かげんとういつ".to_string(),
        corresponding_count: 5,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Enter,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("enter should commit the current clause");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(
        actions,
        vec![
            learning_action(
                LearningCommitScope::CurrentClause,
                LearningCommitKind::Partial,
            ),
            ClientAction::ShrinkText("".to_string()),
        ]
    );
}

#[test]
fn ctrl_down_keeps_current_clause_commit_in_clause_navigation() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "加減".to_string(),
        suffix: "統一".to_string(),
        raw_input: "kagentouitu".to_string(),
        raw_hiragana: "かげんとういつ".to_string(),
        corresponding_count: 5,
        future_clause_snapshots: vec![actual_future_snapshot("統一", "", "touitu", "とういつ", 6)],
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::CommitAndNextClause,
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("ctrl+down should commit current clause");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(actions, vec![ClientAction::ShrinkText("".to_string())]);
}

struct NonProgressMoveBackend {
    shrink_calls: usize,
}

impl ClauseActionBackend for NonProgressMoveBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        self.shrink_calls += 1;
        assert!(
            self.shrink_calls <= 1,
            "MOVE_CLAUSE_TO_LAST retried a non-progressing right move"
        );
        Ok(Candidates::default())
    }
}

#[test]
fn move_clause_to_last_stops_when_right_move_makes_no_progress() {
    let mut preview = "いい加減".to_string();
    let mut suffix = "統一".to_string();
    let mut raw_input = "iikagentouitu".to_string();
    let mut raw_hiragana = "いいかげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 7;
    let mut selection_index = 0;
    let mut candidates = candidates(&["いい加減"], &["統一"], "いいかげんとういつ", &[7]);
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = true;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = NonProgressMoveBackend { shrink_calls: 0 };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_move_clause(
        &mut state,
        &mut backend,
        TextServiceFactory::MOVE_CLAUSE_TO_LAST,
    )
    .expect("move to last should return");

    assert!(!effect.applied);
    assert_eq!(backend.shrink_calls, 1);
}

struct NonProgressEnsureBackend {
    move_cursor_zero_calls: usize,
    shrink_calls: usize,
    prepare_calls: usize,
}

struct BatchedClauseAdvanceBackend {
    advance_calls: usize,
    selected_candidate_id: u64,
    popped_candidate_id: u64,
}

impl ClauseActionBackend for BatchedClauseAdvanceBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        panic!("move_cursor must be included in advance_clause")
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        panic!("shrink_text must be included in advance_clause")
    }

    fn advance_clause(
        &mut self,
        offset: i32,
        _previous_candidates: &Candidates,
        selected_candidate_id: u64,
    ) -> anyhow::Result<ClauseAdvance> {
        self.advance_calls += 1;
        self.selected_candidate_id = selected_candidate_id;
        assert_eq!(offset, 7);
        let mut next = candidates(&["統一"], &[""], "とういつ", &[6]);
        next.candidate_ids = vec![84];
        Ok(ClauseAdvance {
            shrunk: next.clone(),
            navigation: next,
            raw_input: ClauseAdvanceRawInput::Unverified,
        })
    }

    fn update_composition_snapshot(
        &mut self,
        operation: ClauseSnapshotOperation,
        _previous_candidates: &Candidates,
        selected_candidate_id: u64,
    ) -> anyhow::Result<()> {
        if operation == ClauseSnapshotOperation::Pop {
            self.popped_candidate_id = selected_candidate_id;
        }
        Ok(())
    }
}

#[test]
fn move_clause_right_uses_one_batched_backend_operation() {
    let mut preview = "いい加減".to_string();
    let mut suffix = "統一".to_string();
    let mut raw_input = "iikagentouitu".to_string();
    let mut raw_hiragana = "いいかげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 7;
    let mut selection_index = 0;
    let mut current_candidates = candidates(&["いい加減"], &["統一"], "いいかげんとういつ", &[7]);
    current_candidates.candidate_ids = vec![41];
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = true;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = BatchedClauseAdvanceBackend {
        advance_calls: 0,
        selected_candidate_id: 0,
        popped_candidate_id: 0,
    };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_move_clause(&mut state, &mut backend, 1)
        .expect("right move should use the batched operation");

    assert!(effect.applied);
    assert_eq!(backend.advance_calls, 1);
    assert_eq!(backend.selected_candidate_id, 41);
    assert_eq!(state.preview.as_str(), "いい加減統一");
    assert_eq!(state.suffix.as_str(), "");

    let effect = TextServiceFactory::apply_move_clause(&mut state, &mut backend, -1)
        .expect("left move should preserve the selected future candidate");
    assert!(effect.applied);
    assert_eq!(backend.popped_candidate_id, 84);
}

struct MoveToLastPreparationBackend {
    prepare_calls: usize,
    direct_advance_calls: usize,
}

impl ClauseActionBackend for MoveToLastPreparationBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        panic!("move_cursor must be included in prepare_future_clauses")
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        panic!("shrink_text must be included in prepare_future_clauses")
    }

    fn advance_clause(
        &mut self,
        _offset: i32,
        _previous_candidates: &Candidates,
        _selected_candidate_id: u64,
    ) -> anyhow::Result<ClauseAdvance> {
        self.direct_advance_calls += 1;
        panic!("move-to-last must not replay a direct clause advance")
    }

    fn prepare_future_clauses(
        &mut self,
        initial_offset: i32,
        _previous_candidates: &Candidates,
        _initial_selected_candidate_id: u64,
        leave_at_last: bool,
    ) -> anyhow::Result<(Vec<ClauseAdvance>, bool)> {
        self.prepare_calls += 1;
        assert_eq!(initial_offset, 1);
        assert!(leave_at_last);

        let second = candidates(&["乙"], &["丙"], "いう", &[1]);
        let third = candidates(&["丙"], &[""], "う", &[1]);
        Ok((
            vec![
                ClauseAdvance {
                    shrunk: second.clone(),
                    navigation: second,
                    raw_input: ClauseAdvanceRawInput::Unverified,
                },
                ClauseAdvance {
                    shrunk: third.clone(),
                    navigation: third,
                    raw_input: ClauseAdvanceRawInput::Unverified,
                },
            ],
            true,
        ))
    }
}

#[test]
fn move_clause_to_last_uses_one_preparation_without_replaying_rpc_advances() {
    let mut preview = "甲".to_string();
    let mut suffix = "乙丙".to_string();
    let mut raw_input = "abc".to_string();
    let mut raw_hiragana = "あいう".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 1;
    let mut selection_index = 0;
    let mut current_candidates = candidates(&["甲"], &["乙丙"], "あいう", &[1]);
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = true;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = Some(1);
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 2;
    let mut backend = MoveToLastPreparationBackend {
        prepare_calls: 0,
        direct_advance_calls: 0,
    };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_move_clause(
        &mut state,
        &mut backend,
        TextServiceFactory::MOVE_CLAUSE_TO_LAST,
    )
    .expect("move to last should consume the prepared clause sequence");

    assert!(effect.applied);
    assert_eq!(backend.prepare_calls, 1);
    assert_eq!(backend.direct_advance_calls, 0);
    assert_eq!(preview, "甲乙丙");
    assert!(suffix.is_empty());
    assert_eq!(clause_snapshots.len(), 2);
    assert!(future_clause_snapshots.is_empty());
}

struct IncompleteMoveToLastBackend {
    prepare_calls: usize,
    direct_advance_calls: usize,
}

impl IncompleteMoveToLastBackend {
    fn advance_for_clause(text: &str, suffix: &str, hiragana: &str) -> ClauseAdvance {
        let next = candidates(&[text], &[suffix], hiragana, &[1]);
        ClauseAdvance {
            shrunk: next.clone(),
            navigation: next,
            raw_input: ClauseAdvanceRawInput::Unverified,
        }
    }
}

impl ClauseActionBackend for IncompleteMoveToLastBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        panic!("move_cursor must be included in the clause operation")
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        panic!("shrink_text must be included in the clause operation")
    }

    fn advance_clause(
        &mut self,
        offset: i32,
        _previous_candidates: &Candidates,
        _selected_candidate_id: u64,
    ) -> anyhow::Result<ClauseAdvance> {
        self.direct_advance_calls += 1;
        assert_eq!(offset, 1);
        match self.direct_advance_calls {
            1 => Ok(Self::advance_for_clause("乙", "丙", "いう")),
            2 => Ok(Self::advance_for_clause("丙", "", "う")),
            _ => panic!("fallback advanced past the final clause"),
        }
    }

    fn prepare_future_clauses(
        &mut self,
        initial_offset: i32,
        _previous_candidates: &Candidates,
        _initial_selected_candidate_id: u64,
        leave_at_last: bool,
    ) -> anyhow::Result<(Vec<ClauseAdvance>, bool)> {
        self.prepare_calls += 1;
        assert_eq!(initial_offset, 1);
        assert!(leave_at_last);
        Ok((vec![Self::advance_for_clause("乙", "丙", "いう")], false))
    }
}

#[test]
fn incomplete_move_to_last_preparation_falls_back_from_rolled_back_server_state() {
    let mut preview = "甲".to_string();
    let mut suffix = "乙丙".to_string();
    let mut raw_input = "abc".to_string();
    let mut raw_hiragana = "あいう".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 1;
    let mut selection_index = 0;
    let mut current_candidates = candidates(&["甲"], &["乙丙"], "あいう", &[1]);
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = true;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = Some(1);
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 2;
    let mut backend = IncompleteMoveToLastBackend {
        prepare_calls: 0,
        direct_advance_calls: 0,
    };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_move_clause(
        &mut state,
        &mut backend,
        TextServiceFactory::MOVE_CLAUSE_TO_LAST,
    )
    .expect("incomplete preparation should use the safe sequential fallback");

    assert!(effect.applied);
    assert_eq!(backend.prepare_calls, 1);
    assert_eq!(backend.direct_advance_calls, 2);
    assert_eq!(preview, "甲乙丙");
    assert!(suffix.is_empty());
    assert_eq!(clause_snapshots.len(), 2);
}

impl ClauseActionBackend for NonProgressEnsureBackend {
    fn move_cursor(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        if offset == 0 {
            self.move_cursor_zero_calls += 1;
            if self.move_cursor_zero_calls == 1 {
                return Ok(candidates(
                    &["いい加減"],
                    &["統一"],
                    "いいかげんとういつ",
                    &[7],
                ));
            }
        }
        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        self.shrink_calls += 1;
        Ok(Candidates::default())
    }

    fn prepare_future_clauses(
        &mut self,
        initial_offset: i32,
        _previous_candidates: &Candidates,
        _initial_selected_candidate_id: u64,
        leave_at_last: bool,
    ) -> anyhow::Result<(Vec<ClauseAdvance>, bool)> {
        self.prepare_calls += 1;
        assert_eq!(initial_offset, 7);
        assert!(!leave_at_last);
        Ok((Vec::new(), false))
    }
}

#[derive(Default)]
struct BoundedPrepareBackend {
    navigation_calls: usize,
    pushes: usize,
    pops: usize,
}

impl ClauseActionBackend for BoundedPrepareBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        self.navigation_calls += 1;
        let remaining = 128usize.saturating_sub(self.navigation_calls);
        Ok(candidates(
            &["節"],
            &["残り"],
            &"あ".repeat(remaining.max(1)),
            &[1],
        ))
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(candidates(&["節"], &["残り"], "あ", &[1]))
    }

    fn update_composition_snapshot(
        &mut self,
        operation: ClauseSnapshotOperation,
        _previous_candidates: &Candidates,
        _selected_candidate_id: u64,
    ) -> anyhow::Result<()> {
        match operation {
            ClauseSnapshotOperation::Push => self.pushes += 1,
            ClauseSnapshotOperation::Pop => self.pops += 1,
            ClauseSnapshotOperation::Clear => {}
        }
        Ok(())
    }
}

#[test]
fn prepare_future_clauses_bounds_suffix_clone_work() {
    let previous = candidates(&["節"], &["残り"], &"あ".repeat(128), &[1]);
    let mut backend = BoundedPrepareBackend::default();

    let (prepared, completed) = backend
        .prepare_future_clauses(1, &previous, 0, false)
        .expect("bounded preparation should succeed");

    assert_eq!(prepared.len(), shared::MAX_PREPARED_CLAUSE_ADVANCES);
    assert!(!completed);
    assert_eq!(
        backend.navigation_calls,
        shared::MAX_PREPARED_CLAUSE_ADVANCES
    );
    assert_eq!(backend.pushes, shared::MAX_PREPARED_CLAUSE_ADVANCES);
    assert_eq!(backend.pops, shared::MAX_PREPARED_CLAUSE_ADVANCES);
}

fn run_ensure_clause_navigation(
    prepare_future_clauses: bool,
) -> (ClauseActionEffect, NonProgressEnsureBackend, usize) {
    let mut preview = "いい加減統一".to_string();
    let mut suffix = String::new();
    let mut raw_input = "iikagentouitu".to_string();
    let mut raw_hiragana = "いいかげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 13;
    let mut selection_index = 0;
    let mut candidates = candidates(&["いい加減統一"], &[""], "いいかげんとういつ", &[13]);
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = NonProgressEnsureBackend {
        move_cursor_zero_calls: 0,
        shrink_calls: 0,
        prepare_calls: 0,
    };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::ensure_clause_navigation_ready_with_preparation(
        &mut state,
        &mut backend,
        prepare_future_clauses,
    )
    .expect("ensure clause navigation should return");

    (effect, backend, future_clause_snapshots.len())
}

#[test]
fn ensure_clause_navigation_uses_two_constant_backend_operations() {
    let (effect, backend, future_clause_snapshot_count) = run_ensure_clause_navigation(true);

    assert!(effect.applied);
    assert_eq!(backend.move_cursor_zero_calls, 1);
    assert_eq!(backend.prepare_calls, 1);
    assert_eq!(backend.shrink_calls, 0);
    assert_eq!(future_clause_snapshot_count, 0);
}

#[test]
fn initial_left_ensure_skips_future_preparation() {
    let (effect, backend, future_clause_snapshot_count) = run_ensure_clause_navigation(false);

    assert!(effect.applied);
    assert_eq!(backend.move_cursor_zero_calls, 1);
    assert_eq!(backend.prepare_calls, 0);
    assert_eq!(backend.shrink_calls, 0);
    assert_eq!(future_clause_snapshot_count, 0);
}

struct AtomicBoundaryBackend {
    adjustment: ClauseBoundaryAdjustment,
    adjust_calls: usize,
    move_calls: usize,
    last_adjustment_request: Option<(i32, i32, String, String, String, Candidates)>,
}

impl ClauseActionBackend for AtomicBoundaryBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        self.move_calls += 1;
        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(Candidates::default())
    }

    fn adjust_clause_boundary(
        &mut self,
        current_input_count: i32,
        direction: i32,
        expected_raw_input: &str,
        target_raw_hiragana: &str,
        target_sub_text: &str,
        previous_candidates: &Candidates,
    ) -> anyhow::Result<ClauseBoundaryAdjustment> {
        self.adjust_calls += 1;
        self.last_adjustment_request = Some((
            current_input_count,
            direction,
            expected_raw_input.to_string(),
            target_raw_hiragana.to_string(),
            target_sub_text.to_string(),
            previous_candidates.clone(),
        ));
        Ok(self.adjustment.clone())
    }
}

#[test]
fn adjust_boundary_uses_one_atomic_backend_operation() {
    let mut preview = "か".to_string();
    let mut suffix = "とう".to_string();
    let mut raw_input = "katou".to_string();
    let mut raw_hiragana = "かとう".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 2;
    let mut selection_index = 0;
    let mut current_candidates = candidates(&["か"], &["とう"], "かとう", &[2]);
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = true;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = Some(1);
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 2;
    let mut backend = AtomicBoundaryBackend {
        adjustment: ClauseBoundaryAdjustment::applied(
            candidates(&["加藤"], &["う"], "かとう", &[4]),
            4,
        ),
        adjust_calls: 0,
        move_calls: 0,
        last_adjustment_request: None,
    };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_adjust_boundary(&mut state, &mut backend, 1)
        .expect("atomic boundary adjustment should return");

    assert!(effect.applied);
    assert_eq!(backend.adjust_calls, 1);
    assert_eq!(backend.move_calls, 0);
    assert_eq!(
        backend.last_adjustment_request,
        Some((
            2,
            1,
            "katou".to_string(),
            "か".to_string(),
            "とう".to_string(),
            candidates(&["か"], &["とう"], "かとう", &[2]),
        ))
    );
    assert_eq!(corresponding_count, 4);
    assert_eq!(preview, "加藤");
}

#[test]
fn adjust_boundary_noop_keeps_client_state_transactional() {
    let mut preview = "か".to_string();
    let mut suffix = "とう".to_string();
    let mut raw_input = "katou".to_string();
    let mut raw_hiragana = "かとう".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 2;
    let mut selection_index = 0;
    let mut current_candidates = candidates(&["か"], &["とう"], "かとう", &[2]);
    let before_candidates = current_candidates.clone();
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = true;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = Some(1);
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 2;
    let mut backend = AtomicBoundaryBackend {
        adjustment: ClauseBoundaryAdjustment::skipped(),
        adjust_calls: 0,
        move_calls: 0,
        last_adjustment_request: None,
    };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_adjust_boundary(&mut state, &mut backend, 1)
        .expect("no-op boundary adjustment should return");

    assert!(!effect.applied);
    assert_eq!(backend.adjust_calls, 1);
    assert_eq!(backend.move_calls, 0);
    assert_eq!(preview, "か");
    assert_eq!(suffix, "とう");
    assert_eq!(raw_input, "katou");
    assert_eq!(raw_hiragana, "かとう");
    assert_eq!(corresponding_count, 2);
    assert_eq!(selection_index, 0);
    assert_eq!(current_candidates, before_candidates);
    assert_eq!(current_clause_split_group_id, Some(1));
    assert_eq!(next_split_group_id, 2);
}

struct PreserveSelectionEnsureBackend;

impl ClauseActionBackend for PreserveSelectionEnsureBackend {
    fn move_cursor(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        if offset == 0 {
            return Ok(candidates(
                &["いい加減", "良い加減"],
                &["統一", "統一"],
                "いいかげんとういつ",
                &[7, 7],
            ));
        }
        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(candidates(&["統一"], &[""], "とういつ", &[6]))
    }
}

struct ReorderedNavigationEnsureBackend;

impl ClauseActionBackend for ReorderedNavigationEnsureBackend {
    fn move_cursor(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        if offset == 0 {
            return Ok(candidates(
                &["いい加減", "良い加減", "程良い加減"],
                &["統一", "統一", "統一"],
                "いいかげんとういつ",
                &[7, 7, 7],
            ));
        }
        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(candidates(&["統一"], &[""], "とういつ", &[6]))
    }
}

struct FKeyDisplayEnsureBackend {
    shrunk: bool,
}

impl ClauseActionBackend for FKeyDisplayEnsureBackend {
    fn move_cursor(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        if offset == 0 {
            return Ok(if self.shrunk {
                candidates(&["統一"], &[""], "とういつ", &[6])
            } else {
                candidates(
                    &["加減", "下限", "かげん"],
                    &["統一", "統一", "統一"],
                    "かげんとういつ",
                    &[5, 5, 5],
                )
            });
        }
        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        self.shrunk = true;
        Ok(candidates(&["統一"], &[""], "とういつ", &[6]))
    }
}

#[test]
fn ensure_clause_navigation_preserves_current_candidate_selection() {
    let mut preview = "良い加減統一".to_string();
    let mut suffix = String::new();
    let mut raw_input = "iikagentouitu".to_string();
    let mut raw_hiragana = "いいかげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 13;
    let mut selection_index = 1;
    let mut current_candidates = candidates(
        &["いい加減統一", "良い加減統一"],
        &["", ""],
        "いいかげんとういつ",
        &[13, 13],
    );
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = PreserveSelectionEnsureBackend;

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::ensure_clause_navigation_ready(&mut state, &mut backend)
        .expect("ensure clause navigation should return");

    assert!(effect.applied);
    assert_eq!(preview, "良い加減");
    assert_eq!(selection_index, 1);
    assert_eq!(corresponding_count, 7);
    assert_eq!(suffix, "統一");
}

#[test]
fn ensure_clause_navigation_matches_current_preview_before_reusing_index() {
    let mut preview = "程良い加減統一".to_string();
    let mut suffix = String::new();
    let mut raw_input = "iikagentouitu".to_string();
    let mut raw_hiragana = "いいかげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 13;
    let mut selection_index = 1;
    let mut current_candidates = candidates(
        &["いい加減統一", "程良い加減統一"],
        &["", ""],
        "いいかげんとういつ",
        &[13, 13],
    );
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = ReorderedNavigationEnsureBackend;

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::ensure_clause_navigation_ready(&mut state, &mut backend)
        .expect("ensure clause navigation should return");

    assert!(effect.applied);
    assert_eq!(preview, "程良い加減");
    assert_eq!(selection_index, 2);
    assert_eq!(corresponding_count, 7);
    assert_eq!(suffix, "統一");
}

#[test]
fn ensure_clause_navigation_preserves_fkey_display_preview() {
    let mut preview = "カゲントウイツ".to_string();
    let mut suffix = String::new();
    let mut raw_input = "kagentouitu".to_string();
    let mut raw_hiragana = "かげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 11;
    let mut selection_index = 0;
    let mut current_candidates = candidates(
        &["加減統一", "下限統一", "かげん統一"],
        &["", "", ""],
        "かげんとういつ",
        &[11, 11, 11],
    );
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = FKeyDisplayEnsureBackend { shrunk: false };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::ensure_clause_navigation_ready(&mut state, &mut backend)
        .expect("ensure clause navigation should return");

    assert!(effect.applied);
    assert_eq!(preview, "カゲン");
    assert_eq!(suffix, "トウイツ");
    assert_eq!(selection_index, 0);
    assert_eq!(corresponding_count, 5);
    assert_eq!(current_candidates.texts[0], "カゲン");
    assert_eq!(current_candidates.sub_texts[0], "トウイツ");
    assert!(current_candidates
        .candidate_ids
        .iter()
        .all(|candidate_id| *candidate_id == 0));
    assert!(future_clause_snapshots.iter().all(|snapshot| snapshot
        .candidates
        .candidate_ids
        .iter()
        .all(|candidate_id| *candidate_id == 0)));
}

#[test]
fn ensure_clause_navigation_clamps_out_of_range_selection_index() {
    let mut preview = "程良い加減統一".to_string();
    let mut suffix = String::new();
    let mut raw_input = "iikagentouitu".to_string();
    let mut raw_hiragana = "いいかげんとういつ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 13;
    let mut selection_index = 3;
    let mut current_candidates = candidates(
        &[
            "いい加減統一",
            "良い加減統一",
            "好い加減統一",
            "程良い加減統一",
        ],
        &["", "", "", ""],
        "いいかげんとういつ",
        &[13, 13, 13, 13],
    );
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = PreserveSelectionEnsureBackend;

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::ensure_clause_navigation_ready(&mut state, &mut backend)
        .expect("ensure clause navigation should return");

    assert!(effect.applied);
    assert_eq!(preview, "良い加減");
    assert_eq!(selection_index, 1);
    assert_eq!(corresponding_count, 7);
    assert_eq!(suffix, "統一");
}

struct MoveRightCollapsedRemainderBackend {
    moved_left: bool,
}

impl ClauseActionBackend for MoveRightCollapsedRemainderBackend {
    fn move_cursor(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        if offset < 0 {
            self.moved_left = true;
        }

        if self.moved_left {
            return Ok(candidates(
                &["長い", "永い", "ながい"],
                &["文節でも複数に分割される"; 3],
                "ながいぶんせつでもふくすうにぶんかつされる",
                &[5, 5, 5],
            ));
        }

        Ok(Candidates::default())
    }

    fn shrink_text(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(candidates(
            &["長い文節でも複数に分割される"],
            &[""],
            "ながいぶんせつでもふくすうにぶんかつされる",
            &[26],
        ))
    }
}

#[test]
fn move_clause_right_preserves_future_clause_when_server_returns_collapsed_remainder() {
    let mut preview = "ある程度".to_string();
    let mut suffix = "長い文節でも複数に分割される".to_string();
    let mut raw_input = "aruteidonagaibunsetudemohukusuunibunkatusareru".to_string();
    let mut raw_hiragana = "あるていどながいぶんせつでもふくすうにぶんかつされる".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 9;
    let mut selection_index = 0;
    let mut current_candidates = candidates(
        &["ある程度"],
        &["長い文節でも複数に分割される"],
        "あるていどながいぶんせつでもふくすうにぶんかつされる",
        &[9],
    );
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = vec![
        actual_future_snapshot(
            "文節でも",
            "複数に分割される",
            "bunsetudemohukusuunibunkatusareru",
            "ぶんせつでもふくすうにぶんかつされる",
            11,
        ),
        TextServiceFactory::build_future_clause_snapshot(
            "長い",
            "文節でも複数に分割される",
            "nagaibunsetudemohukusuunibunkatusareru",
            "ながいぶんせつでもふくすうにぶんかつされる",
            "",
            5,
            0,
            &candidates(
                &["長い", "永い", "ながい"],
                &["文節でも複数に分割される"; 3],
                "ながいぶんせつでもふくすうにぶんかつされる",
                &[5, 5, 5],
            ),
        ),
    ];
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = MoveRightCollapsedRemainderBackend { moved_left: false };

    let mut state = ClauseActionStateMut {
        preview: &mut preview,
        suffix: &mut suffix,
        raw_input: &mut raw_input,
        raw_hiragana: &mut raw_hiragana,
        fixed_prefix: &mut fixed_prefix,
        corresponding_count: &mut corresponding_count,
        selection_index: &mut selection_index,
        candidates: &mut current_candidates,
        clause_snapshots: &mut clause_snapshots,
        future_clause_snapshots: &mut future_clause_snapshots,
        current_clause_is_split_derived: &mut current_clause_is_split_derived,
        current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
        current_clause_is_pending_remainder: &mut false,
        current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
        current_clause_right_boundary_displacement: &mut 0,
        current_clause_right_boundary_origin: &mut None,
        current_clause_split_group_id: &mut current_clause_split_group_id,
        current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
        current_clause_remainder_origin: &mut None,
        next_split_group_id: &mut next_split_group_id,
    };

    let effect = TextServiceFactory::apply_move_clause(&mut state, &mut backend, 1)
        .expect("right move should return");

    assert!(effect.applied);
    assert!(backend.moved_left);
    assert_eq!(
        TextServiceFactory::current_clause_preview(&preview, &fixed_prefix),
        "長い"
    );
    assert_eq!(suffix, "文節でも複数に分割される");
    assert_eq!(
        TextServiceFactory::clause_texts_for_log(
            &preview,
            &fixed_prefix,
            &[],
            &future_clause_snapshots
        ),
        "長い / 文節でも"
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SingleNBoundaryServerState {
    Full,
    BadSuffix,
}

struct InitialSplitSingleNBoundaryBackend {
    server: SingleNBoundaryServerState,
    snapshots: Vec<SingleNBoundaryServerState>,
}

impl InitialSplitSingleNBoundaryBackend {
    fn current_candidates(&self) -> Candidates {
        match self.server {
            SingleNBoundaryServerState::Full => {
                candidates(&["いい加減"], &["横溢しろ"], "いいかげんとういつしろ", &[7])
            }
            SingleNBoundaryServerState::BadSuffix => {
                candidates(&["横溢しろ"], &[""], "おういつしろ", &[9])
            }
        }
    }
}

impl ClauseActionBackend for InitialSplitSingleNBoundaryBackend {
    fn move_cursor(&mut self, _offset: i32) -> anyhow::Result<Candidates> {
        Ok(self.current_candidates())
    }

    fn shrink_text(&mut self, offset: i32) -> anyhow::Result<Candidates> {
        assert_eq!(offset, 7);
        self.server = SingleNBoundaryServerState::BadSuffix;
        Ok(self.current_candidates())
    }

    fn update_composition_snapshot(
        &mut self,
        operation: ClauseSnapshotOperation,
        _previous_candidates: &Candidates,
        _selected_candidate_id: u64,
    ) -> anyhow::Result<()> {
        match operation {
            ClauseSnapshotOperation::Push => {
                self.snapshots.push(self.server);
            }
            ClauseSnapshotOperation::Pop => {
                if let Some(restored) = self.snapshots.pop() {
                    self.server = restored;
                }
            }
            ClauseSnapshotOperation::Clear => self.snapshots.clear(),
        }
        Ok(())
    }
}

#[test]
fn initial_auto_split_recovers_single_n_suffix_without_reinput() {
    let mut preview = "いい加減統一しろ".to_string();
    let mut suffix = String::new();
    let mut raw_input = "iikagentouitusiro".to_string();
    let mut raw_hiragana = "いいかげんとういつしろ".to_string();
    let mut fixed_prefix = String::new();
    let mut corresponding_count = 17;
    let mut selection_index = 0;
    let mut current_candidates = candidates(
        &["いい加減統一しろ"],
        &[""],
        "いいかげんとういつしろ",
        &[17],
    );
    let mut clause_snapshots = Vec::new();
    let mut future_clause_snapshots = Vec::new();
    let mut current_clause_is_split_derived = false;
    let mut current_clause_is_direct_split_remainder = false;
    let mut current_clause_has_split_left_neighbor = false;
    let mut current_clause_split_group_id = None;
    let mut current_clause_consumed_prefix_restore = None;
    let mut next_split_group_id = 1;
    let mut backend = InitialSplitSingleNBoundaryBackend {
        server: SingleNBoundaryServerState::Full,
        snapshots: Vec::new(),
    };

    {
        let mut state = ClauseActionStateMut {
            preview: &mut preview,
            suffix: &mut suffix,
            raw_input: &mut raw_input,
            raw_hiragana: &mut raw_hiragana,
            fixed_prefix: &mut fixed_prefix,
            corresponding_count: &mut corresponding_count,
            selection_index: &mut selection_index,
            candidates: &mut current_candidates,
            clause_snapshots: &mut clause_snapshots,
            future_clause_snapshots: &mut future_clause_snapshots,
            current_clause_is_split_derived: &mut current_clause_is_split_derived,
            current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
            current_clause_is_pending_remainder: &mut false,
            current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
            current_clause_right_boundary_displacement: &mut 0,
            current_clause_right_boundary_origin: &mut None,
            current_clause_split_group_id: &mut current_clause_split_group_id,
            current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
            current_clause_remainder_origin: &mut None,
            next_split_group_id: &mut next_split_group_id,
        };
        let effect = TextServiceFactory::ensure_clause_navigation_ready(&mut state, &mut backend)
            .expect("clause navigation should prepare");
        assert!(effect.applied);
    }

    assert_eq!(backend.server, SingleNBoundaryServerState::Full);
    assert_eq!(backend.snapshots.len(), 0);
    assert_eq!(suffix, "統一しろ");
    assert_eq!(
        future_clause_snapshots
            .last()
            .map(|snapshot| snapshot.selected_text.as_str()),
        Some("統一しろ")
    );
    assert_eq!(
        future_clause_snapshots
            .last()
            .map(|snapshot| snapshot.raw_input.as_str()),
        Some("touitusiro")
    );
    assert_eq!(
        future_clause_snapshots
            .last()
            .map(|snapshot| snapshot.raw_hiragana.as_str()),
        Some("とういつしろ")
    );

    {
        let mut state = ClauseActionStateMut {
            preview: &mut preview,
            suffix: &mut suffix,
            raw_input: &mut raw_input,
            raw_hiragana: &mut raw_hiragana,
            fixed_prefix: &mut fixed_prefix,
            corresponding_count: &mut corresponding_count,
            selection_index: &mut selection_index,
            candidates: &mut current_candidates,
            clause_snapshots: &mut clause_snapshots,
            future_clause_snapshots: &mut future_clause_snapshots,
            current_clause_is_split_derived: &mut current_clause_is_split_derived,
            current_clause_is_direct_split_remainder: &mut current_clause_is_direct_split_remainder,
            current_clause_is_pending_remainder: &mut false,
            current_clause_has_split_left_neighbor: &mut current_clause_has_split_left_neighbor,
            current_clause_right_boundary_displacement: &mut 0,
            current_clause_right_boundary_origin: &mut None,
            current_clause_split_group_id: &mut current_clause_split_group_id,
            current_clause_consumed_prefix_restore: &mut current_clause_consumed_prefix_restore,
            current_clause_remainder_origin: &mut None,
            next_split_group_id: &mut next_split_group_id,
        };
        let effect = TextServiceFactory::apply_move_clause(&mut state, &mut backend, 1)
            .expect("right move should restore the cached suffix");
        assert!(effect.applied);
    }

    assert_eq!(suffix, "");
    assert_eq!(raw_input, "touitusiro");
    assert_eq!(raw_hiragana, "とういつしろ");
    assert_eq!(
        TextServiceFactory::current_clause_preview(&preview, &fixed_prefix),
        "統一しろ"
    );
    assert_eq!(
        current_candidates.texts.first().map(String::as_str),
        Some("統一しろ")
    );
}

#[test]
fn punctuation_commit_defaults_off_and_keeps_existing_append_path() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input(','),
        &InputMode::Kana,
        false,
        &AppConfig::default(),
        false,
    )
    .expect("comma should keep composing by default");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(actions, vec![ClientAction::AppendText(",".to_string())]);
}

#[test]
fn punctuation_commit_commits_current_composition_then_punctuation() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input(','),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("comma should commit punctuation");

    assert_eq!(transition, CompositionState::None);
    assert_eq!(
        actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("、".to_string())
        ]
    );
}

#[test]
fn punctuation_commit_respects_punctuation_style_and_width_for_output() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.general.punctuation_style = PunctuationStyle::FullwidthCommaFullwidthPeriod;
    app_config.character_width.groups.comma_period = WidthMode::Half;
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (_, comma_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input(','),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("comma should commit punctuation");
    let (_, period_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('.'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("period should commit punctuation");

    assert_eq!(
        comma_actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect(",".to_string())
        ]
    );
    assert_eq!(
        period_actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect(".".to_string())
        ]
    );
}

#[test]
fn punctuation_commit_preserves_multi_character_romaji_punctuation_sequences() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.romaji_table.rows = get_default_romaji_rows();
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "z".to_string(),
        raw_input: "z".to_string(),
        raw_hiragana: "z".to_string(),
        corresponding_count: 1,
        ..Composition::default()
    };

    let (period_transition, period_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('.'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("z. should stay on the romaji input path");
    let (comma_transition, comma_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input(','),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("z, should stay on the romaji input path");

    assert_eq!(period_transition, CompositionState::Composing);
    assert_eq!(
        period_actions,
        vec![ClientAction::AppendText(".".to_string())]
    );
    assert_eq!(comma_transition, CompositionState::Composing);
    assert_eq!(
        comma_actions,
        vec![ClientAction::AppendText(",".to_string())]
    );
}

#[test]
fn punctuation_commit_preserves_numpad_multi_character_romaji_punctuation_sequences() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.romaji_table.rows = get_default_romaji_rows();
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "z".to_string(),
        raw_input: "z".to_string(),
        raw_hiragana: "z".to_string(),
        corresponding_count: 1,
        ..Composition::default()
    };

    let (period_transition, period_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::NumpadSymbol('.'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("numpad z. should stay on the romaji input path");
    let (comma_transition, comma_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::NumpadSymbol(','),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("numpad z, should stay on the romaji input path");

    assert_eq!(period_transition, CompositionState::Composing);
    assert_eq!(
        period_actions,
        vec![ClientAction::AppendTextRaw(".".to_string())]
    );
    assert_eq!(comma_transition, CompositionState::Composing);
    assert_eq!(
        comma_actions,
        vec![ClientAction::AppendTextRaw(",".to_string())]
    );
}

#[test]
fn punctuation_commit_preserves_zenzai_single_symbol_romaji_mapping() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.zenzai.enable = true;
    app_config.zenzai.backend = "vulkan".to_string();
    app_config.romaji_table.rows = vec![row("?", "QUESTION", "")];
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('?'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("single-symbol romaji mapping should commit mapped punctuation");

    assert_eq!(transition, CompositionState::None);
    assert_eq!(
        actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("QUESTION".to_string())
        ]
    );
}

#[test]
fn punctuation_commit_also_applies_while_previewing() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    let composition = Composition {
        state: CompositionState::Previewing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('。'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("kuten should commit punctuation while previewing");

    assert_eq!(transition, CompositionState::None);
    assert_eq!(
        actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("。".to_string())
        ]
    );
}

#[test]
fn punctuation_commit_can_disable_punctuation_target_only() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.general.punctuation_commit_punctuation = false;
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input(','),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("comma should keep composing when punctuation target is disabled");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(actions, vec![ClientAction::AppendText(",".to_string())]);
}

#[test]
fn punctuation_commit_supports_exclamation_and_question_with_fullwidth_setting() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.character_width.groups.question_exclamation = WidthMode::Full;
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (_, exclamation_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('!'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("exclamation should commit");
    let (_, question_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('?'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("question should commit");

    assert_eq!(
        exclamation_actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("！".to_string())
        ]
    );
    assert_eq!(
        question_actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("？".to_string())
        ]
    );
}

#[test]
fn punctuation_commit_supports_fullwidth_exclamation_and_question_with_halfwidth_setting() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.character_width.groups.question_exclamation = WidthMode::Half;
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (_, exclamation_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('！'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("fullwidth exclamation should commit");
    let (_, question_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('？'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("fullwidth question should commit");

    assert_eq!(
        exclamation_actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("!".to_string())
        ]
    );
    assert_eq!(
        question_actions,
        vec![
            ClientAction::EndComposition,
            ClientAction::CommitTextDirect("?".to_string())
        ]
    );
}

#[test]
fn punctuation_commit_can_disable_exclamation_and_question_individually() {
    let mut app_config = AppConfig::default();
    app_config.general.punctuation_commit = true;
    app_config.general.punctuation_commit_exclamation = false;
    app_config.general.punctuation_commit_question = false;
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "今日は".to_string(),
        raw_input: "kyouha".to_string(),
        raw_hiragana: "きょうは".to_string(),
        corresponding_count: 6,
        ..Composition::default()
    };

    let (_, exclamation_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('!'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("disabled exclamation should keep composing");
    let (_, question_actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('?'),
        &InputMode::Kana,
        false,
        &app_config,
        false,
    )
    .expect("disabled question should keep composing");

    assert_eq!(
        exclamation_actions,
        vec![ClientAction::AppendText("!".to_string())]
    );
    assert_eq!(
        question_actions,
        vec![ClientAction::AppendText("?".to_string())]
    );
}

#[test]
fn fkeys_use_finalized_terminal_n_hiragana() {
    assert_eq!(
        TextServiceFactory::converted_clause_preview_text(
            &SetTextType::Hiragana,
            "kagen",
            "かげん",
        ),
        "かげん"
    );
    assert_eq!(
        TextServiceFactory::converted_clause_preview_text(
            &SetTextType::Katakana,
            "kagen",
            "かげん",
        ),
        "カゲン"
    );
}

#[test]
fn temporary_latin_after_finalized_terminal_n_starts_direct_remainder() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "加減".to_string(),
        raw_input: "kagen".to_string(),
        raw_hiragana: "かげん".to_string(),
        corresponding_count: 5,
        ..Composition::default()
    };

    let (transition, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('Ａ'),
        &InputMode::Kana,
        true,
        &AppConfig::default(),
        true,
    )
    .expect("temporary latin should append direct text");

    assert_eq!(transition, CompositionState::Composing);
    assert_eq!(
        actions,
        vec![
            ClientAction::SetTemporaryLatin(true),
            ClientAction::ShrinkTextDirect("A".to_string()),
        ]
    );
}

#[test]
fn temporary_latin_keeps_direct_append_without_finalized_terminal_n() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "かげn".to_string(),
        raw_input: "kagen".to_string(),
        raw_hiragana: "かげn".to_string(),
        corresponding_count: 5,
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('Ａ'),
        &InputMode::Kana,
        true,
        &AppConfig::default(),
        true,
    )
    .expect("temporary latin should append direct text");

    assert_eq!(
        actions,
        vec![
            ClientAction::SetTemporaryLatin(true),
            ClientAction::AppendTextDirect("A".to_string()),
        ]
    );
}

#[test]
fn temporary_latin_keeps_direct_append_when_raw_input_suffix_remains() {
    let composition = Composition {
        state: CompositionState::Composing,
        preview: "かん".to_string(),
        raw_input: "kann".to_string(),
        raw_hiragana: "かんん".to_string(),
        corresponding_count: 3,
        ..Composition::default()
    };

    let (_, actions) = TextServiceFactory::plan_actions_for_user_action(
        &composition,
        &UserAction::Input('Ａ'),
        &InputMode::Kana,
        true,
        &AppConfig::default(),
        true,
    )
    .expect("temporary latin should keep direct append when suffix remains");

    assert_eq!(
        actions,
        vec![
            ClientAction::SetTemporaryLatin(true),
            ClientAction::AppendTextDirect("A".to_string()),
        ]
    );
}
