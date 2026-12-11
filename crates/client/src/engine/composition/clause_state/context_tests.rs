use super::*;

struct ContextBackend {
    popped: bool,
    refreshes: usize,
}
impl ClauseActionBackend for ContextBackend {
    fn context_epoch(&self) -> u64 {
        2
    }
    fn move_cursor(&mut self, offset: i32) -> Result<Candidates> {
        panic!("automatic segmentation is not a boundary refresh: {offset}");
    }
    fn refresh_context_candidates(&mut self, input_count: i32) -> Result<Candidates> {
        assert_eq!(input_count, 4);
        assert!(self.popped);
        self.refreshes += 1;
        Ok(Candidates {
            context_epoch: 2,
            explicit_selection: None,
            texts: vec!["箸".into(), "橋".into()],
            sub_texts: vec!["をつかう".into(); 2],
            corresponding_count: vec![4; 2],
            candidate_ids: vec![21, 22],
            hiragana: "はしをつかう".into(),
            canonical_raw_input: Some("hashiwotsukau".into()),
        })
    }
    fn shrink_text(&mut self, _: i32) -> Result<Candidates> {
        unreachable!()
    }
    fn update_composition_snapshot(
        &mut self,
        operation: ClauseSnapshotOperation,
        _: &Candidates,
        _: u64,
    ) -> Result<()> {
        assert!(matches!(operation, ClauseSnapshotOperation::Pop));
        self.popped = true;
        Ok(())
    }
}

fn state(composition: &mut Composition) -> ClauseActionStateMut<'_> {
    ClauseState::from_composition_parts(
        &mut composition.preview,
        &mut composition.suffix,
        &mut composition.raw_input,
        &mut composition.raw_hiragana,
        &mut composition.fixed_prefix,
        &mut composition.corresponding_count,
        &mut composition.selection_index,
        &mut composition.candidates,
        &mut composition.clause_snapshots,
        &mut composition.future_clause_snapshots,
        &mut composition.current_clause_is_split_derived,
        &mut composition.current_clause_is_direct_split_remainder,
        &mut composition.current_clause_is_pending_remainder,
        &mut composition.current_clause_has_split_left_neighbor,
        &mut composition.current_clause_right_boundary_displacement,
        &mut composition.current_clause_right_boundary_origin,
        &mut composition.current_clause_split_group_id,
        &mut composition.current_clause_consumed_prefix_restore,
        &mut composition.current_clause_remainder_origin,
        &mut composition.next_split_group_id,
    )
}

const MIXED_RAW: &str = "kyouhagoogledekensaku";
const MIXED_READING: &str = "きょうはgoogleでけんさく";
const MIXED_SUFFIX_RAW: &str = "googledekensaku";
const MIXED_SUFFIX_READING: &str = "googleでけんさく";
const MIXED_SUFFIX_DISPLAY: &str = "googleで検索";

fn mixed_candidates(text: &str, suffix: &str, reading: &str, count: i32, id: u64) -> Candidates {
    Candidates {
        context_epoch: 2,
        texts: vec![text.into()],
        sub_texts: vec![suffix.into()],
        corresponding_count: vec![count],
        candidate_ids: vec![id],
        hiragana: reading.into(),
        ..Candidates::default()
    }
}

struct MixedPreparationBackend {
    raw_input: &'static str,
    prepared: bool,
}

impl ClauseActionBackend for MixedPreparationBackend {
    fn context_epoch(&self) -> u64 {
        2
    }

    fn move_cursor(&mut self, offset: i32) -> Result<Candidates> {
        assert_eq!(offset, 0);
        assert!(!self.prepared);
        Ok(mixed_candidates(
            "今日は",
            MIXED_SUFFIX_DISPLAY,
            MIXED_READING,
            6,
            21,
        ))
    }

    fn shrink_text(&mut self, _: i32) -> Result<Candidates> {
        panic!("prepared navigation must not shrink again")
    }

    fn prepare_future_clauses(
        &mut self,
        offset: i32,
        _: &Candidates,
        candidate_id: u64,
        leave_at_last: bool,
    ) -> Result<(Vec<ClauseAdvance>, bool)> {
        assert!(!self.prepared);
        assert_eq!((offset, candidate_id), (6, 21));
        self.prepared = true;
        if leave_at_last {
            self.raw_input = MIXED_SUFFIX_RAW;
        }
        let shrunk = mixed_candidates(
            MIXED_SUFFIX_DISPLAY,
            "",
            MIXED_SUFFIX_READING,
            MIXED_SUFFIX_RAW.len() as i32,
            22,
        );
        Ok((
            vec![ClauseAdvance {
                navigation: shrunk.clone(),
                shrunk,
                raw_input: ClauseAdvanceRawInput::Unverified,
            }],
            true,
        ))
    }
}

#[test]
fn first_mixed_input_arrow_replays_prepared_clauses_with_nonzero_context_epoch() {
    use crate::engine::composition::CompositionReducer;
    use crate::engine::{
        client_action::ClientAction,
        input_mode::InputMode,
        user_action::{Navigation, UserAction},
    };

    for arrow in [Navigation::Right, Navigation::Left] {
        // Live-conversion state after typing the repro string without Space or Enter.
        let mut composition = Composition {
            state: super::super::CompositionState::Composing,
            preview: "今日はgoogleで検索".into(),
            raw_input: MIXED_RAW.into(),
            raw_hiragana: MIXED_READING.into(),
            corresponding_count: MIXED_RAW.len() as i32,
            candidates: mixed_candidates(
                "今日はgoogleで検索",
                "",
                MIXED_READING,
                MIXED_RAW.len() as i32,
                20,
            ),
            ..Composition::default()
        };
        let starts_at_last = matches!(arrow, Navigation::Left);
        let (_, actions) = CompositionReducer::plan_actions_for_user_action(
            &composition,
            &UserAction::Navigation(arrow),
            &InputMode::Kana,
            false,
            &shared::AppConfig::default(),
            false,
        )
        .unwrap();
        let mut backend = MixedPreparationBackend {
            raw_input: MIXED_RAW,
            prepared: false,
        };
        for action in actions {
            let mut input = ClauseTransitionInput::default();
            let command = match action {
                ClientAction::EnsureClauseNavigationReady {
                    prepare_future_clauses,
                } => {
                    input.prepare_future_clauses = prepare_future_clauses;
                    ClauseCommand::StartClauseNavigation
                }
                ClientAction::MoveClause(direction) => ClauseCommand::MoveBy(direction),
                other => panic!("unexpected navigation action: {other:?}"),
            };
            let effect = ClauseState::transition_with_backend(
                &mut state(&mut composition),
                command,
                input,
                &mut backend,
            )
            .unwrap()
            .effect;
            assert!(effect.applied && !effect.server_reset);
        }
        assert!(backend.prepared);
        assert_eq!(composition.raw_input, backend.raw_input);
        assert_eq!(composition.candidates.context_epoch, 2);
        if starts_at_last {
            assert_eq!(composition.raw_input, MIXED_SUFFIX_RAW);
            assert_eq!(
                composition.corresponding_count,
                MIXED_SUFFIX_RAW.len() as i32
            );
            assert_eq!(composition.fixed_prefix, "今日は");
            assert_eq!(composition.preview, "今日はgoogleで検索");
            assert_eq!(composition.candidates.candidate_ids, [22]);
            assert!(composition.suffix.is_empty());
            assert_eq!(composition.clause_snapshots.len(), 1);
            assert!(composition.future_clause_snapshots.is_empty());
        } else {
            assert_eq!(composition.raw_input, MIXED_RAW);
            assert_eq!(composition.corresponding_count, 6);
            assert_eq!(composition.preview, "今日は");
            assert_eq!(composition.suffix, MIXED_SUFFIX_DISPLAY);
            assert_eq!(composition.candidates.candidate_ids, [21]);
            assert!(composition.clause_snapshots.is_empty());
            assert_eq!(composition.future_clause_snapshots.len(), 1);
            assert_eq!(
                composition.future_clause_snapshots[0].raw_input,
                MIXED_SUFFIX_RAW
            );
        }
    }
}

#[test]
fn right_context_change_then_left_navigation_refreshes_rankings_without_changing_input_or_boundaries(
) {
    for explicit_selection in [false, true] {
        let mut composition = Composition {
            preview: if explicit_selection { "端" } else { "橋" }.into(),
            suffix: "をつかう".into(),
            raw_input: "hashiwotsukau".into(),
            raw_hiragana: "はしをつかう".into(),
            corresponding_count: 4,
            selection_index: i32::from(explicit_selection),
            candidates: Candidates {
                context_epoch: 1,
                explicit_selection: None,
                texts: vec!["橋".into(), "端".into()],
                sub_texts: vec!["をつかう".into(); 2],
                corresponding_count: vec![4; 2],
                candidate_ids: vec![11, 12],
                hiragana: "はしをつかう".into(),
                canonical_raw_input: Some("hashiwotsukau".into()),
            },
            ..Composition::default()
        };
        let snapshot = ClauseSnapshot {
            preview: composition.preview.clone(),
            suffix: composition.suffix.clone(),
            raw_input: composition.raw_input.clone(),
            raw_hiragana: composition.raw_hiragana.clone(),
            fixed_prefix: String::new(),
            corresponding_count: 4,
            selection_index: composition.selection_index,
            candidates: composition.candidates.clone(),
            is_split_derived: false,
            is_direct_split_remainder: false,
            is_pending_remainder: false,
            has_split_left_neighbor: false,
            right_boundary_displacement: 0,
            right_boundary_origin: None,
            split_group_id: None,
            consumed_prefix_restore: None,
            remainder_origin: None,
        };
        // Navigate to the following clause, then acknowledge a changed right
        // context. Only its current candidates are fresh; the left snapshot is old.
        composition.clause_snapshots.push(snapshot);
        composition.fixed_prefix = "橋".into();
        composition.preview = "橋を使う".into();
        composition.suffix.clear();
        composition.raw_input = "wotsukau".into();
        composition.raw_hiragana = "をつかう".into();
        composition.corresponding_count = 8;
        composition.selection_index = 0;
        composition.candidates = Candidates {
            context_epoch: 2,
            texts: vec!["を使う".into()],
            sub_texts: vec!["".into()],
            corresponding_count: vec![8],
            hiragana: "をつかう".into(),
            ..Candidates::default()
        };
        let mut backend = ContextBackend {
            popped: false,
            refreshes: 0,
        };
        let transition = ClauseState::transition_with_backend(
            &mut state(&mut composition),
            ClauseCommand::MoveBy(-1),
            ClauseTransitionInput::default(),
            &mut backend,
        )
        .unwrap();
        assert!(transition.effect.applied);
        assert_eq!(backend.refreshes, 1);
        assert_eq!(composition.raw_input, "hashiwotsukau");
        assert_eq!(composition.corresponding_count, 4);
        assert_eq!(composition.suffix, "をつかう");
        assert_eq!(composition.candidates.context_epoch, 2);
        assert_eq!(composition.candidates.texts[0], "箸");
        assert_eq!(
            composition.preview,
            if explicit_selection { "端" } else { "箸" }
        );
        if explicit_selection {
            assert_eq!(
                composition.candidates.candidate_ids[composition.selection_index as usize],
                0
            );
        }
    }
}

struct RankingBackend {
    epoch: u64,
    bridge_first: bool,
    unavailable: bool,
}
impl ClauseActionBackend for RankingBackend {
    fn context_epoch(&self) -> u64 {
        self.epoch
    }
    fn move_cursor(&mut self, _: i32) -> Result<Candidates> {
        // Model the real automatic first-clause contract: this is deliberately
        // NOT the requested full-span raw count4 and must not be used to refresh.
        Ok(Candidates {
            corresponding_count: vec![2],
            texts: vec!["は".into()],
            ..Candidates::default()
        })
    }
    fn shrink_text(&mut self, _: i32) -> Result<Candidates> {
        unreachable!()
    }
    fn refresh_context_candidates(&mut self, input_count: i32) -> Result<Candidates> {
        assert_eq!(input_count, 4);
        if self.unavailable {
            return Ok(Candidates::default());
        }
        Ok(Candidates {
            context_epoch: self.epoch,
            texts: if self.bridge_first {
                vec!["橋".into(), "箸".into()]
            } else {
                vec!["箸".into(), "橋".into()]
            },
            sub_texts: vec!["".into(); 2],
            corresponding_count: vec![4; 2],
            candidate_ids: vec![31, 32],
            hiragana: "はし".into(),
            ..Candidates::default()
        })
    }
}

fn single_clause() -> Composition {
    Composition {
        preview: "箸".into(),
        raw_input: "hashi".into(),
        raw_hiragana: "はし".into(),
        corresponding_count: 4,
        candidates: Candidates {
            context_epoch: 1,
            texts: vec!["箸".into(), "橋".into()],
            sub_texts: vec!["".into(); 2],
            corresponding_count: vec![4; 2],
            hiragana: "はし".into(),
            ..Candidates::default()
        },
        ..Composition::default()
    }
}

#[test]
fn context_refresh_preserves_full_boundary_and_publishes_an_otherwise_skipped_action() {
    let mut composition = single_clause();
    let mut backend = RankingBackend {
        epoch: 2,
        bridge_first: true,
        unavailable: false,
    };
    let effect = ClauseState::transition_with_backend(
        &mut state(&mut composition),
        ClauseCommand::MoveBy(0),
        ClauseTransitionInput::default(),
        &mut backend,
    )
    .unwrap()
    .effect;
    assert!(effect.applied && effect.update_pos);
    assert_eq!(composition.preview, "橋");
    assert_eq!(composition.corresponding_count, 4);
    assert_eq!(composition.raw_input, "hashi");
    backend.epoch = 3;
    backend.unavailable = true;
    let error = ClauseState::transition_with_backend(
        &mut state(&mut composition),
        ClauseCommand::MoveBy(0),
        ClauseTransitionInput::default(),
        &mut backend,
    )
    .unwrap_err();
    assert!(crate::engine::ipc_service::is_non_destructive_ipc_error(
        &error
    ));
    assert_eq!(composition.preview, "橋");
    assert_eq!(composition.raw_input, "hashi");
}

#[test]
fn explicit_selection_survives_reranking_to_zero_and_a_later_context_change() {
    let mut composition = single_clause();
    ClauseState::apply_set_selection(&mut state(&mut composition), &SetSelectionType::Number(1));
    let mut backend = RankingBackend {
        epoch: 2,
        bridge_first: true,
        unavailable: false,
    };
    for epoch in [2, 3] {
        backend.epoch = epoch;
        backend.bridge_first = epoch == 2;
        ClauseState::transition_with_backend(
            &mut state(&mut composition),
            ClauseCommand::MoveBy(0),
            ClauseTransitionInput::default(),
            &mut backend,
        )
        .unwrap();
        assert_eq!(composition.preview, "橋");
        assert_eq!(
            composition
                .candidates
                .explicit_selection
                .as_ref()
                .map(|choice| choice.surface.as_str()),
            Some("橋")
        );
        assert_eq!(composition.selection_index, if epoch == 2 { 0 } else { 1 });
    }
}

#[test]
fn script_choice_after_candidate_selection_survives_context_refresh_and_navigation() {
    use crate::engine::client_action::SetTextType;
    for kind in [
        SetTextType::Hiragana,
        SetTextType::Katakana,
        SetTextType::HalfKatakana,
        SetTextType::FullLatin,
        SetTextType::HalfLatin,
    ] {
        for selected_first in [false, true] {
            let mut composition = single_clause();
            if selected_first {
                ClauseState::apply_set_selection(
                    &mut state(&mut composition),
                    &SetSelectionType::Number(1),
                );
            }
            let surface = TextServiceFactory::converted_clause_preview_text(&kind, "hashi", "はし");
            composition.preview.clone_from(&surface);
            TextServiceFactory::remember_explicit_script_choice(
                &mut composition.candidates,
                &surface,
            );
            let mut backend = RankingBackend {
                epoch: 2,
                bridge_first: true,
                unavailable: false,
            };
            ClauseState::transition_with_backend(
                &mut state(&mut composition),
                ClauseCommand::MoveBy(0),
                ClauseTransitionInput::default(),
                &mut backend,
            )
            .unwrap();
            assert_eq!(composition.preview, surface);
            assert_eq!(
                composition
                    .candidates
                    .explicit_selection
                    .as_ref()
                    .map(|choice| choice.surface.as_str()),
                Some(surface.as_str())
            );
            assert_eq!(
                composition.candidates.candidate_ids[composition.selection_index as usize],
                0
            );
            assert_eq!(composition.raw_input, "hashi");
        }
    }
}

#[test]
fn reconversion_selection_keeps_merged_reading_candidates_without_context_or_backend_refresh() {
    use crate::engine::client_action::ClientAction;
    let action = ClientAction::SetSelection(SetSelectionType::Down);
    assert!(!TextServiceFactory::action_needs_context_update(
        &action, true
    ));
    assert!(TextServiceFactory::action_needs_context_update(
        &action, false
    ));
    let merged = Candidates {
        context_epoch: 1,
        texts: vec!["生".into(), "性".into(), "なま".into()],
        sub_texts: vec!["".into(); 3],
        corresponding_count: vec![2; 3],
        candidate_ids: vec![11, 12, 13],
        hiragana: "せい".into(),
        ..Candidates::default()
    };
    let mut composition = Composition {
        reconversion_original: Some("生".into()),
        preview: "生".into(),
        raw_input: "せい".into(),
        raw_hiragana: "せい".into(),
        corresponding_count: 2,
        candidates: merged.clone(),
        ..Composition::default()
    };
    // The backend has a newer epoch, but no backend call is valid for a merged
    // reconversion list: each method panics if selection tries to regenerate it.
    let mut backend = ContextBackend {
        popped: false,
        refreshes: 0,
    };
    for expected in ["性", "なま"] {
        let effect = ClauseState::transition_selection(
            &mut state(&mut composition),
            &SetSelectionType::Down,
            true,
            &mut backend,
        )
        .unwrap()
        .effect;
        assert!(effect.applied && !effect.update_pos);
        assert_eq!(composition.preview, expected);
        assert_eq!(composition.candidates.texts, merged.texts);
        assert_eq!(composition.candidates.candidate_ids, merged.candidate_ids);
        assert_eq!(composition.raw_input, "せい");
    }
    assert_eq!(backend.refreshes, 0);
}
