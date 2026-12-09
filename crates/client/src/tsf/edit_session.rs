use macros::anyhow;
use windows::{
    core::{implement, AsImpl, IUnknown, Interface, HRESULT, VARIANT},
    Win32::{
        Foundation::RECT,
        UI::TextServices::{
            ITfComposition, ITfCompositionSink, ITfContext, ITfContextComposition, ITfEditSession,
            ITfEditSession_Impl, ITfInsertAtSelection, ITfRange, ITfTextInputProcessor,
            GUID_PROP_ATTRIBUTE, TF_AE_NONE, TF_ANCHOR_END, TF_ANCHOR_START, TF_DEFAULT_SELECTION,
            TF_ES_ASYNC, TF_ES_READ, TF_ES_READWRITE, TF_ES_SYNC, TF_IAS_QUERYONLY, TF_SELECTION,
            TF_SELECTIONSTYLE, TF_ST_CORRECTION, TF_S_ASYNC, TF_TF_MOVESTART,
        },
    },
};

use std::{cell::Cell, fmt, mem::ManuallyDrop, rc::Rc, time::Instant};

use anyhow::Result;

use crate::{
    engine::{
        ipc_service::current_input_trace_request_id,
        state::IMEState,
        window_state::{CandidateWindowUpdate, CandidateWindowUpdateKind},
    },
    extension::{utf16_code_unit_len, StringExt as _},
    globals::GUID_DISPLAY_ATTRIBUTE,
};
use shared::proto::WindowPosition;

use super::factory::TextServiceFactory;

#[derive(Clone, Copy)]
enum CandidateWindowPositionMode {
    Force,
    Throttled,
}

#[implement(ITfEditSession)]
struct EditSession<'a, T> {
    callback: Rc<dyn Fn(u32) -> anyhow::Result<T>>,
    pub result: Cell<Option<T>>,
    callback_started: Cell<bool>,
    phantom: std::marker::PhantomData<&'a T>,
}

#[implement(ITfEditSession)]
struct AsyncEditSession {
    callback: Rc<dyn Fn(u32) -> anyhow::Result<()>>,
    completion: Rc<dyn Fn()>,
    completed: Cell<bool>,
}

impl AsyncEditSession {
    fn complete(&self) {
        if !self.completed.replace(true) {
            (self.completion)();
        }
    }
}

impl Drop for AsyncEditSession {
    fn drop(&mut self) {
        self.complete();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditSessionFailure {
    Request(HRESULT),
    Session(HRESULT),
    Callback(HRESULT),
    UnexpectedAsync,
    CallbackNotCompleted,
}

impl fmt::Display for EditSessionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(hresult) => {
                write!(formatter, "RequestEditSession failed: {hresult:?}")
            }
            Self::Session(hresult) => {
                write!(formatter, "edit session was rejected: {hresult:?}")
            }
            Self::Callback(hresult) => {
                write!(formatter, "edit session callback failed: {hresult:?}")
            }
            Self::UnexpectedAsync => {
                write!(formatter, "synchronous edit session was deferred")
            }
            Self::CallbackNotCompleted => {
                write!(formatter, "edit session completed without callback result")
            }
        }
    }
}

impl std::error::Error for EditSessionFailure {}

pub(crate) fn is_non_destructive_edit_session_error(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<EditSessionFailure>(),
        Some(
            EditSessionFailure::Request(_)
                | EditSessionFailure::Session(_)
                | EditSessionFailure::UnexpectedAsync
                | EditSessionFailure::CallbackNotCompleted
        )
    )
}

pub(crate) fn is_edit_session_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<EditSessionFailure>().is_some()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CloseCompositionProgress {
    #[default]
    NotStarted,
    TextMutated,
    Ended,
}

fn should_restore_detached_composition(
    error: &anyhow::Error,
    progress: CloseCompositionProgress,
) -> bool {
    progress != CloseCompositionProgress::Ended
        && !matches!(
            error.downcast_ref::<EditSessionFailure>(),
            Some(EditSessionFailure::UnexpectedAsync)
        )
}

fn complete_sync_edit_session<T>(
    request_result: std::result::Result<HRESULT, HRESULT>,
    callback_started: bool,
    callback_result: Option<T>,
) -> Result<T> {
    let session_result = request_result
        .map_err(|hresult| anyhow::Error::new(EditSessionFailure::Request(hresult)))?;
    if session_result == TF_S_ASYNC {
        return Err(anyhow::Error::new(EditSessionFailure::UnexpectedAsync));
    }
    session_result.ok().map_err(|_| {
        let failure = if callback_started {
            EditSessionFailure::Callback(session_result)
        } else {
            EditSessionFailure::Session(session_result)
        };
        anyhow::Error::new(failure)
    })?;
    callback_result.ok_or_else(|| anyhow::Error::new(EditSessionFailure::CallbackNotCompleted))
}

fn complete_async_edit_session_request(
    request_result: std::result::Result<HRESULT, HRESULT>,
) -> Result<()> {
    let session_result = request_result
        .map_err(|hresult| anyhow::Error::new(EditSessionFailure::Request(hresult)))?;
    session_result
        .ok()
        .map_err(|_| anyhow::Error::new(EditSessionFailure::Session(session_result)))
}

fn commit_shift_start_after_prepare(
    prepare_suffix: impl FnOnce() -> Result<()>,
    shift_composition_start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    prepare_suffix()?;
    shift_composition_start()
}

fn sync_edit_session<T>(
    client_id: u32,
    context: ITfContext,
    access: windows::Win32::UI::TextServices::TF_CONTEXT_EDIT_CONTEXT_FLAGS,
    callback: Rc<dyn Fn(u32) -> anyhow::Result<T>>,
) -> Result<T> {
    let session: ITfEditSession = EditSession {
        callback,
        result: Cell::new(None),
        callback_started: Cell::new(false),
        phantom: std::marker::PhantomData,
    }
    .into();

    let request_result =
        unsafe { context.RequestEditSession(client_id, &session, access | TF_ES_SYNC) }
            .map_err(|error| error.code());
    let session: &EditSession<'_, T> =
        unsafe { <ITfEditSession as AsImpl<EditSession<'_, T>>>::as_impl(&session) };
    complete_sync_edit_session(
        request_result,
        session.callback_started.get(),
        session.result.take(),
    )
}

pub fn read_edit_session<T>(
    client_id: u32,
    context: ITfContext,
    callback: Rc<dyn Fn(u32) -> anyhow::Result<T>>,
) -> Result<T> {
    sync_edit_session(client_id, context, TF_ES_READ, callback)
}

pub fn write_edit_session<T>(
    client_id: u32,
    context: ITfContext,
    callback: Rc<dyn Fn(u32) -> anyhow::Result<T>>,
) -> Result<T> {
    sync_edit_session(client_id, context, TF_ES_READWRITE, callback)
}

fn request_async_edit_session(
    client_id: u32,
    context: ITfContext,
    access: windows::Win32::UI::TextServices::TF_CONTEXT_EDIT_CONTEXT_FLAGS,
    callback: Rc<dyn Fn(u32) -> anyhow::Result<()>>,
    completion: Rc<dyn Fn()>,
) -> Result<()> {
    let session: ITfEditSession = AsyncEditSession {
        callback,
        completion,
        completed: Cell::new(false),
    }
    .into();
    let request_result =
        unsafe { context.RequestEditSession(client_id, &session, access | TF_ES_ASYNC) }
            .map_err(|error| error.code());
    complete_async_edit_session_request(request_result)
}

fn request_async_read_edit_session(
    client_id: u32,
    context: ITfContext,
    callback: Rc<dyn Fn(u32) -> anyhow::Result<()>>,
    completion: Rc<dyn Fn()>,
) -> Result<()> {
    request_async_edit_session(client_id, context, TF_ES_READ, callback, completion)
}

fn request_async_write_edit_session(
    client_id: u32,
    context: ITfContext,
    callback: Rc<dyn Fn(u32) -> anyhow::Result<()>>,
    completion: Rc<dyn Fn()>,
) -> Result<()> {
    request_async_edit_session(client_id, context, TF_ES_READWRITE, callback, completion)
}

impl<'a, T> ITfEditSession_Impl for EditSession_Impl<'a, T> {
    #[anyhow]
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        self.callback_started.set(true);
        let result = (self.callback)(cookie)?;
        self.result.set(Some(result));
        Ok(())
    }
}

impl ITfEditSession_Impl for AsyncEditSession_Impl {
    #[anyhow]
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        let result = (self.callback)(cookie);
        self.complete();
        result
    }
}

fn close_composition_callback(
    composition: ITfComposition,
    context: ITfContext,
    discard_text: bool,
) -> Rc<dyn Fn(u32) -> anyhow::Result<()>> {
    close_composition_callback_with_progress(
        composition,
        context,
        discard_text,
        Rc::new(Cell::new(CloseCompositionProgress::NotStarted)),
    )
}

fn close_composition_callback_with_progress(
    composition: ITfComposition,
    context: ITfContext,
    discard_text: bool,
    progress: Rc<Cell<CloseCompositionProgress>>,
) -> Rc<dyn Fn(u32) -> anyhow::Result<()>> {
    Rc::new(move |cookie| unsafe {
        let range: ITfRange = composition.GetRange()?;

        if discard_text {
            range.SetText(cookie, TF_ST_CORRECTION, &[])?;
        } else {
            let range_new = range.Clone()?;
            let text = read_all_range_text(cookie, &range_new)?;
            range.SetText(cookie, TF_ST_CORRECTION, &text)?;
        }
        progress.set(CloseCompositionProgress::TextMutated);

        let prop = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
        prop.Clear(cookie, &range)?;

        range.Collapse(cookie, TF_ANCHOR_END)?;
        let selection = TF_SELECTION {
            range: ManuallyDrop::new(Some(range.clone())),
            style: TF_SELECTIONSTYLE {
                ase: TF_AE_NONE,
                fInterimChar: false.into(),
            },
        };

        context.SetSelection(cookie, &[selection])?;
        composition.EndComposition(cookie)?;
        progress.set(CloseCompositionProgress::Ended);
        Ok(())
    })
}

const RANGE_TEXT_CHUNK_CODE_UNITS: usize = 1024;

#[cfg(test)]
mod preview_continuation_tests;
const MAX_RECONVERSION_UTF16_CODE_UNITS: usize = 256;

pub(crate) enum SelectedText {
    Empty,
    Text(String),
    Unsupported,
}

fn collect_range_text(
    mut read: impl FnMut(&mut [u16]) -> anyhow::Result<usize>,
) -> anyhow::Result<Vec<u16>> {
    let mut text = Vec::new();
    loop {
        let mut chunk = [0u16; RANGE_TEXT_CHUNK_CODE_UNITS];
        let length = read(&mut chunk)?;
        if length > chunk.len() {
            anyhow::bail!(
                "ITfRange::GetText returned {length} UTF-16 code units for a {}-unit buffer",
                chunk.len()
            );
        }
        if length == 0 {
            return Ok(text);
        }
        text.extend_from_slice(&chunk[..length]);
    }
}

fn read_all_range_text(cookie: u32, range: &ITfRange) -> anyhow::Result<Vec<u16>> {
    collect_range_text(|chunk| unsafe {
        let mut length = 0;
        range.GetText(cookie, TF_TF_MOVESTART, chunk, &mut length)?;
        usize::try_from(length)
            .map_err(|_| anyhow::anyhow!("ITfRange::GetText returned a negative length"))
    })
}

fn collect_range_text_prefix(
    max_code_units: usize,
    mut read: impl FnMut(&mut [u16]) -> anyhow::Result<usize>,
) -> anyhow::Result<Vec<u16>> {
    let mut text = Vec::new();
    while text.len() <= max_code_units {
        let remaining = max_code_units + 1 - text.len();
        let mut chunk = vec![0u16; remaining.min(RANGE_TEXT_CHUNK_CODE_UNITS)];
        let length = read(&mut chunk)?;
        if length > chunk.len() {
            anyhow::bail!(
                "ITfRange::GetText returned {length} UTF-16 code units for a {}-unit buffer",
                chunk.len()
            );
        }
        if length == 0 {
            break;
        }
        text.extend_from_slice(&chunk[..length]);
    }
    Ok(text)
}

fn read_range_text_prefix(
    cookie: u32,
    range: &ITfRange,
    max_code_units: usize,
) -> anyhow::Result<Vec<u16>> {
    collect_range_text_prefix(max_code_units, |chunk| unsafe {
        let mut length = 0;
        range.GetText(cookie, TF_TF_MOVESTART, chunk, &mut length)?;
        usize::try_from(length)
            .map_err(|_| anyhow::anyhow!("ITfRange::GetText returned a negative length"))
    })
}

fn selected_text_for_cookie(cookie: u32, context: &ITfContext) -> anyhow::Result<SelectedText> {
    let mut selection: [TF_SELECTION; 1] = [TF_SELECTION::default()];
    let mut fetched = 0;
    unsafe {
        context.GetSelection(cookie, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)?;
    }
    let Some(range) = (fetched > 0).then(|| selection[0].range.as_ref()).flatten() else {
        return Ok(SelectedText::Empty);
    };
    reconversion_text_for_cookie(cookie, range)
}

fn reconversion_text_for_cookie(cookie: u32, range: &ITfRange) -> anyhow::Result<SelectedText> {
    let readable_range = unsafe { range.Clone()? };
    let text = read_range_text_prefix(cookie, &readable_range, MAX_RECONVERSION_UTF16_CODE_UNITS)?;
    decode_selected_text(&text)
}

fn has_nonempty_selection_for_cookie(cookie: u32, context: &ITfContext) -> anyhow::Result<bool> {
    let mut selection: [TF_SELECTION; 1] = [TF_SELECTION::default()];
    let mut fetched = 0;
    unsafe {
        context.GetSelection(cookie, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)?;
    }
    let Some(range) = (fetched > 0).then(|| selection[0].range.as_ref()).flatten() else {
        return Ok(false);
    };
    Ok(!unsafe { range.IsEmpty(cookie)? }.as_bool())
}

fn decode_selected_text(text: &[u16]) -> anyhow::Result<SelectedText> {
    if text.is_empty() {
        return Ok(SelectedText::Empty);
    }
    if text.len() > MAX_RECONVERSION_UTF16_CODE_UNITS {
        return Ok(SelectedText::Unsupported);
    }
    Ok(match String::from_utf16(text) {
        Ok(text) => SelectedText::Text(text),
        Err(_) => SelectedText::Unsupported,
    })
}

fn prepare_set_text(text: &str, subtext: &str) -> anyhow::Result<(i32, Vec<u16>)> {
    Ok((
        utf16_code_unit_len(text)?,
        format!("{text}{subtext}").as_str().to_wide_16_unpadded(),
    ))
}

#[inline]
fn should_apply_display_attribute(text_len: i32) -> bool {
    text_len > 0
}

#[inline]
fn should_clear_display_attribute(text_len: i32, combined_text_is_empty: bool) -> bool {
    text_len == 0 && !combined_text_is_empty
}

fn has_same_com_identity<I: Interface>(left: &I, right: &I) -> bool {
    match (left.cast::<IUnknown>(), right.cast::<IUnknown>()) {
        (Ok(left), Ok(right)) => left.as_raw() == right.as_raw(),
        (Err(left_error), Err(right_error)) => {
            tracing::warn!(?left_error, ?right_error, "Failed to query COM identities");
            false
        }
        (Err(error), _) | (_, Err(error)) => {
            tracing::warn!(?error, "Failed to query COM identity");
            false
        }
    }
}

fn window_position_for_range(
    context: &ITfContext,
    cookie: u32,
    range: &ITfRange,
) -> Result<WindowPosition> {
    unsafe {
        let view = context.GetActiveView()?;
        let mut rect = RECT::default();
        let mut clipped = false.into();
        view.GetTextExt(cookie, range, &mut rect, &mut clipped)?;
        Ok(WindowPosition {
            top: rect.top,
            left: rect.left,
            bottom: rect.bottom,
            right: rect.right,
        })
    }
}

fn caret_window_position_for_cookie(
    context: &ITfContext,
    cookie: u32,
) -> Result<Option<WindowPosition>> {
    unsafe {
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0;
        context.GetSelection(
            cookie,
            windows::Win32::UI::TextServices::TF_DEFAULT_SELECTION,
            &mut selection,
            &mut fetched,
        )?;
        if fetched == 0 {
            return Ok(None);
        }
        let Some(range) = selection[0].range.as_ref() else {
            return Ok(None);
        };
        let range = range.Clone()?;
        range.Collapse(cookie, TF_ANCHOR_END)?;
        window_position_for_range(context, cookie, &range).map(Some)
    }
}

fn complete_async_position_request(
    callback_succeeded: bool,
    request_accepted: bool,
    position: Option<WindowPosition>,
    on_complete: &dyn Fn(Option<WindowPosition>),
    on_terminal: &dyn Fn(),
) -> bool {
    if callback_succeeded {
        on_complete(position);
        on_terminal();
        false
    } else if request_accepted {
        on_terminal();
        false
    } else {
        // RequestEditSession may release the COM object before returning its rejection.
        // Let the caller handle that error; only route cancellation after acceptance.
        true
    }
}

fn caret_position_or_none(result: Result<Option<WindowPosition>>) -> Option<WindowPosition> {
    match result {
        Ok(position) => position,
        Err(error) => {
            tracing::warn!("Failed to obtain caret window position: {error:?}");
            None
        }
    }
}

impl TextServiceFactory {
    pub(crate) fn has_nonempty_selection(&self, context: &ITfContext) -> Result<bool> {
        let tid = self.borrow()?.tid;
        let context = context.clone();
        read_edit_session(
            tid,
            context.clone(),
            Rc::new(move |cookie| has_nonempty_selection_for_cookie(cookie, &context)),
        )
    }

    pub(crate) fn selected_text(&self, context: &ITfContext) -> Result<SelectedText> {
        let tid = self.borrow()?.tid;
        let context = context.clone();
        read_edit_session(
            tid,
            context.clone(),
            Rc::new(move |cookie| selected_text_for_cookie(cookie, &context)),
        )
    }

    pub(crate) fn reconversion_text_for_range(
        &self,
        context: &ITfContext,
        range: &ITfRange,
    ) -> Result<SelectedText> {
        let range_context = unsafe { range.GetContext()? };
        if !has_same_com_identity(context, &range_context) {
            anyhow::bail!("Reconversion range belongs to a different TSF context");
        }
        let tid = self.borrow()?.tid;
        let context = context.clone();
        let range = unsafe { range.Clone()? };
        read_edit_session(
            tid,
            context,
            Rc::new(move |cookie| reconversion_text_for_cookie(cookie, &range)),
        )
    }

    pub(crate) fn start_composition_on_selected_text(
        &self,
        context: &ITfContext,
        expected_text: &str,
    ) -> Result<bool> {
        let (tid, sink) = {
            let text_service = self.borrow()?;
            (text_service.tid, text_service.this::<ITfCompositionSink>()?)
        };
        let context = context.clone();
        let context_composition = context.cast::<ITfContextComposition>()?;
        let expected_text = expected_text.to_string();
        let composition = write_edit_session(
            tid,
            context.clone(),
            Rc::new(move |cookie| {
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
                let Some(range) = (fetched > 0).then(|| selection[0].range.as_ref()).flatten()
                else {
                    return Ok(None);
                };
                let readable_range = unsafe { range.Clone()? };
                let current_text = read_range_text_prefix(
                    cookie,
                    &readable_range,
                    MAX_RECONVERSION_UTF16_CODE_UNITS,
                )?;
                if String::from_utf16(&current_text).ok().as_deref() != Some(&expected_text) {
                    return Ok(None);
                }
                let composition =
                    unsafe { context_composition.StartComposition(cookie, range, &sink)? };
                Ok(Some(composition))
            }),
        )?;

        let Some(composition) = composition else {
            return Ok(false);
        };
        let mut text_service = self.borrow_mut()?;
        text_service.borrow_mut_composition()?.tip_composition = Some(composition);
        text_service.invalidate_mode_switch_requests();
        Ok(true)
    }

    pub(crate) fn start_composition_on_reconversion_range(
        &self,
        context: &ITfContext,
        range: &ITfRange,
        expected_text: &str,
    ) -> Result<bool> {
        let range_context = unsafe { range.GetContext()? };
        if !has_same_com_identity(context, &range_context) {
            anyhow::bail!("Reconversion range belongs to a different TSF context");
        }
        let (tid, sink) = {
            let text_service = self.borrow()?;
            (text_service.tid, text_service.this::<ITfCompositionSink>()?)
        };
        let context = context.clone();
        let context_composition = context.cast::<ITfContextComposition>()?;
        let range = unsafe { range.Clone()? };
        let expected_text = expected_text.to_string();
        let composition = write_edit_session(
            tid,
            context,
            Rc::new(move |cookie| {
                let readable_range = unsafe { range.Clone()? };
                let current_text = read_range_text_prefix(
                    cookie,
                    &readable_range,
                    MAX_RECONVERSION_UTF16_CODE_UNITS,
                )?;
                if String::from_utf16(&current_text).ok().as_deref() != Some(&expected_text) {
                    return Ok(None);
                }
                let composition =
                    unsafe { context_composition.StartComposition(cookie, &range, &sink)? };
                Ok(Some(composition))
            }),
        )?;

        let Some(composition) = composition else {
            return Ok(false);
        };
        let mut text_service = self.borrow_mut()?;
        text_service.borrow_mut_composition()?.tip_composition = Some(composition);
        text_service.invalidate_mode_switch_requests();
        Ok(true)
    }

    fn log_candidate_window_position_performance(
        request_id: u64,
        stage: &str,
        start: Instant,
        details: impl Into<String>,
    ) {
        if let Ok(Some(ipc_service)) = IMEState::ipc_service() {
            ipc_service.log_client_performance(
                request_id,
                "candidate_window_position",
                stage,
                start.elapsed(),
                details.into(),
            );
        }
    }

    fn close_composition(&self, discard_text: bool) -> Result<()> {
        let pending_close = {
            let text_service = self.borrow()?;
            let composition = {
                let current = text_service.borrow_composition()?;
                current.tip_composition.clone()
            };

            if let Some(composition) = composition {
                // Resolve every fallible prerequisite before detaching the live handle. If the
                // context is already unavailable, the composition must remain current so a
                // later close attempt can still find it.
                let tid = text_service.tid;
                let context = text_service.context::<ITfContext>()?;

                // Detach before asking TSF to end the composition. EndComposition may invoke
                // OnCompositionTerminated reentrantly; leaving this handle current would make
                // that self-initiated callback reset deferred input queued for recovery.
                text_service.borrow_mut_composition()?.tip_composition = None;
                Some((tid, context, composition))
            } else {
                None
            }
        };

        if let Some((tid, context, composition)) = pending_close {
            let progress = Rc::new(Cell::new(CloseCompositionProgress::NotStarted));

            let result = write_edit_session(
                tid,
                context.clone(),
                close_composition_callback_with_progress(
                    composition.clone(),
                    context,
                    discard_text,
                    progress.clone(),
                ),
            );

            let mut restored = false;
            if let Err(error) = &result {
                // Until EndComposition succeeds the old handle remains active and must be
                // retained for a later close retry, even if SetText already changed its
                // range. Unexpected asynchronous execution is the exception: its callback
                // may still terminate the detached handle after this function returns.
                if should_restore_detached_composition(error, progress.get()) {
                    let text_service = self.borrow()?;
                    let mut current = text_service.borrow_mut_composition()?;
                    if current.tip_composition.is_none() {
                        current.tip_composition = Some(composition);
                        restored = true;
                    }
                }
            }

            if !restored {
                if let Ok(mut text_service) = self.borrow_mut() {
                    text_service.surrounding_text_context_state.invalidate();
                }
            }

            result?;
        } else {
            tracing::warn!("Composition is not started");
        }

        Ok(())
    }

    pub(crate) fn end_composition_async_best_effort(&self) {
        let request_result: Result<()> = (|| {
            let text_service = self.borrow()?;
            let Some(composition) = text_service.borrow_composition()?.tip_composition.clone()
            else {
                return Ok(());
            };
            let context = text_service.context::<ITfContext>()?;
            let tid = text_service.tid;
            request_async_write_edit_session(
                tid,
                context.clone(),
                close_composition_callback(composition, context, false),
                Rc::new(|| {}),
            )
        })();

        if let Err(error) = request_result {
            tracing::warn!(?error, "Failed to request best-effort composition end");
        }
    }

    pub(crate) fn end_composition_async_on_success(
        &self,
        is_current: Rc<dyn Fn() -> bool>,
        on_success: Rc<dyn Fn()>,
        on_terminal: Rc<dyn Fn()>,
    ) -> Result<()> {
        let (tid, context, composition) = {
            let text_service = self.borrow()?;
            let tid = text_service.tid;
            let context = text_service.context::<ITfContext>()?;
            let composition = text_service.borrow_composition()?.tip_composition.clone();
            (tid, context, composition)
        };
        let Some(composition) = composition else {
            if is_current() {
                on_success();
            } else {
                on_terminal();
            }
            return Ok(());
        };
        let close = close_composition_callback(composition, context.clone(), false);
        request_async_write_edit_session(
            tid,
            context,
            Rc::new(move |cookie| {
                if !is_current() {
                    tracing::debug!("Skip stale asynchronous composition end callback");
                    return Ok(());
                }
                close(cookie)?;
                on_success();
                Ok(())
            }),
            on_terminal,
        )
    }

    #[tracing::instrument]
    pub fn start_composition(&self) -> Result<()> {
        tracing::debug!("start_composition");

        let tip_exists = {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?;
            composition.tip_composition.is_some()
        };

        if tip_exists {
            self.end_composition()?;
        }

        // Closing a stale composition can run host callbacks and switch the active
        // context. Acquire every interface only after the close has completed.
        let mut text_service = self.borrow_mut()?;
        let context = text_service.context()?;
        let context_composition = text_service.context::<ITfContextComposition>()?;
        let sink = text_service.this::<ITfCompositionSink>()?;
        let insert = text_service.context::<ITfInsertAtSelection>()?;

        let composition = write_edit_session::<ITfComposition>(
            text_service.tid,
            context,
            Rc::new({
                move |cookie| unsafe {
                    let range = insert.InsertTextAtSelection(cookie, TF_IAS_QUERYONLY, &[])?;
                    let composition =
                        context_composition.StartComposition(cookie, &range, &sink)?;

                    Ok(composition)
                }
            }),
        )?;

        tracing::debug!("Composition started {composition:?}");
        text_service.borrow_mut_composition()?.tip_composition = Some(composition);
        // An idle mode-switch request may still be waiting for its asynchronous caret read.
        // Starting a composition makes that request stale even if this composition ends before
        // the callback arrives.
        text_service.invalidate_mode_switch_requests();

        Ok(())
    }

    #[tracing::instrument]
    pub fn end_composition(&self) -> Result<()> {
        tracing::debug!("end_composition");
        self.close_composition(false)
    }

    #[tracing::instrument]
    pub fn abort_composition(&self) -> Result<()> {
        tracing::debug!("abort_composition");
        self.close_composition(true)
    }

    #[tracing::instrument]
    pub fn discard_composition_text(&self) -> Result<()> {
        tracing::debug!("discard_composition_text");
        self.close_composition(true)
    }

    #[tracing::instrument]
    pub fn set_text(&self, text: &str, subtext: &str) -> Result<()> {
        let text_service = self.borrow()?;

        if let Some(composition) = text_service.borrow_composition()?.tip_composition.clone() {
            write_edit_session(
                text_service.tid,
                text_service.context()?,
                Rc::new({
                    let (text_len, text) = prepare_set_text(text, subtext)?;
                    let combined_text_is_empty = text.is_empty();
                    let context = text_service.context::<ITfContext>()?;
                    let display_attribute_atom = text_service.display_attribute_atom.clone();

                    move |cookie| unsafe {
                        let range = composition.GetRange()?;
                        range.SetText(cookie, TF_ST_CORRECTION, &text)?;

                        // TSF rejects ShiftEnd(0) / SetValue on an empty range in hosts such
                        // as Windows 11 Notepad. Final deletion still has to update the
                        // composition range and caret, but there is no display span to style.
                        if should_apply_display_attribute(text_len) {
                            let text_range = range.Clone()?;
                            text_range.Collapse(cookie, TF_ANCHOR_START)?;
                            let mut shifted: i32 = 0;
                            text_range.ShiftEnd(
                                cookie,
                                text_len,
                                &mut shifted,
                                std::ptr::null(),
                            )?;
                            let display_attribute =
                                display_attribute_atom.get(&GUID_DISPLAY_ATTRIBUTE);
                            if let Some(display_attribute) = display_attribute {
                                let pvar = VARIANT::from(*display_attribute as i32);
                                let prop = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
                                prop.SetValue(cookie, &text_range, &pvar)?;
                            }
                        } else if should_clear_display_attribute(text_len, combined_text_is_empty) {
                            // TF_ST_CORRECTION can retain the old property on the new
                            // suffix-only text. With no primary span, clear it explicitly.
                            let prop = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
                            prop.Clear(cookie, &range)?;
                        }

                        range.Collapse(cookie, TF_ANCHOR_END)?;
                        let selection = TF_SELECTION {
                            range: ManuallyDrop::new(Some(range.clone())),
                            style: TF_SELECTIONSTYLE {
                                ase: TF_AE_NONE,
                                fInterimChar: false.into(),
                            },
                        };

                        context.SetSelection(cookie, &[selection])?;

                        Ok(())
                    }
                }),
            )?;
        } else {
            tracing::warn!("Composition is not started");
        }

        Ok(())
    }

    #[tracing::instrument]
    pub(crate) fn commit_preview_and_continue(
        &self,
        committed: &str,
        following: &str,
    ) -> Result<()> {
        let result = (|| -> Result<()> {
            let (tid, composition, context, display_attribute_atom) = {
                let text_service = self.borrow()?;
                let composition = text_service
                    .borrow_composition()?
                    .tip_composition
                    .clone()
                    .ok_or_else(|| anyhow::Error::new(EditSessionFailure::CallbackNotCompleted))?;
                let context = text_service.context::<ITfContext>()?;
                (
                    text_service.tid,
                    composition,
                    context,
                    text_service.display_attribute_atom.clone(),
                )
            };
            let (committed_len, text) = prepare_set_text(committed, following)?;
            anyhow::ensure!(
                !following.is_empty(),
                "Preview continuation must retain live input"
            );
            write_edit_session(
                tid,
                context.clone(),
                Rc::new(move |cookie| unsafe {
                    // Publish exactly one TSF edit. A second SetText session can
                    // replace the IMM32 result buffer before its result notification
                    // is delivered, dropping the prefix even though ShiftStart succeeded.
                    let range = composition.GetRange()?;
                    range.SetText(cookie, TF_ST_CORRECTION, &text)?;
                    let prepared_range = composition.GetRange()?;
                    let readable = prepared_range.Clone()?;
                    anyhow::ensure!(
                        read_range_text_prefix(cookie, &readable, text.len())? == text,
                        "Prepared composition does not span the full preview continuation"
                    );
                    let following_range = prepared_range.Clone()?;
                    let mut shifted = 0;
                    following_range.ShiftStart(
                        cookie,
                        committed_len,
                        &mut shifted,
                        std::ptr::null(),
                    )?;
                    anyhow::ensure!(
                        shifted == committed_len,
                        "Preview boundary stopped before the committed prefix"
                    );
                    let comparison =
                        following_range.CompareStart(cookie, &prepared_range, TF_ANCHOR_END)?;
                    anyhow::ensure!(
                        comparison < 0,
                        "Preview boundary must leave following text inside the composition"
                    );

                    let property = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
                    property.Clear(cookie, &prepared_range)?;
                    if let Some(atom) = display_attribute_atom.get(&GUID_DISPLAY_ATTRIBUTE) {
                        property.SetValue(
                            cookie,
                            &following_range,
                            &VARIANT::from(*atom as i32),
                        )?;
                    }
                    let boundary = following_range.Clone()?;
                    boundary.Collapse(cookie, TF_ANCHOR_START)?;
                    following_range.Collapse(cookie, TF_ANCHOR_END)?;
                    context.SetSelection(
                        cookie,
                        &[TF_SELECTION {
                            range: ManuallyDrop::new(Some(following_range)),
                            style: TF_SELECTIONSTYLE {
                                ase: TF_AE_NONE,
                                fInterimChar: false.into(),
                            },
                        }],
                    )?;
                    // This is the only irreversible change and remains last, so
                    // failed preparation cannot shift the committed prefix twice.
                    composition.ShiftStart(cookie, &boundary)?;
                    Ok(())
                }),
            )
        })();
        if result.is_err() {
            if let Ok(mut text_service) = self.borrow_mut() {
                text_service.surrounding_text_context_state.invalidate();
            }
        }
        result
    }

    #[tracing::instrument]
    pub fn shift_start(&self, text: &str, subtext: &str) -> Result<()> {
        let shift_target = {
            let text_service = self.borrow()?;
            let composition = text_service.borrow_composition()?.tip_composition.clone();
            if let Some(composition) = composition {
                Some((
                    text_service.tid,
                    composition,
                    text_service.context::<ITfContext>()?,
                    text_service.display_attribute_atom.clone(),
                ))
            } else {
                None
            }
        };

        if let Some((tid, composition, context, display_attribute_atom)) = shift_target {
            let result = write_edit_session(
                tid,
                context.clone(),
                Rc::new({
                    let text_len = utf16_code_unit_len(text)?;
                    let subtext = subtext.to_wide_16_unpadded();

                    move |cookie| unsafe {
                        let composition_range = composition.GetRange()?;

                        commit_shift_start_after_prepare(
                            || {
                                let prop = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
                                prop.Clear(cookie, &composition_range)?;

                                let suffix_range = composition_range.Clone()?;
                                let mut shifted = 0;
                                suffix_range.ShiftStart(
                                    cookie,
                                    text_len,
                                    &mut shifted,
                                    std::ptr::null(),
                                )?;
                                suffix_range.SetText(cookie, TF_ST_CORRECTION, &subtext)?;

                                let display_attribute =
                                    display_attribute_atom.get(&GUID_DISPLAY_ATTRIBUTE);
                                if let Some(display_attribute) = display_attribute {
                                    let pvar = VARIANT::from(*display_attribute as i32);
                                    let prop = context.GetProperty(&GUID_PROP_ATTRIBUTE)?;
                                    prop.SetValue(cookie, &suffix_range, &pvar)?;
                                }

                                suffix_range.Collapse(cookie, TF_ANCHOR_END)?;
                                let selection = TF_SELECTION {
                                    range: ManuallyDrop::new(Some(suffix_range)),
                                    style: TF_SELECTIONSTYLE {
                                        ase: TF_AE_NONE,
                                        fInterimChar: false.into(),
                                    },
                                };

                                context.SetSelection(cookie, &[selection])?;
                                Ok(())
                            },
                            || {
                                // Keep the non-idempotent boundary change last. If any preparation
                                // fails, replaying the deferred action must not shift twice.
                                // Reacquire the dynamic range after SetText so anchor gravity cannot
                                // move a previously cloned boundary to a host-dependent position.
                                let new_start_range = composition.GetRange()?;
                                let mut shifted = 0;
                                new_start_range.Collapse(cookie, TF_ANCHOR_START)?;
                                new_start_range.ShiftStart(
                                    cookie,
                                    text_len,
                                    &mut shifted,
                                    std::ptr::null(),
                                )?;
                                composition.ShiftStart(cookie, &new_start_range)?;
                                Ok(())
                            },
                        )
                    }
                }),
            );
            if let Ok(mut text_service) = self.borrow_mut() {
                text_service.surrounding_text_context_state.invalidate();
            }
            result?;
        } else {
            tracing::warn!("Composition is not started");
        }

        Ok(())
    }

    pub(crate) fn caret_window_position(&self) -> Result<Option<WindowPosition>> {
        let (tid, context) = {
            let text_service = self.borrow()?;
            (text_service.tid, text_service.context::<ITfContext>()?)
        };
        match read_edit_session(
            tid,
            context.clone(),
            Rc::new(move |cookie| caret_window_position_for_cookie(&context, cookie)),
        ) {
            Ok(position) => Ok(position),
            Err(error) => {
                tracing::warn!("Failed to obtain caret window position: {error:?}");
                Ok(None)
            }
        }
    }

    pub(crate) fn request_caret_window_position_async(
        &self,
        on_complete: Rc<dyn Fn(Option<WindowPosition>)>,
        on_terminal: Rc<dyn Fn()>,
    ) -> Result<()> {
        let (tid, context) = {
            let text_service = self.borrow()?;
            (text_service.tid, text_service.context::<ITfContext>()?)
        };
        let position = Rc::new(Cell::new(None));
        let callback_succeeded = Rc::new(Cell::new(false));
        let request_accepted = Rc::new(Cell::new(false));
        let cancel_before_request_result = Rc::new(Cell::new(false));
        let callback = Rc::new({
            let context = context.clone();
            let position = position.clone();
            let callback_succeeded = callback_succeeded.clone();
            move |cookie| {
                // Position is optional UI metadata. A host that cannot expose its caret must not
                // cause the requested input-mode change itself to be dropped.
                position.set(caret_position_or_none(caret_window_position_for_cookie(
                    &context, cookie,
                )));
                callback_succeeded.set(true);
                Ok(())
            }
        });
        let completion = Rc::new({
            let request_accepted = request_accepted.clone();
            let cancel_before_request_result = cancel_before_request_result.clone();
            let on_terminal = on_terminal.clone();
            move || {
                cancel_before_request_result.set(complete_async_position_request(
                    callback_succeeded.get(),
                    request_accepted.get(),
                    position.get(),
                    on_complete.as_ref(),
                    on_terminal.as_ref(),
                ));
            }
        });
        let result = request_async_read_edit_session(tid, context, callback, completion);
        if result.is_ok() {
            request_accepted.set(true);
            if cancel_before_request_result.replace(false) {
                on_terminal();
            }
        }
        result
    }

    fn candidate_window_position_with_mode(
        &self,
        mode: CandidateWindowPositionMode,
    ) -> Result<Option<WindowPosition>> {
        let trace_request_id = current_input_trace_request_id();
        let total_start = trace_request_id.map(|_| Instant::now());
        {
            let mut text_service = match self.borrow_mut() {
                Ok(text_service) => text_service,
                Err(error) => {
                    tracing::warn!(
                        "Skip candidate_window_position due to borrow conflict: {error:?}"
                    );
                    if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
                        Self::log_candidate_window_position_performance(
                            request_id,
                            "total",
                            total_start,
                            format!("status=skipped;reason=borrow_conflict;error={error:?}"),
                        );
                    }
                    return Ok(None);
                }
            };

            let now = Instant::now();
            if matches!(mode, CandidateWindowPositionMode::Throttled)
                && text_service
                    .candidate_window_position_state
                    .should_throttle(now)
            {
                tracing::debug!("Skip throttled candidate_window_position call");
                if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
                    Self::log_candidate_window_position_performance(
                        request_id,
                        "total",
                        total_start,
                        "status=skipped;reason=throttled".to_string(),
                    );
                }
                return Ok(None);
            }

            if !text_service.update_pos_state.try_begin_update(now) {
                tracing::debug!("Skip re-entrant candidate_window_position call");
                if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
                    Self::log_candidate_window_position_performance(
                        request_id,
                        "total",
                        total_start,
                        "status=skipped;reason=reentrant".to_string(),
                    );
                }
                return Ok(None);
            }
            text_service
                .candidate_window_position_state
                .mark_attempt(now);
        }

        let result: Result<Option<WindowPosition>> = (|| {
            let (tid, context, tip_composition) = {
                let text_service = self.borrow()?;
                let composition = text_service.borrow_composition()?;
                (
                    text_service.tid,
                    text_service.context::<ITfContext>()?,
                    composition.tip_composition.clone(),
                )
            };

            if let Some(tip_composition) = tip_composition {
                let position = read_edit_session(
                    tid,
                    context.clone(),
                    Rc::new({
                        let context = context.clone();

                        move |cookie| unsafe {
                            let view = context.GetActiveView()?;
                            let range = tip_composition.GetRange()?;

                            let mut rect = RECT::default();
                            let mut clipped = false.into();
                            view.GetTextExt(cookie, &range, &mut rect, &mut clipped)?;

                            Ok(WindowPosition {
                                top: rect.top,
                                left: rect.left,
                                bottom: rect.bottom,
                                right: rect.right,
                            })
                        }
                    }),
                )?;
                Ok(Some(position))
            } else {
                Ok(None)
            }
        })();

        match self.borrow_mut() {
            Ok(mut text_service) => {
                text_service.update_pos_state.finish_update(Instant::now());
            }
            Err(error) => {
                tracing::warn!("Failed to reset update_pos guard: {error:?}");
            }
        }

        if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
            let details = match &result {
                Ok(position) => format!("status=success;position_present={}", position.is_some()),
                Err(error) => format!("status=error;error={error:?}"),
            };
            Self::log_candidate_window_position_performance(
                request_id,
                "total",
                total_start,
                details,
            );
        }

        match result {
            Ok(position) => Ok(position),
            Err(error) => {
                tracing::warn!("Failed to obtain composition window position: {error:?}");
                Ok(None)
            }
        }
    }

    #[tracing::instrument]
    pub fn candidate_window_position(&self) -> Result<Option<WindowPosition>> {
        self.candidate_window_position_with_mode(CandidateWindowPositionMode::Force)
    }

    pub(crate) fn candidate_window_position_for_update(&self) -> Result<Option<WindowPosition>> {
        self.candidate_window_position_with_mode(CandidateWindowPositionMode::Throttled)
    }

    fn finish_update_pos(&self) {
        match self.borrow_mut() {
            Ok(mut text_service) => {
                text_service.update_pos_state.finish_update(Instant::now());
            }
            Err(error) => {
                tracing::warn!("Failed to reset update_pos guard: {error:?}");
            }
        }
    }

    fn is_current_update_pos_request(
        &self,
        generation: u64,
        context: &ITfContext,
        tip_composition: &ITfComposition,
    ) -> bool {
        let Ok(text_service) = self.borrow() else {
            return false;
        };
        if text_service.update_pos_generation != generation {
            return false;
        }
        let Some(current_context) = text_service.context.as_ref() else {
            return false;
        };
        if !has_same_com_identity(current_context, context) {
            return false;
        }
        text_service
            .borrow_composition()
            .ok()
            .and_then(|composition| composition.tip_composition.clone())
            .is_some_and(|current| has_same_com_identity(&current, tip_composition))
    }

    pub(crate) fn request_update_pos_async(
        &self,
        layout_context: Option<&ITfContext>,
    ) -> Result<()> {
        let (tid, context, tip_composition, this, generation) = {
            let mut text_service = self.borrow_mut()?;
            let tip_composition = text_service.borrow_composition()?.tip_composition.clone();
            let Some(tip_composition) = tip_composition else {
                return Ok(());
            };
            let tid = text_service.tid;
            let context = text_service.context::<ITfContext>()?;
            let this = text_service.this::<ITfTextInputProcessor>()?;
            if layout_context
                .is_some_and(|layout_context| !has_same_com_identity(&context, layout_context))
            {
                tracing::debug!("Skip layout update for a stale TSF context");
                return Ok(());
            }

            let now = Instant::now();
            if text_service
                .candidate_window_position_state
                .should_throttle(now)
            {
                tracing::debug!("Skip throttled asynchronous candidate position update");
                return Ok(());
            }
            if !text_service.update_pos_state.try_begin_update(now) {
                tracing::debug!("Skip re-entrant asynchronous candidate position update");
                return Ok(());
            }
            text_service
                .candidate_window_position_state
                .mark_attempt(now);
            text_service.update_pos_generation = text_service.update_pos_generation.wrapping_add(1);
            let generation = text_service.update_pos_generation;

            (tid, context, tip_composition, this, generation)
        };

        let callback = Rc::new({
            let context = context.clone();
            let tip_composition = tip_composition.clone();
            let this = this.clone();

            move |cookie| {
                let factory = unsafe { this.as_impl() };
                if !factory.is_current_update_pos_request(generation, &context, &tip_composition) {
                    tracing::debug!("Skip stale asynchronous candidate position callback");
                    return Ok(());
                }

                let result: Result<()> = (|| unsafe {
                    let view = context.GetActiveView()?;
                    let range = tip_composition.GetRange()?;

                    let mut rect = RECT::default();
                    let mut clipped = false.into();
                    view.GetTextExt(cookie, &range, &mut rect, &mut clipped)?;

                    if let Some(mut ipc_service) = IMEState::ipc_service()? {
                        let position = WindowPosition {
                            top: rect.top,
                            left: rect.left,
                            bottom: rect.bottom,
                            right: rect.right,
                        };
                        if !factory.is_current_update_pos_request(
                            generation,
                            &context,
                            &tip_composition,
                        ) {
                            return Ok(());
                        }
                        factory.remember_candidate_window_metadata(None, Some(position), None)?;
                        let scope = factory.candidate_window_request_scope()?;
                        let delivery = ipc_service.update_candidate_window_scoped(
                            CandidateWindowUpdate {
                                position: Some(position),
                                ..Default::default()
                            },
                            CandidateWindowUpdateKind::Unconditional,
                            || factory.candidate_window_request_is_current(scope),
                            || None,
                        )?;
                        if factory.candidate_window_request_is_current(scope) {
                            factory.remember_candidate_window_visibility_if_sent(delivery, None);
                        }
                        IMEState::set_ipc_service(ipc_service)?;
                    }
                    Ok(())
                })();
                result
            }
        });

        let completion = Rc::new({
            let this = this.clone();
            move || {
                let factory = unsafe { this.as_impl() };
                factory.finish_update_pos();
            }
        });

        request_async_read_edit_session(tid, context, callback, completion)
    }

    #[tracing::instrument]
    pub fn update_pos(&self) -> Result<()> {
        let scope = self.candidate_window_request_scope()?;
        if let Some(position) = self.candidate_window_position_for_update()? {
            if !self.candidate_window_request_is_current(scope) {
                return Ok(());
            }
            if let Some(mut ipc_service) = IMEState::ipc_service()? {
                self.remember_candidate_window_metadata(None, Some(position), None)?;
                let delivery = ipc_service.update_candidate_window_scoped(
                    CandidateWindowUpdate {
                        position: Some(position),
                        ..Default::default()
                    },
                    CandidateWindowUpdateKind::Unconditional,
                    || self.candidate_window_request_is_current(scope),
                    || None,
                )?;
                if self.candidate_window_request_is_current(scope) {
                    self.remember_candidate_window_visibility_if_sent(delivery, None);
                }
                IMEState::set_ipc_service(ipc_service)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        caret_position_or_none, collect_range_text, collect_range_text_prefix,
        commit_shift_start_after_prepare, complete_async_edit_session_request,
        complete_async_position_request, complete_sync_edit_session, decode_selected_text,
        is_non_destructive_edit_session_error, prepare_set_text, should_apply_display_attribute,
        should_clear_display_attribute, should_restore_detached_composition, AsyncEditSession,
        CloseCompositionProgress, EditSessionFailure, SelectedText,
        MAX_RECONVERSION_UTF16_CODE_UNITS,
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
            decode_selected_text(&vec![b'a' as u16; MAX_RECONVERSION_UTF16_CODE_UNITS + 1])
                .unwrap(),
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
}
