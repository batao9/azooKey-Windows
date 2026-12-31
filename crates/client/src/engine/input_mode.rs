use crate::tsf::factory::TextServiceFactory;

use windows::{
    core::Interface,
    Win32::UI::TextServices::{ITfLangBarItemButton, ITfLangBarItemMgr},
};

use anyhow::Result;

#[derive(Default, Clone, PartialEq, Debug)]
pub enum InputMode {
    #[default]
    Latin,
    Kana,
}

impl TextServiceFactory {
    pub fn update_lang_bar(&self) -> Result<()> {
        // Clone COM references and drop the TextService borrow before calling
        // RemoveItem/AddItem because TSF may synchronously reenter sink/item callbacks.
        let (thread_mgr, langbar_item) = {
            let text_service = self.borrow()?;
            (
                text_service.thread_mgr()?,
                text_service.this::<ITfLangBarItemButton>()?,
            )
        };

        unsafe {
            let langbar_mgr = thread_mgr.cast::<ITfLangBarItemMgr>()?;
            langbar_mgr.RemoveItem(&langbar_item)?;
            langbar_mgr.AddItem(&langbar_item)?;
        };

        Ok(())
    }
}
