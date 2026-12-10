use super::{
    complete_async_edit_session_request, complete_sync_edit_session,
    composition_ops::{
        commit_shift_start_after_prepare, should_restore_detached_composition,
        CloseCompositionProgress,
    },
    is_non_destructive_edit_session_error,
    position::{caret_position_or_none, complete_async_position_request},
    selection::{
        collect_range_text, collect_range_text_prefix, decode_selected_text, prepare_set_text,
        should_apply_display_attribute, should_clear_display_attribute,
        MAX_RECONVERSION_UTF16_CODE_UNITS,
    },
    AsyncEditSession, EditSessionFailure, SelectedText,
};
use std::{cell::Cell, rc::Rc};
use windows::{
    core::HRESULT,
    Win32::UI::TextServices::{TF_E_DISCONNECTED, TF_E_LOCKED, TF_S_ASYNC},
};

fn collect_simulated_range_text(text: &[u16]) -> Vec<u16> {
    let mut cursor = 0;
    collect_range_text(|buffer| {
        let length = (text.len() - cursor).min(buffer.len());
        buffer[..length].copy_from_slice(&text[cursor..cursor + length]);
        cursor += length;
        Ok(length)
    })
    .expect("simulated range should be read completely")
}

#[test]
fn utf16_tsf_boundary_reads_1023_1024_and_1025_code_units_without_truncation() {
    for length in [1023, 1024, 1025] {
        let expected = "a".repeat(length).encode_utf16().collect::<Vec<_>>();
        assert_eq!(collect_simulated_range_text(&expected), expected);
    }
}

#[test]
fn utf16_tsf_boundary_preserves_surrogate_pair_split_across_chunks() {
    let expected = format!("{}😀末尾", "a".repeat(1023))
        .encode_utf16()
        .collect::<Vec<_>>();

    let actual = collect_simulated_range_text(&expected);

    assert_eq!(actual, expected);
    assert_eq!(
        String::from_utf16(&actual).unwrap(),
        format!("{}😀末尾", "a".repeat(1023))
    );
}

#[test]
fn selected_text_decoding_distinguishes_empty_valid_and_invalid_utf16() {
    assert!(matches!(
        decode_selected_text(&[]).unwrap(),
        SelectedText::Empty
    ));
    assert!(matches!(
        decode_selected_text(&"日本😀".encode_utf16().collect::<Vec<_>>()).unwrap(),
        SelectedText::Text(text) if text == "日本😀"
    ));
    assert!(matches!(
        decode_selected_text(&[0xd800]).unwrap(),
        SelectedText::Unsupported
    ));
    assert!(matches!(
        decode_selected_text(&vec![b'a' as u16; MAX_RECONVERSION_UTF16_CODE_UNITS + 1]).unwrap(),
        SelectedText::Unsupported
    ));
}

#[test]
fn reconversion_selection_reader_stops_after_the_limit_sentinel() {
    let source = vec![b'a' as u16; MAX_RECONVERSION_UTF16_CODE_UNITS * 4];
    let mut cursor = 0;
    let mut calls = 0;

    let actual = collect_range_text_prefix(MAX_RECONVERSION_UTF16_CODE_UNITS, |buffer| {
        calls += 1;
        let length = (source.len() - cursor).min(buffer.len());
        buffer[..length].copy_from_slice(&source[cursor..cursor + length]);
        cursor += length;
        Ok(length)
    })
    .unwrap();

    assert_eq!(actual.len(), MAX_RECONVERSION_UTF16_CODE_UNITS + 1);
    assert_eq!(cursor, MAX_RECONVERSION_UTF16_CODE_UNITS + 1);
    assert_eq!(calls, 1);
}

#[test]
fn utf16_tsf_boundary_prepares_display_range_and_suffix_in_code_units() {
    for text in ["😀かな", "か😀な", "かな𠮷"] {
        let (display_length, combined) =
            prepare_set_text(text, "😀後").expect("composition text should be prepared");

        assert_eq!(display_length, 4);
        assert_eq!(
            String::from_utf16(&combined).unwrap(),
            format!("{text}😀後")
        );
        assert_eq!(combined.len(), 7);
    }
}

#[test]
fn empty_primary_text_skips_the_tsf_display_attribute_range() {
    let (empty_len, empty_text) =
        prepare_set_text("", "").expect("empty composition text should be valid");
    let (suffix_only_len, suffix_only_text) =
        prepare_set_text("", "かな").expect("suffix-only composition text should be valid");

    assert_eq!(empty_len, 0);
    assert!(empty_text.is_empty());
    assert_eq!(suffix_only_len, 0);
    assert!(!suffix_only_text.is_empty());
    assert!(!should_apply_display_attribute(empty_len));
    assert!(!should_apply_display_attribute(suffix_only_len));
    assert!(should_apply_display_attribute(1));
    assert!(!should_clear_display_attribute(empty_len, true));
    assert!(should_clear_display_attribute(suffix_only_len, false));
    assert!(!should_clear_display_attribute(1, false));
}

#[test]
fn sync_edit_session_returns_callback_value_after_both_results_succeed() {
    let value = complete_sync_edit_session(Ok(HRESULT(0)), true, Some("completed".to_string()))
        .expect("completed callback result");

    assert_eq!(value, "completed");
}

#[test]
fn sync_edit_session_keeps_lock_rejection_distinct_from_request_failure() {
    let error = complete_sync_edit_session::<()>(Ok(TF_E_LOCKED), false, None)
        .expect_err("lock rejection must fail the session");

    assert_eq!(
        error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::Session(TF_E_LOCKED))
    );
    assert!(is_non_destructive_edit_session_error(&error));
}

#[test]
fn sync_edit_session_rejects_unexpected_async_completion() {
    let error = complete_sync_edit_session::<()>(Ok(TF_S_ASYNC), false, None)
        .expect_err("synchronous contract must not read a deferred result");

    assert_eq!(
        error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::UnexpectedAsync)
    );
}

#[test]
fn sync_edit_session_reports_context_destruction_as_request_failure() {
    let error = complete_sync_edit_session::<()>(Err(TF_E_DISCONNECTED), false, None)
        .expect_err("destroyed context must fail the outer request");

    assert_eq!(
        error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::Request(TF_E_DISCONNECTED))
    );
    assert!(is_non_destructive_edit_session_error(&error));
}

#[test]
fn sync_edit_session_requires_callback_completion() {
    let error = complete_sync_edit_session::<()>(Ok(HRESULT(0)), false, None)
        .expect_err("successful session without callback completion is invalid");

    assert_eq!(
        error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::CallbackNotCompleted)
    );
}

#[test]
fn sync_edit_session_marks_callback_hresult_as_potentially_destructive() {
    let error = complete_sync_edit_session::<()>(Ok(TF_E_LOCKED), true, None)
        .expect_err("callback HRESULT must remain distinct from lock rejection");

    assert_eq!(
        error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::Callback(TF_E_LOCKED))
    );
    assert!(!is_non_destructive_edit_session_error(&error));
}

#[test]
fn close_restores_detached_composition_until_end_succeeds() {
    let rejected = anyhow::Error::new(EditSessionFailure::Session(TF_E_LOCKED));
    let callback_failed = anyhow::Error::new(EditSessionFailure::Callback(TF_E_LOCKED));
    let unexpectedly_async = anyhow::Error::new(EditSessionFailure::UnexpectedAsync);

    assert!(should_restore_detached_composition(
        &rejected,
        CloseCompositionProgress::NotStarted,
    ));
    assert!(should_restore_detached_composition(
        &callback_failed,
        CloseCompositionProgress::NotStarted,
    ));
    assert!(should_restore_detached_composition(
        &callback_failed,
        CloseCompositionProgress::TextMutated,
    ));
    assert!(!should_restore_detached_composition(
        &callback_failed,
        CloseCompositionProgress::Ended,
    ));
    assert!(!should_restore_detached_composition(
        &unexpectedly_async,
        CloseCompositionProgress::NotStarted,
    ));
}

#[test]
fn shift_start_does_not_move_composition_boundary_when_preparation_fails() {
    let shift_count = Cell::new(0);
    let error = commit_shift_start_after_prepare(
        || anyhow::bail!("selection update failed"),
        || {
            shift_count.set(shift_count.get() + 1);
            Ok(())
        },
    )
    .expect_err("failed preparation must abort the boundary change");

    assert_eq!(error.to_string(), "selection update failed");
    assert_eq!(shift_count.get(), 0);
}

#[test]
fn shift_start_moves_composition_boundary_only_after_preparation() {
    let operation_order = Cell::new(0);
    commit_shift_start_after_prepare(
        || {
            assert_eq!(operation_order.get(), 0);
            operation_order.set(1);
            Ok(())
        },
        || {
            assert_eq!(operation_order.get(), 1);
            operation_order.set(2);
            Ok(())
        },
    )
    .expect("successful preparation should commit the boundary change");

    assert_eq!(operation_order.get(), 2);
}

#[test]
fn async_edit_session_runs_work_only_when_tsf_invokes_the_callback() {
    let callback_invoked = Rc::new(Cell::new(false));
    let completion_count = Rc::new(Cell::new(0));
    let session: windows::Win32::UI::TextServices::ITfEditSession = AsyncEditSession {
        callback: Rc::new({
            let callback_invoked = callback_invoked.clone();
            move |_| {
                callback_invoked.set(true);
                Ok(())
            }
        }),
        completion: Rc::new({
            let completion_count = completion_count.clone();
            move || completion_count.set(completion_count.get() + 1)
        }),
        completed: Cell::new(false),
    }
    .into();

    assert!(!callback_invoked.get());
    unsafe {
        session
            .DoEditSession(0)
            .expect("async callback should complete");
    }
    assert!(callback_invoked.get());
    assert_eq!(completion_count.get(), 1);
    drop(session);
    assert_eq!(completion_count.get(), 1);
}

#[test]
fn async_edit_session_runs_terminal_cleanup_when_callback_fails() {
    let completion_count = Rc::new(Cell::new(0));
    let session: windows::Win32::UI::TextServices::ITfEditSession = AsyncEditSession {
        callback: Rc::new(|_| anyhow::bail!("composition close failed")),
        completion: Rc::new({
            let completion_count = completion_count.clone();
            move || completion_count.set(completion_count.get() + 1)
        }),
        completed: Cell::new(false),
    }
    .into();

    unsafe {
        session
            .DoEditSession(0)
            .expect_err("callback failure must propagate");
    }
    assert_eq!(completion_count.get(), 1);
    drop(session);
    assert_eq!(completion_count.get(), 1);
}

#[test]
fn async_edit_session_releases_completion_guard_when_callback_never_runs() {
    let completion_count = Rc::new(Cell::new(0));
    let session: windows::Win32::UI::TextServices::ITfEditSession = AsyncEditSession {
        callback: Rc::new(|_| panic!("callback must not run")),
        completion: Rc::new({
            let completion_count = completion_count.clone();
            move || completion_count.set(completion_count.get() + 1)
        }),
        completed: Cell::new(false),
    }
    .into();

    drop(session);
    assert_eq!(completion_count.get(), 1);
}

#[test]
fn async_position_completion_runs_terminal_cleanup_after_success_or_cancellation() {
    let completion_count = Cell::new(0);
    let terminal_count = Cell::new(0);
    let on_complete = |_| completion_count.set(completion_count.get() + 1);
    let on_terminal = || terminal_count.set(terminal_count.get() + 1);

    assert!(complete_async_position_request(
        false,
        false,
        None,
        &on_complete,
        &on_terminal,
    ));
    assert_eq!(completion_count.get(), 0);
    assert_eq!(terminal_count.get(), 0);

    assert!(!complete_async_position_request(
        false,
        true,
        None,
        &on_complete,
        &on_terminal,
    ));
    assert_eq!(terminal_count.get(), 1);

    assert!(!complete_async_position_request(
        true,
        true,
        None,
        &on_complete,
        &on_terminal,
    ));
    assert_eq!(completion_count.get(), 1);
    assert_eq!(terminal_count.get(), 2);
}

#[test]
fn async_caret_read_failure_falls_back_to_an_unpositioned_mode_switch() {
    let position = caret_position_or_none(Err(anyhow::anyhow!("text extent unavailable")));

    assert!(position.is_none());
}

#[test]
fn async_edit_session_accepts_deferred_completion_without_reading_a_result() {
    complete_async_edit_session_request(Ok(TF_S_ASYNC))
        .expect("deferred async session is an accepted request");
}

#[test]
fn async_edit_session_reports_request_and_lock_failures_separately() {
    let request_error = complete_async_edit_session_request(Err(TF_E_DISCONNECTED))
        .expect_err("destroyed context must reject the outer request");
    assert_eq!(
        request_error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::Request(TF_E_DISCONNECTED))
    );

    let session_error = complete_async_edit_session_request(Ok(TF_E_LOCKED))
        .expect_err("lock rejection must reject the async session");
    assert_eq!(
        session_error.downcast_ref::<EditSessionFailure>(),
        Some(&EditSessionFailure::Session(TF_E_LOCKED))
    );
}
