use std::{
    cell::{Ref, RefCell, RefMut},
    ffi::c_void,
    rc::Rc,
};

use windows::{
    core::{implement, AsImpl, IUnknown, Interface, GUID},
    Win32::{
        Foundation::{BOOL, E_NOINTERFACE},
        System::Com::{IClassFactory, IClassFactory_Impl},
        UI::TextServices::{
            ITfCompositionSink, ITfDisplayAttributeProvider, ITfFnReconversion,
            ITfFunctionProvider, ITfKeyEventSink, ITfLangBarItem, ITfLangBarItemButton, ITfSource,
            ITfTextInputProcessor, ITfTextInputProcessorEx, ITfTextLayoutSink, ITfThreadFocusSink,
            ITfThreadMgrEventSink,
        },
    },
};

use anyhow::Result;

use crate::globals::DllModule;

use super::language_bar::LangBarSinkState;
use super::text_service::TextService;

#[derive(Default)]
#[implement(
    IClassFactory,
    ITfTextInputProcessor,
    ITfTextInputProcessorEx,
    ITfKeyEventSink,
    ITfThreadMgrEventSink,
    ITfThreadFocusSink,
    ITfTextLayoutSink,
    ITfCompositionSink,
    ITfDisplayAttributeProvider,
    ITfLangBarItem,
    ITfLangBarItemButton,
    ITfSource,
    ITfFunctionProvider,
    ITfFnReconversion
)]
#[derive(Debug)]
pub struct TextServiceFactory {
    text_service: RefCell<TextService>,
    langbar_sinks: Rc<RefCell<LangBarSinkState>>,
}

impl IClassFactory_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        let riid = unsafe { *riid };
        let ppvobject = unsafe { &mut *ppvobject };

        *ppvobject = std::ptr::null_mut();

        if punkouter.is_some() {
            return Err(anyhow::Error::new(windows::core::Error::from_hresult(
                E_NOINTERFACE,
            )));
        }

        unsafe {
            *ppvobject = match riid {
                ITfTextInputProcessor::IID => {
                    std::mem::transmute::<ITfTextInputProcessor, *mut c_void>(
                        TextServiceFactory::create::<ITfTextInputProcessor>()?,
                    )
                }
                ITfTextInputProcessorEx::IID => {
                    std::mem::transmute::<ITfTextInputProcessorEx, *mut c_void>(
                        TextServiceFactory::create::<ITfTextInputProcessorEx>()?,
                    )
                }
                _ => {
                    return Err(anyhow::Error::new(windows::core::Error::from_hresult(
                        E_NOINTERFACE,
                    )))
                }
            };
        }

        Ok(())
    }

    #[macros::anyhow]
    fn LockServer(&self, flock: BOOL) -> Result<()> {
        let mut dll_instance = DllModule::get()?;
        if flock.into() {
            dll_instance.add_ref();
        } else {
            dll_instance.release();
        }

        Ok(())
    }
}

impl TextServiceFactory {
    pub fn create<I: Interface>() -> Result<I> {
        let factory = Self {
            text_service: RefCell::new(TextService::default()),
            langbar_sinks: Rc::new(RefCell::new(LangBarSinkState::default())),
        };

        let this = ITfTextInputProcessor::from(factory);
        let factory = unsafe { this.as_impl() };
        factory.borrow_mut()?.this = Some(this.clone());

        unsafe { factory.cast::<I>().map_err(anyhow::Error::new) }
    }

    pub fn borrow_mut(&self) -> Result<RefMut<'_, TextService>> {
        Ok(self.text_service.try_borrow_mut()?)
    }

    pub fn borrow(&self) -> Result<Ref<'_, TextService>> {
        Ok(self.text_service.try_borrow()?)
    }

    pub(super) fn langbar_sinks_rc(&self) -> Rc<RefCell<LangBarSinkState>> {
        Rc::clone(&self.langbar_sinks)
    }

    pub(super) fn borrow_langbar_sinks_mut(&self) -> Result<RefMut<'_, LangBarSinkState>> {
        Ok(self.langbar_sinks.try_borrow_mut()?)
    }
}
