use super::{read_edit_session, request_async_read_edit_session};
use crate::{
    engine::{
        ipc_service::current_input_trace_request_id,
        state::IMEState,
        window_state::{CandidateWindowUpdate, CandidateWindowUpdateKind},
    },
    tsf::{factory::TextServiceFactory, has_same_com_identity},
};
use anyhow::Result;
use shared::proto::WindowPosition;
use std::{cell::Cell, rc::Rc, time::Instant};
use windows::{
    core::AsImpl as _,
    Win32::{
        Foundation::RECT,
        UI::TextServices::{
            ITfComposition, ITfContext, ITfRange, ITfTextInputProcessor, TF_ANCHOR_END,
            TF_SELECTION,
        },
    },
};

#[derive(Clone, Copy)]
enum CandidateWindowPositionMode {
    Force,
    Throttled,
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

pub(super) fn complete_async_position_request(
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

pub(super) fn caret_position_or_none(
    result: Result<Option<WindowPosition>>,
) -> Option<WindowPosition> {
    match result {
        Ok(position) => position,
        Err(error) => {
            tracing::warn!("Failed to obtain caret window position: {error:?}");
            None
        }
    }
}

impl TextServiceFactory {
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
