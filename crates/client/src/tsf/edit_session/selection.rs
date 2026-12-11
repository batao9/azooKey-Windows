use crate::extension::{utf16_code_unit_len, StringExt as _};
use windows::Win32::UI::TextServices::{
    ITfContext, ITfRange, TF_DEFAULT_SELECTION, TF_SELECTION, TF_TF_MOVESTART,
};

const RANGE_TEXT_CHUNK_CODE_UNITS: usize = 1024;

pub(super) const MAX_RECONVERSION_UTF16_CODE_UNITS: usize = 256;

pub(crate) enum SelectedText {
    Empty,
    Text(String),
    Unsupported,
}

pub(super) fn collect_range_text(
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

pub(super) fn read_all_range_text(cookie: u32, range: &ITfRange) -> anyhow::Result<Vec<u16>> {
    collect_range_text(|chunk| unsafe {
        let mut length = 0;
        range.GetText(cookie, TF_TF_MOVESTART, chunk, &mut length)?;
        usize::try_from(length)
            .map_err(|_| anyhow::anyhow!("ITfRange::GetText returned a negative length"))
    })
}

pub(super) fn collect_range_text_prefix(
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

pub(super) fn read_range_text_prefix(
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

pub(super) fn selected_text_for_cookie(
    cookie: u32,
    context: &ITfContext,
) -> anyhow::Result<SelectedText> {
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

pub(super) fn reconversion_text_for_cookie(
    cookie: u32,
    range: &ITfRange,
) -> anyhow::Result<SelectedText> {
    let readable_range = unsafe { range.Clone()? };
    let text = read_range_text_prefix(cookie, &readable_range, MAX_RECONVERSION_UTF16_CODE_UNITS)?;
    decode_selected_text(&text)
}

pub(super) fn has_nonempty_selection_for_cookie(
    cookie: u32,
    context: &ITfContext,
) -> anyhow::Result<bool> {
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

pub(super) fn decode_selected_text(text: &[u16]) -> anyhow::Result<SelectedText> {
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

pub(super) fn prepare_set_text(text: &str, subtext: &str) -> anyhow::Result<(i32, Vec<u16>)> {
    Ok((
        utf16_code_unit_len(text)?,
        format!("{text}{subtext}").as_str().to_wide_16_unpadded(),
    ))
}

#[inline]
pub(super) fn should_apply_display_attribute(text_len: i32) -> bool {
    text_len > 0
}

#[inline]
pub(super) fn should_clear_display_attribute(text_len: i32, combined_text_is_empty: bool) -> bool {
    text_len == 0 && !combined_text_is_empty
}
