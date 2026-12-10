mod candidate_element;
pub(crate) mod candidate_ui;
mod candidate_window;
pub(super) mod display_attribute;
pub(super) mod edit_session;
pub(super) mod factory;
pub(super) mod function_provider;
pub(super) mod key_event_sink;
pub(super) mod language_bar;
pub(crate) mod native_replay;
pub(super) mod surrounded_text;
pub(super) mod text_input_processor;
pub(super) mod text_layout_sink;
pub(super) mod text_service;
pub(super) mod thread_mgr_event_sink;

use windows::core::{IUnknown, Interface};

pub(crate) fn has_same_com_identity<I: Interface>(left: &I, right: &I) -> bool {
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
