use super::*;
use windows_sys::Win32::UI::Controls::{
    TCIF_TEXT, TCITEMW, TCM_GETCURSEL, TCM_GETITEMCOUNT, TCM_INSERTITEMW, TCM_SETCURSEL,
    TCM_SETITEMW,
};

pub(super) struct Desktop {
    window: HWND,
    pub(super) tray: tray::Tray,
    pub(super) clouds: Vec<CloudPane>,
    pub(super) selected: usize,
    pub(super) updates: updates::Updates,
    language: Option<Language>,
}

impl Desktop {
    pub(super) fn new(window: HWND, initial: Option<Provider>) -> Result<Self> {
        let mut clouds = Vec::new();
        let language = Settings::load()?.language;
        for provider in Provider::ALL {
            let mut pane = CloudPane::new(window, provider, Settings::load_for(provider)?)?;
            pane.language = language.unwrap_or_else(Language::system);
            clouds.push(pane);
        }
        let mut desktop = Self {
            window,
            tray: tray::Tray::new(window)?,
            clouds,
            selected: 0,
            updates: updates::Updates::new(window),
            language,
        };
        check(window, AUTOSTART, runtime::gui_startup_enabled()?);
        let initial = initial
            .or_else(|| {
                desktop
                    .clouds
                    .iter()
                    .find(|p| p.signed && p.settings.resume)
                    .map(|p| p.provider)
            })
            .or_else(|| {
                desktop
                    .clouds
                    .iter()
                    .find(|p| p.signed && p.settings.drive_label.is_some())
                    .map(|p| p.provider)
            })
            .unwrap_or(Provider::Yandex);
        desktop.apply_app_language();
        desktop.select(initial);
        Ok(desktop)
    }

    pub(super) fn current(&self) -> &CloudPane {
        &self.clouds[self.selected]
    }

    pub(super) fn resume_drives(&mut self, waiting_for_driver: bool) -> Result<()> {
        for pane in &mut self.clouds {
            if pane.signed && pane.settings.resume && pane.cancel.is_none() && !pane.quitting {
                if waiting_for_driver {
                    pane.set_status(Text::WaitingForDriver);
                } else {
                    pane.start()?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn select(&mut self, provider: Provider) {
        let index = self
            .clouds
            .iter()
            .position(|pane| pane.provider == provider)
            .unwrap();
        if self.current().active {
            self.clouds[self.selected].hide_form();
        }
        self.selected = index;
        self.clouds[index].show_form();
        self.update_tray();
        unsafe {
            SendDlgItemMessageW(self.window, CLOUD, TCM_SETCURSEL, self.selected, 0);
        }
    }

    fn apply_app_language(&self) {
        let language = self.current().language;
        language.apply_to_ui_thread();
        for (id, message) in [
            (LANGUAGE_LABEL, Text::LanguageLabel),
            (AUTOSTART, Text::AtLogon),
            (ABOUT, Text::About),
            (EXIT, Text::Exit),
        ] {
            label(self.window, id, language.text(message));
        }
        unsafe {
            SendDlgItemMessageW(self.window, LANGUAGE, CB_RESETCONTENT, 0, 0);
            for name in [language.text(Text::SystemLanguage), "Русский", "English"] {
                SendDlgItemMessageW(
                    self.window,
                    LANGUAGE,
                    CB_ADDSTRING,
                    0,
                    wide(name).as_ptr() as isize,
                );
            }
            let index = match self.language {
                None => 0,
                Some(Language::Ru) => 1,
                Some(Language::En) => 2,
            };
            SendDlgItemMessageW(self.window, LANGUAGE, CB_SETCURSEL, index, 0);
        }
    }

    fn change_language(&mut self) -> Result<()> {
        let preference =
            match unsafe { SendDlgItemMessageW(self.window, LANGUAGE, CB_GETCURSEL, 0, 0) } {
                0 => None,
                1 => Some(Language::Ru),
                2 => Some(Language::En),
                _ => return Ok(()),
            };
        Settings::update(Provider::Yandex, |settings| settings.language = preference)?;
        self.language = preference;
        for pane in &mut self.clouds {
            pane.language = preference.unwrap_or_else(Language::system);
        }
        self.clouds[self.selected].apply_language();
        self.apply_app_language();
        Ok(())
    }

    pub(super) fn update_tray(&mut self) {
        let count = unsafe { SendDlgItemMessageW(self.window, CLOUD, TCM_GETITEMCOUNT, 0, 0) };
        for (index, pane) in self.clouds.iter().enumerate() {
            let state = if pane.stopping() {
                Text::TabStopping
            } else if pane.detail.is_some() {
                Text::TabError
            } else if pane.connecting {
                Text::TabBusy
            } else if pane.bound {
                Text::TabMounted
            } else if pane.signing {
                Text::TabSigning
            } else if pane.signed {
                Text::TabIdle
            } else {
                Text::TabSignIn
            };
            let mut caption = wide(format!(
                "{} ({}:) · {}",
                pane.language.text(pane.provider.module().name),
                pane.letter,
                pane.language.text(state)
            ));
            let item = TCITEMW {
                mask: TCIF_TEXT,
                pszText: caption.as_mut_ptr(),
                ..unsafe { mem::zeroed() }
            };
            let command = if index < count as usize {
                TCM_SETITEMW
            } else {
                TCM_INSERTITEMW
            };
            unsafe {
                SendDlgItemMessageW(
                    self.window,
                    CLOUD,
                    command,
                    index,
                    &item as *const _ as isize,
                );
            }
        }
        if count == 0 {
            use windows_sys::Win32::UI::Controls::{TCM_GETITEMRECT, TCM_SETITEMSIZE};
            unsafe {
                let tab = GetDlgItem(self.window, CLOUD);
                let mut bounds: RECT = mem::zeroed();
                let mut item: RECT = mem::zeroed();
                GetClientRect(tab, &mut bounds);
                if SendMessageW(tab, TCM_GETITEMRECT, 0, &mut item as *mut _ as isize) != 0 {
                    let width = (bounds.right - 8) / self.clouds.len() as i32;
                    let height = item.bottom - item.top;
                    SendMessageW(tab, TCM_SETITEMSIZE, 0, ((height << 16) | width) as isize);
                }
            }
        }
        let tip = self
            .clouds
            .iter()
            .map(|pane| {
                format!(
                    "{} ({}:) — {}",
                    pane.language.text(pane.provider.module().name),
                    pane.letter,
                    pane.status_text()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.tray.update(&tip);
    }

    pub(super) fn action(&mut self, action: i32) -> Result<()> {
        match action {
            CLOUD => {
                let index = unsafe { SendDlgItemMessageW(self.window, CLOUD, TCM_GETCURSEL, 0, 0) };
                if let Some(pane) = self.clouds.get(index as usize) {
                    self.select(pane.provider);
                }
            }
            LETTER => self.clouds[self.selected].letter = self.current().selected_letter(),
            SHOW => tray::show(self.window),
            HIDE => tray::hide(self.window, self.tray.added, self.current().language),
            ABOUT => {
                if about::show(self.window, self.current().language)? {
                    self.updates.manual(self.current().language);
                }
            }
            CHECK_UPDATES => self.updates.manual(self.current().language),
            LANGUAGE => self.change_language()?,
            AUTOSTART => {
                if let Err(error) = runtime::gui_startup(checked(self.window, AUTOSTART)) {
                    check(self.window, AUTOSTART, runtime::gui_startup_enabled()?);
                    return Err(error);
                }
            }
            RESET_TRAY => self.tray.added = false,
            MENU => {
                let action = self.tray.menu(self.current().language, &self.clouds)?;
                if action != 0 {
                    post_action(self.window, action);
                }
            }
            id if id >= tray::FIRST_OPEN => {
                let (base, command) = if id >= tray::FIRST_TOGGLE {
                    (tray::FIRST_TOGGLE, TOGGLE)
                } else {
                    (tray::FIRST_OPEN, OPEN)
                };
                if let Some(pane) = self.clouds.get_mut((id - base) as usize) {
                    if let Err(error) = pane.action(command) {
                        pane.set_error(Text::ActionFailed, error);
                    }
                }
            }
            EXIT => {
                for pane in &mut self.clouds {
                    pane.action(EXIT)?;
                }
            }
            id => self.clouds[self.selected].action(id)?,
        }
        self.update_tray();
        Ok(())
    }

    pub(super) fn notifications(&mut self) -> Result<()> {
        if !self.clouds.iter().any(|pane| pane.quitting) {
            self.updates
                .receive(self.current().language, &mut self.tray);
        }
        let mut changed = false;
        for pane in &mut self.clouds {
            match pane.notifications() {
                Ok(handled) => changed |= handled,
                Err(error) => {
                    pane.set_error(Text::ActionFailed, error);
                    changed = true;
                }
            }
        }
        if changed {
            self.update_tray();
        }
        Ok(())
    }
}
