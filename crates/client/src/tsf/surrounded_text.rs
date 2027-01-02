// reference to the original code:
// https://github.com/google/mozc/blob/master/src/win32/tip/tip_surrounding_text.cc

use std::{
    mem::ManuallyDrop,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use windows::{
    core::{IUnknown, Interface},
    Win32::{
        System::Com::CoTaskMemFree,
        UI::TextServices::{
            IEnumTfPropertyValue, ITfCompartmentMgr, ITfContext, ITfDocumentMgr, ITfInputScope,
            ITfRange, GUID_COMPARTMENT_TRANSITORYEXTENSION_PARENT, GUID_PROP_INPUTSCOPE,
            TF_ANCHOR_END, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_HALTCOND, TF_HF_OBJECT,
            TF_PROPERTYVAL, TF_SELECTION, TS_SS_TRANSITORY,
        },
    },
};

use crate::{
    engine::{
        ipc_service::{current_input_trace_request_id, IPCService},
        state::{keyboard_disabled_from_context, IMEState},
    },
    extension::utf16_code_unit_len,
};

use super::{edit_session::read_edit_session, factory::TextServiceFactory, has_same_com_identity};

fn input_scope_allows_text(value: &windows::core::VARIANT) -> Result<bool> {
    if value.is_empty() {
        return Ok(true);
    }
    let input_scope = IUnknown::try_from(value)?.cast::<ITfInputScope>()?;
    let mut scopes_ptr = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        let result = input_scope.GetInputScopes(&mut scopes_ptr, &mut count);
        let allowed = result.map(|()| {
            count == 0
                || (!scopes_ptr.is_null()
                    && !std::slice::from_raw_parts(scopes_ptr, count as usize)
                        .iter()
                        .copied()
                        .any(TextServiceFactory::is_sensitive_input_scope))
        });
        CoTaskMemFree(Some(scopes_ptr.cast()));
        Ok(allowed?)
    }
}

fn tracked_input_scope_allows_text(value: &windows::core::VARIANT) -> Result<bool> {
    let values = IUnknown::try_from(value)?.cast::<IEnumTfPropertyValue>()?;
    let mut items = [TF_PROPERTYVAL::default()];
    let mut fetched = 0;
    let result = unsafe { values.Next(&mut items, &mut fetched) };
    // TF_PROPERTYVAL does not release its ManuallyDrop VARIANT.
    let value = unsafe { ManuallyDrop::take(&mut items[0].varValue) };
    result?;
    anyhow::ensure!(
        fetched == 1 && items[0].guidId == GUID_PROP_INPUTSCOPE,
        "Missing tracked input-scope property"
    );
    input_scope_allows_text(&value)
}

// An absent/unsupported enumeration must not certify an unchecked text range.
fn scope_ranges_allow_text(mut next: impl FnMut() -> Result<Option<bool>>) -> Result<bool> {
    let mut checked = false;
    while let Some(allowed) = next()? {
        if !allowed {
            return Ok(false);
        }
        checked = true;
    }
    Ok(checked)
}

fn preview_end_shift(preview: &str) -> anyhow::Result<i32> {
    Ok(-utf16_code_unit_len(preview)?)
}

fn com_identity<I: Interface>(interface: &I) -> Result<usize> {
    Ok(interface.cast::<IUnknown>()?.as_raw() as usize)
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct SurroundingText {
    pub left: String,
    pub right: String,
    pub permitted: bool,
}

#[derive(Debug)]
pub(crate) struct SupersededContext;
impl std::fmt::Display for SupersededContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("surrounding-text request superseded")
    }
}
impl std::error::Error for SupersededContext {}

// Both ranges are bounded before any document read. `excluded` is the whole
// composition/selection, not just the currently selected clause or caret.
pub(crate) fn read_surrounding_ranges(
    cookie: u32,
    excluded: &ITfRange,
    read_right: bool,
    allows: impl Fn(&ITfRange) -> Result<bool>,
) -> Result<SurroundingText> {
    unsafe {
        let halt = TF_HALTCOND {
            pHaltRange: ManuallyDrop::new(None),
            aHaltPos: TF_ANCHOR_START,
            dwFlags: TF_HF_OBJECT,
        };
        let left = excluded.Clone()?;
        left.Collapse(cookie, TF_ANCHOR_START)?;
        let mut shifted = 0;
        left.ShiftStart(cookie, -64, &mut shifted, &halt)?;
        let right = excluded.Clone()?;
        right.Collapse(cookie, TF_ANCHOR_END)?;
        if read_right {
            right.ShiftEnd(cookie, 64, &mut shifted, &halt)?;
        }
        // Check both sides before reading either; failure clears the pair.
        for range in [&left, &right] {
            if !range.IsEmpty(cookie)?.as_bool() && !allows(range)? {
                return Ok(SurroundingText::default());
            }
        }
        fn read(cookie: u32, range: &ITfRange) -> Result<String> {
            let mut units = [0u16; 64];
            let mut length = 0;
            unsafe {
                range.GetText(cookie, 0, &mut units, &mut length)?;
            }
            // A bounded TSF range may cut a surrogate pair. Drop incomplete
            // edge units rather than injecting replacement characters.
            let mut units = &units[..length as usize];
            if units
                .first()
                .is_some_and(|unit| (0xDC00..=0xDFFF).contains(unit))
            {
                units = &units[1..];
            }
            if units
                .last()
                .is_some_and(|unit| (0xD800..=0xDBFF).contains(unit))
            {
                units = &units[..units.len() - 1];
            }
            Ok(String::from_utf16(units)?)
        }
        Ok(SurroundingText {
            left: read(cookie, &left)?,
            right: if read_right {
                read(cookie, &right)?
            } else {
                String::new()
            },
            permitted: true,
        })
    }
}

impl TextServiceFactory {
    fn log_update_context_performance(
        request_id: u64,
        stage: &str,
        start: Instant,
        details: impl Into<String>,
    ) {
        if let Ok(Some(ipc_service)) = IMEState::ipc_service() {
            ipc_service.log_client_performance(
                request_id,
                "update_context",
                stage,
                start.elapsed(),
                details.into(),
            );
        }
    }

    fn to_parent_document_if_exists(
        &self,
        document_manager: Option<ITfDocumentMgr>,
    ) -> Result<ITfDocumentMgr> {
        let document_manager = match document_manager {
            Some(doc_mgr) => doc_mgr,
            None => return Err(anyhow::anyhow!("Document manager is null")),
        };

        unsafe {
            // Get top context
            let context = match document_manager.GetTop() {
                Ok(ctx) => ctx,
                Err(_) => return Ok(document_manager),
            };

            // Get status
            let status = match context.GetStatus() {
                Ok(s) => s,
                Err(_) => return Ok(document_manager),
            };

            // Check if context is transitory
            if (status.dwStaticFlags & TS_SS_TRANSITORY) != TS_SS_TRANSITORY {
                return Ok(document_manager);
            }

            // Get compartment manager
            let compartment_mgr = match document_manager.cast::<ITfCompartmentMgr>() {
                Ok(mgr) => mgr,
                Err(_) => return Ok(document_manager),
            };

            // Get compartment
            let compartment = match compartment_mgr
                .GetCompartment(&GUID_COMPARTMENT_TRANSITORYEXTENSION_PARENT)
            {
                Ok(comp) => comp,
                Err(_) => return Ok(document_manager),
            };

            // Get value
            let variant = match compartment.GetValue() {
                Ok(var) => var,
                Err(_) => return Ok(document_manager),
            };

            // Use a cloned IUnknown from VARIANT to avoid invalid reference-count handling.
            // If this is not VT_UNKNOWN (or null), treat it as "parent not available".
            let variant_unk = match IUnknown::try_from(&variant) {
                Ok(unk) => unk,
                Err(_) => return Ok(document_manager),
            };

            match variant_unk.cast::<ITfDocumentMgr>() {
                Ok(parent_doc_mgr) => Ok(parent_doc_mgr),
                Err(_) => Ok(document_manager),
            }
        }
    }

    fn to_parent_context_if_exists(&self, context: Option<ITfContext>) -> Result<ITfContext> {
        let context = match context {
            Some(ctx) => ctx,
            None => return Err(anyhow::anyhow!("Context is null")),
        };

        unsafe {
            // Get document manager
            let document_mgr = match context.GetDocumentMgr() {
                Ok(doc_mgr) => doc_mgr,
                Err(_) => return Ok(context),
            };

            // Get parent document
            let parent_doc_mgr = self.to_parent_document_if_exists(Some(document_mgr))?;

            // Get top context from parent document
            let parent_context = match parent_doc_mgr.GetTop() {
                Ok(ctx) => ctx,
                Err(_) => return Ok(context),
            };

            Ok(parent_context)
        }
    }

    pub(crate) fn can_reuse_active_composition_context(&self, ipc_service: &IPCService) -> bool {
        let reusable = (|| -> Result<bool> {
            let text_service = self.borrow()?;
            let source_context = text_service.context::<ITfContext>()?;
            let Some(composition) = text_service.borrow_composition()?.tip_composition.clone()
            else {
                return Ok(false);
            };
            let source_context_raw = com_identity(&source_context)?;
            let tip_composition_raw = com_identity(&composition)?;
            Ok(text_service
                .surrounding_text_context_state
                .can_reuse_for_active_composition(
                    ipc_service.context_cache_key(),
                    source_context_raw,
                    tip_composition_raw,
                ))
        })()
        .unwrap_or(false);

        if reusable {
            if let Some(request_id) = current_input_trace_request_id() {
                ipc_service.log_client_performance(
                    request_id,
                    "update_context",
                    "edit_session",
                    Duration::ZERO,
                    "status=skipped;reason=cached_active_composition".to_string(),
                );
            }
        }

        reusable
    }

    pub(crate) fn context_input_scope_allows_text(
        context: &ITfContext,
        cookie: u32,
        range: &ITfRange,
    ) -> Result<bool> {
        if keyboard_disabled_from_context(context) {
            return Ok(false);
        }
        unsafe {
            input_scope_allows_text(
                &context
                    .GetAppProperty(&GUID_PROP_INPUTSCOPE)?
                    .GetValue(cookie, range)?,
            )
        }
    }

    pub(crate) fn context_range_allows_text(
        context: &ITfContext,
        cookie: u32,
        range: &ITfRange,
    ) -> Result<bool> {
        unsafe {
            if !has_same_com_identity(context, &range.GetContext()?)
                || keyboard_disabled_from_context(context)
            {
                return Ok(false);
            }
            let property = context.TrackProperties(&[], &[&GUID_PROP_INPUTSCOPE])?;
            let mut ranges = None;
            property.EnumRanges(cookie, &mut ranges, range)?;
            let ranges = ranges.context("Missing input-scope ranges")?;
            let unchecked = range.Clone()?;
            scope_ranges_allow_text(|| {
                let mut items = [None];
                let mut fetched = 0;
                ranges.Next(&mut items, &mut fetched)?;
                if fetched == 0 {
                    // Reject missing spans, including an entirely absent property.
                    anyhow::ensure!(
                        unchecked.CompareStart(cookie, range, TF_ANCHOR_END)? == 0,
                        "Incomplete input-scope coverage"
                    );
                    return Ok(None);
                }
                let item = items[0].as_ref().context("Missing input-scope range")?;
                // Require contiguous, nonempty spans within the requested range.
                anyhow::ensure!(
                    fetched == 1
                        && item.CompareStart(cookie, &unchecked, TF_ANCHOR_START)? == 0
                        && item.CompareEnd(cookie, &unchecked, TF_ANCHOR_START)? > 0
                        && item.CompareEnd(cookie, range, TF_ANCHOR_END)? <= 0,
                    "Invalid input-scope coverage"
                );
                let allowed = tracked_input_scope_allows_text(&property.GetValue(cookie, item)?)?;
                unchecked.ShiftStartToRange(cookie, item, TF_ANCHOR_END)?;
                Ok(Some(allowed))
            })
        }
    }

    pub fn update_context(&self, preview: &str) -> Result<Option<String>> {
        self.update_context_with_scope_check(preview, None)
    }

    pub(crate) fn update_context_for_preview_continuation(
        &self,
        current_display: &str,
        committed: &str,
    ) -> Result<Option<String>> {
        self.update_context_with_scope_check(current_display, Some(committed))
    }

    fn update_context_with_scope_check(
        &self,
        preview: &str,
        committed: Option<&str>,
    ) -> Result<Option<String>> {
        let trace_request_id = current_input_trace_request_id();
        let total_start = trace_request_id.map(|_| Instant::now());
        let result: Result<Option<String>> = (|| unsafe {
            let (tid, source_context, composition, generation) = {
                let text_service = self.borrow()?;
                let context = text_service.context::<ITfContext>()?;
                let composition = text_service.borrow_composition()?.tip_composition.clone();
                (
                    text_service.tid,
                    context,
                    composition,
                    text_service.surrounding_text_context_state.generation,
                )
            };
            let source_context_raw = com_identity(&source_context)?;
            let tip_composition_raw = composition.as_ref().map(com_identity).transpose()?;

            if committed.is_none() {
                if let Some(tip_composition_raw) = tip_composition_raw {
                    if let Some(ipc_service) = IMEState::ipc_service()? {
                        let cached = {
                            let text_service = self.borrow()?;
                            text_service
                                .surrounding_text_context_state
                                .can_reuse_for_active_composition(
                                    ipc_service.context_cache_key(),
                                    source_context_raw,
                                    tip_composition_raw,
                                )
                                .then(|| {
                                    text_service
                                        .surrounding_text_context_state
                                        .cached_context()
                                        .to_owned()
                                })
                        };
                        if let Some(cached_context) = cached {
                            if let Some(request_id) = trace_request_id {
                                Self::log_update_context_performance(
                                    request_id,
                                    "edit_session",
                                    Instant::now(),
                                    format!(
                                        "status=skipped;reason=cached_active_composition;preview_len={}",
                                        preview.chars().count()
                                    ),
                                );
                            }
                            return Ok(Some(cached_context));
                        }
                    }
                }
            }

            let parent_context = self.to_parent_context_if_exists(Some(source_context.clone()))?;

            let edit_session_start = trace_request_id.map(|_| Instant::now());
            let preview_end_shift = preview_end_shift(preview)?;
            let read_result = read_edit_session::<SurroundingText>(
                tid,
                parent_context.clone(),
                Rc::new({
                    move |cookie| {
                        // 2. Get the selection from the parent context.
                        let mut pselection: [TF_SELECTION; 1] = [TF_SELECTION::default()];
                        let mut pfetched = 0;
                        parent_context.GetSelection(
                            cookie,
                            TF_DEFAULT_SELECTION,
                            &mut pselection,
                            &mut pfetched,
                        )?;

                        if pfetched == 0 {
                            anyhow::bail!("Missing context selection");
                        }

                        let range = match pselection[0].range.as_ref() {
                            Some(range) => range.Clone()?,
                            None => anyhow::bail!("Missing context selection range"),
                        };
                        if !Self::context_input_scope_allows_text(&parent_context, cookie, &range)?
                        {
                            return Ok(SurroundingText::default());
                        }
                        let excluded = if let Some(composition) = composition.as_ref() {
                            let composition_range = composition.GetRange()?;
                            if composition_range.GetContext()?.cast::<IUnknown>()?.as_raw()
                                == parent_context.cast::<IUnknown>()?.as_raw()
                            {
                                composition_range
                            } else {
                                // A transitory context's parent has its own caret.
                                let mut shifted = 0;
                                range.ShiftStart(
                                    cookie,
                                    preview_end_shift,
                                    &mut shifted,
                                    std::ptr::null(),
                                )?;
                                anyhow::ensure!(
                                    shifted == preview_end_shift,
                                    "Incomplete parent composition range"
                                );
                                range
                            }
                        } else {
                            range
                        };
                        read_surrounding_ranges(cookie, &excluded, true, |span| {
                            Self::context_range_allows_text(&parent_context, cookie, span)
                        })
                    }
                }),
            );
            // No deferred read may repopulate a newer focus/composition.
            {
                let current = self.borrow()?;
                if !(current.surrounding_text_context_state.generation == generation
                    && current
                        .context::<ITfContext>()?
                        .cast::<IUnknown>()?
                        .as_raw()
                        == source_context.cast::<IUnknown>()?.as_raw())
                {
                    return Err(SupersededContext.into());
                }
            }
            let read_succeeded = read_result.is_ok();
            let mut surrounding = read_result.unwrap_or_default();
            let mut preceding_text = std::mem::take(&mut surrounding.left);
            if let (Some(request_id), Some(edit_session_start)) =
                (trace_request_id, edit_session_start)
            {
                Self::log_update_context_performance(
                    request_id,
                    "edit_session",
                    edit_session_start,
                    format!(
                        "status=success;preview_len={};preceding_text_present=true",
                        preview.chars().count()
                    ),
                );
            }

            if let Some(committed) = committed.filter(|_| surrounding.permitted) {
                preceding_text.push_str(committed);
            }

            let Some(mut ipc_service) = IMEState::ipc_service()? else {
                return Ok(Some(preceding_text));
            };

            let connection_id = ipc_service.connection_id();
            // Speculative pre-commit continuation reads (`committed.is_some()`) run before
            // the TSF shift commits; never arm active-composition reuse until a post-commit
            // read observes the committed document directly.
            let active_composition_scope = (read_succeeded && committed.is_none())
                .then(|| tip_composition_raw.map(|comp_raw| (source_context_raw, comp_raw)))
                .flatten();
            let should_set_context = {
                let mut text_service = self.borrow_mut()?;
                let should_send = text_service.surrounding_text_context_state.should_send(
                    ipc_service.context_cache_key(),
                    &preceding_text,
                    &surrounding.right,
                );
                if !should_send {
                    text_service
                        .surrounding_text_context_state
                        .remember_active_composition_scope(
                            ipc_service.context_cache_key(),
                            active_composition_scope,
                        );
                }
                should_send
            };
            if !should_set_context {
                if let Some(request_id) = trace_request_id {
                    Self::log_update_context_performance(
                        request_id,
                        "set_context",
                        Instant::now(),
                        format!(
                            "status=skipped;reason=unchanged;preview_len={};context_len={};connection_id={connection_id}",
                            preview.chars().count(),
                            preceding_text.chars().count()
                        ),
                    );
                }
                return Ok(Some(preceding_text));
            }

            ipc_service.set_context(preceding_text.clone(), surrounding.right.clone())?;
            {
                let mut text_service = self.borrow_mut()?;
                if text_service.surrounding_text_context_state.generation != generation {
                    return Err(SupersededContext.into());
                }
                text_service
                    .surrounding_text_context_state
                    .remember_active_composition_read(
                        ipc_service.context_cache_key(),
                        active_composition_scope,
                        &preceding_text,
                        &surrounding.right,
                    );
            }
            IMEState::set_ipc_service(ipc_service)?;

            Ok(Some(preceding_text))
        })();

        if let (Some(request_id), Some(total_start)) = (trace_request_id, total_start) {
            let details = match &result {
                Ok(_) => format!("status=success;preview_len={}", preview.chars().count()),
                Err(error) => format!(
                    "status=error;preview_len={};error={error:?}",
                    preview.chars().count()
                ),
            };
            Self::log_update_context_performance(request_id, "total", total_start, details);
        }

        if let Err(error) = &result {
            tracing::warn!("Failed to update surrounded text context: {error:?}");
        }

        // Read errors are already converted to an explicit empty pair. RPC or
        // stale-generation failures must abort this action, not use old context.
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{
        input_scope_allows_text, preview_end_shift, scope_ranges_allow_text,
        tracked_input_scope_allows_text,
    };
    use std::mem::ManuallyDrop;
    use windows::{
        core::{implement, IUnknown, Interface as _, BSTR, GUID, VARIANT},
        Win32::{
            Foundation::{E_FAIL, E_NOTIMPL},
            System::Com::CoTaskMemAlloc,
            UI::TextServices::{
                IEnumTfPropertyValue, IEnumTfPropertyValue_Impl, ITfInputScope, ITfInputScope_Impl,
                InputScope, GUID_PROP_INPUTSCOPE, IS_ALPHANUMERIC_PIN, IS_ALPHANUMERIC_PIN_SET,
                IS_DEFAULT, IS_NUMERIC_PASSWORD, IS_NUMERIC_PIN, IS_PASSWORD, IS_PRIVATE,
                TF_PROPERTYVAL,
            },
        },
    };

    #[implement(ITfInputScope)]
    struct TestInputScope {
        scopes: Vec<InputScope>,
        fail: bool,
    }

    impl ITfInputScope_Impl for TestInputScope_Impl {
        fn GetInputScopes(
            &self,
            output: *mut *mut InputScope,
            count: *mut u32,
        ) -> windows::core::Result<()> {
            if self.fail {
                return Err(E_FAIL.into());
            }
            unsafe {
                *count = self.scopes.len() as u32;
                *output = CoTaskMemAlloc(std::mem::size_of_val(self.scopes.as_slice())).cast();
                assert!(!output.read().is_null());
                std::ptr::copy_nonoverlapping(self.scopes.as_ptr(), *output, self.scopes.len());
            }
            Ok(())
        }
        fn GetPhrase(&self, _: *mut *mut BSTR, _: *mut u32) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetRegularExpression(&self) -> windows::core::Result<BSTR> {
            Err(E_NOTIMPL.into())
        }
        fn GetSRGS(&self) -> windows::core::Result<BSTR> {
            Err(E_NOTIMPL.into())
        }
        fn GetXML(&self) -> windows::core::Result<BSTR> {
            Err(E_NOTIMPL.into())
        }
    }

    #[implement(IEnumTfPropertyValue)]
    struct TestTrackedScope {
        value: VARIANT,
        guid: GUID,
        fetched: u32,
        fail: bool,
    }

    impl IEnumTfPropertyValue_Impl for TestTrackedScope_Impl {
        fn Clone(&self) -> windows::core::Result<IEnumTfPropertyValue> {
            Err(E_NOTIMPL.into())
        }
        fn Next(
            &self,
            count: u32,
            output: *mut TF_PROPERTYVAL,
            fetched: *mut u32,
        ) -> windows::core::Result<()> {
            assert_eq!(count, 1);
            unsafe {
                *fetched = self.fetched;
                (*output).guidId = self.guid;
                (*output).varValue = ManuallyDrop::new(self.value.clone());
            }
            if self.fail {
                Err(E_FAIL.into())
            } else {
                Ok(())
            }
        }
        fn Reset(&self) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Skip(&self, _: u32) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
    }

    #[test]
    fn utf16_tsf_boundary_surrounded_text_excludes_preview_by_code_units() {
        assert_eq!(preview_end_shift("😀かな").unwrap(), -4);
        assert_eq!(preview_end_shift("か😀な").unwrap(), -4);
        assert_eq!(preview_end_shift("かな𠮷").unwrap(), -4);
    }

    #[test]
    fn tracked_scope_requires_matching_readable_property_and_blocks_sensitive_values() {
        assert!(!tracked_input_scope_allows_text(&VARIANT::default()).unwrap_or(false));
        for (guid, fetched, fail, allowed) in [
            (GUID_PROP_INPUTSCOPE, 1, false, true),
            (GUID::zeroed(), 1, false, false),
            (GUID_PROP_INPUTSCOPE, 0, false, false),
            (GUID_PROP_INPUTSCOPE, 1, true, false),
        ] {
            let tracker: IEnumTfPropertyValue = TestTrackedScope {
                value: VARIANT::default(),
                guid,
                fetched,
                fail,
            }
            .into();
            let value = VARIANT::from(tracker.cast::<IUnknown>().unwrap());
            assert_eq!(
                tracked_input_scope_allows_text(&value).unwrap_or(false),
                allowed
            );
        }
        for scope in [
            IS_PASSWORD,
            IS_NUMERIC_PASSWORD,
            IS_PRIVATE,
            IS_NUMERIC_PIN,
            IS_ALPHANUMERIC_PIN,
            IS_ALPHANUMERIC_PIN_SET,
        ] {
            let input_scope: ITfInputScope = TestInputScope {
                scopes: vec![IS_DEFAULT, scope],
                fail: false,
            }
            .into();
            let tracker: IEnumTfPropertyValue = TestTrackedScope {
                value: VARIANT::from(input_scope.cast::<IUnknown>().unwrap()),
                guid: GUID_PROP_INPUTSCOPE,
                fetched: 1,
                fail: false,
            }
            .into();
            let value = VARIANT::from(tracker.cast::<IUnknown>().unwrap());
            assert!(!tracked_input_scope_allows_text(&value).unwrap());
        }
    }

    #[test]
    fn scope_gate_accepts_ordinary_text_and_denies_sensitive_or_unknown_scopes() {
        assert!(input_scope_allows_text(&VARIANT::default()).unwrap());
        assert!(!input_scope_allows_text(&VARIANT::from(42)).unwrap_or(false));
        for (scopes, fail, allowed) in [
            (vec![IS_DEFAULT], false, true),
            (vec![IS_DEFAULT, IS_PASSWORD], false, false),
            (vec![IS_NUMERIC_PASSWORD], false, false),
            (vec![IS_PRIVATE], false, false),
            (vec![IS_DEFAULT, IS_NUMERIC_PIN], false, false),
            (vec![IS_DEFAULT, IS_ALPHANUMERIC_PIN], false, false),
            (vec![IS_DEFAULT, IS_ALPHANUMERIC_PIN_SET], false, false),
            (vec![IS_DEFAULT], true, false),
        ] {
            let scope: ITfInputScope = TestInputScope { scopes, fail }.into();
            let value = VARIANT::from(scope.cast::<IUnknown>().unwrap());
            assert_eq!(input_scope_allows_text(&value).unwrap_or(false), allowed);
        }
    }

    #[test]
    fn context_scope_enumeration_rejects_mixed_missing_and_unreadable_spans() {
        for (spans, allowed) in [
            (vec![true], true),
            (vec![true, true], true),
            (vec![true, false, true], false),
            (vec![], false),
        ] {
            let mut spans = spans.into_iter();
            assert_eq!(
                scope_ranges_allow_text(|| Ok(spans.next())).unwrap(),
                allowed
            );
        }
        // EnumRanges E_NOTIMPL, and a later Next/GetValue/coverage failure,
        // must both fail closed even after an ordinary first span.
        assert!(
            !scope_ranges_allow_text(|| { Err(windows::core::Error::from(E_NOTIMPL).into()) })
                .unwrap_or(false)
        );
        let mut first = true;
        assert!(!scope_ranges_allow_text(|| {
            if std::mem::take(&mut first) {
                Ok(Some(true))
            } else {
                Err(windows::core::Error::from(E_FAIL).into())
            }
        })
        .unwrap_or(false));
    }
}
