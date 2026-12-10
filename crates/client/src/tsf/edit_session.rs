mod composition_ops;
mod position;
mod selection;

#[cfg(test)]
mod preview_continuation_tests;
#[cfg(test)]
mod tests;

use anyhow::Result;
use macros::anyhow;
use std::{cell::Cell, fmt, rc::Rc};
use windows::{
    core::{implement, AsImpl, HRESULT},
    Win32::UI::TextServices::{
        ITfContext, ITfEditSession, ITfEditSession_Impl, TF_ES_ASYNC, TF_ES_READ, TF_ES_READWRITE,
        TF_ES_SYNC, TF_S_ASYNC,
    },
};

pub(crate) use selection::SelectedText;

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
