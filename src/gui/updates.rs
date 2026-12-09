use super::{tray::Tray, *};
use crate::update::{self, Installer, Update};
use std::time::Instant;

enum Outcome {
    Checked(Option<Update>),
    Downloaded(Installer),
}

fn confirm(window: HWND, language: Language, heading: &str) -> Result<bool> {
    use windows_sys::Win32::UI::Controls::*;
    let heading = wide(heading);
    let prompt = wide(language.text(Text::UpdatePrompt));
    let update = wide(language.text(Text::InstallUpdate));
    let later = wide(language.text(Text::Later));
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: IDYES,
            pszButtonText: update.as_ptr(),
        },
        TASKDIALOG_BUTTON {
            nButtonID: IDNO,
            pszButtonText: later.as_ptr(),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: window,
        dwFlags: TDF_POSITION_RELATIVE_TO_WINDOW | TDF_ALLOW_DIALOG_CANCELLATION,
        pszWindowTitle: w!("YadClient"),
        pszMainInstruction: heading.as_ptr(),
        pszContent: prompt.as_ptr(),
        pButtons: buttons.as_ptr(),
        cButtons: 2,
        nDefaultButton: IDNO,
        ..unsafe { mem::zeroed() }
    };
    let mut selected = 0;
    let hr =
        unsafe { TaskDialogIndirect(&config, &mut selected, ptr::null_mut(), ptr::null_mut()) };
    if hr < 0 {
        return Err(format!("Cannot open update dialog: {hr:#x}").into());
    }
    Ok(selected == IDYES)
}

pub(super) struct Updates {
    window: HWND,
    next: Instant,
    pending: Option<mpsc::Receiver<Result<Outcome>>>,
    interactive: bool,
    downloading: bool,
}

impl Updates {
    pub fn new(window: HWND) -> Self {
        Self {
            window,
            next: Instant::now() + update::next_check(),
            pending: None,
            interactive: false,
            downloading: false,
        }
    }

    pub fn tick(&mut self, language: Language) {
        if self.pending.is_none() && Instant::now() >= self.next {
            self.start_check(language, false);
        }
    }

    pub fn manual(&mut self, language: Language) {
        if self.pending.is_some() {
            self.interactive = true;
            let status = if self.downloading {
                Text::DownloadingUpdate
            } else {
                Text::CheckingUpdates
            };
            message(self.window, language.text(status), MB_ICONINFORMATION);
        } else {
            self.start_check(language, true);
        }
    }

    fn start_check(&mut self, language: Language, interactive: bool) {
        self.interactive = interactive;
        self.downloading = false;
        self.next = Instant::now() + update::INTERVAL;
        self.run(move || update::check(env!("CARGO_PKG_VERSION"), language).map(Outcome::Checked));
    }

    fn run(&mut self, work: impl FnOnce() -> Result<Outcome> + Send + 'static) {
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        let window = self.window as usize;
        thread::spawn(move || {
            if sender.send(work()).is_ok() {
                unsafe {
                    PostMessageW(window as HWND, WAKE, 0, 0);
                }
            }
        });
    }

    pub fn receive(&mut self, language: Language, tray: &mut Tray) {
        let Some(receiver) = &self.pending else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(error) => Err(error.into()),
        };
        self.pending = None;
        let result = match result {
            Ok(Outcome::Checked(Some(update))) => {
                let heading = format!(
                    "{} {}",
                    language.text(Text::UpdateAvailable),
                    update.version
                );
                if self.interactive {
                    return match confirm(self.window, language, &heading) {
                        Ok(true) => {
                            self.downloading = true;
                            label(self.window, ABOUT, language.text(Text::DownloadingUpdate));
                            self.run(move || update.download().map(Outcome::Downloaded));
                        }
                        Ok(false) => (),
                        Err(error) => message(self.window, &error.to_string(), MB_ICONWARNING),
                    };
                } else {
                    tray.notify_update(&heading, language.text(Text::UpdateNotice));
                }
                Ok(())
            }
            Ok(Outcome::Checked(None)) => {
                if self.interactive {
                    message(
                        self.window,
                        language.text(Text::LatestVersion),
                        MB_ICONINFORMATION,
                    );
                }
                Ok(())
            }
            Ok(Outcome::Downloaded(setup)) => {
                shell_open(self.window, w!("open"), setup.path.as_os_str())
            }
            Err(error) => Err(error),
        };
        if self.downloading {
            label(self.window, ABOUT, language.text(Text::About));
        }
        if self.interactive
            && let Err(error) = result
        {
            message(
                self.window,
                &format!("{}\n\n{error}", language.text(Text::UpdateFailed)),
                MB_ICONWARNING,
            );
        }
    }
}
