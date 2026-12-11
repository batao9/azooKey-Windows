use super::{
    read_edit_session, request_async_write_edit_session,
    selection::{
        has_nonempty_selection_for_cookie, prepare_set_text, read_all_range_text,
        read_range_text_prefix, reconversion_text_for_cookie, selected_text_for_cookie,
        should_apply_display_attribute, should_clear_display_attribute,
        MAX_RECONVERSION_UTF16_CODE_UNITS,
    },
    write_edit_session, EditSessionFailure, SelectedText,
};
use crate::{
    extension::{utf16_code_unit_len, StringExt as _},
    globals::GUID_DISPLAY_ATTRIBUTE,
    tsf::{factory::TextServiceFactory, has_same_com_identity},
};
use anyhow::Result;
use std::{cell::Cell, mem::ManuallyDrop, rc::Rc};
use windows::{
    core::{Interface, VARIANT},
    Win32::UI::TextServices::{
        ITfComposition, ITfCompositionSink, ITfContext, ITfContextComposition,
        ITfInsertAtSelection, ITfRange, GUID_PROP_ATTRIBUTE, TF_AE_NONE, TF_ANCHOR_END,
        TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_IAS_QUERYONLY, TF_SELECTION, TF_SELECTIONSTYLE,
        TF_ST_CORRECTION,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CloseCompositionProgress {
    #[default]
    NotStarted,
    TextMutated,
    Ended,
}

pub(super) fn should_restore_detached_composition(
    error: &anyhow::Error,
    progress: CloseCompositionProgress,
) -> bool {
    progress != CloseCompositionProgress::Ended
        && !matches!(
            error.downcast_ref::<EditSessionFailure>(),
            Some(EditSessionFailure::UnexpectedAsync)
        )
}

pub(super) fn commit_shift_start_after_prepare(
    prepare_suffix: impl FnOnce() -> Result<()>,
    shift_composition_start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    prepare_suffix()?;
    shift_composition_start()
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
}
