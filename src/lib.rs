mod catalog;
mod cloud;
mod credentials;
mod disk;
mod drive;
mod driver_stage_path;
mod i18n;
mod installer;
mod instance;
mod journal;
mod mail;
mod names;
mod provider;
mod runtime;
mod settings;
mod update;
mod volume;

#[cfg(test)]
mod tests;

use i18n::{Language, Text};
use provider::Provider;
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::os::windows::ffi::OsStrExt;
#[cfg(test)]
use std::path::Path;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

fn sha256(value: &[u8]) -> Result<[u8; 32]> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let mut digest = [0; 32];
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null(),
            0,
            value.as_ptr(),
            value.len().try_into()?,
            digest.as_mut_ptr(),
            32,
        )
    };
    if status < 0 {
        return Err(format!("SHA-256 hash error 0x{status:08X}").into());
    }
    Ok(digest)
}

mod gui;
pub use gui::desktop;

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

const HELP_RU: &str = "YadClient — Яндекс Диск и Облако Mail.ru в Проводнике Windows

  yadclient gui                 Открыть окно клиента и значок в трее
  yadclient login               Войти через Яндекс с приложением из сборки
  yadclient login --token       Ввести готовый OAuth-токен
  yadclient login <ClientID>    Войти со своим OAuth-приложением
  yadclient run [Y:]            Подключить диск до нажатия Ctrl+C
  yadclient background [Y:]     Запустить клиент в фоне
  yadclient stop                Отключить диск
  yadclient status              Проверить процесс и ожидающие локальные изменения
  yadclient autostart [Y:]      Запускать клиент при входе в Windows
  yadclient autostart-off       Отключить автозапуск
  yadclient logout              Забыть сохранённый токен
  yadclient mail gui            Выбрать Облако Mail.ru в окне клиента
  yadclient mail login <почта>  Ввести пароль внешнего приложения Mail.ru
  yadclient mail run [O:]       Подключить Облако Mail.ru до нажатия Ctrl+C

Для Облака Mail.ru доступны также mail background, mail status, mail stop,
mail autostart, mail autostart-off и mail logout.

У Яндекс Диска и Облака Mail.ru свои буквы и настройки подключения.";

const HELP_EN: &str = "YadClient — Yandex Disk and Mail.ru Cloud in Windows Explorer

  yadclient gui                  Open the desktop window and tray icon
  yadclient login                Sign in to Yandex with the bundled application
  yadclient login --token        Enter an existing OAuth token
  yadclient login <ClientID>     Sign in with your own OAuth application
  yadclient run [Y:]             Mount the drive until you press Ctrl+C
  yadclient background [Y:]      Run the client in the background
  yadclient stop                 Disconnect the drive
  yadclient status               Check the process and pending local changes
  yadclient autostart [Y:]       Start the client when you sign in to Windows
  yadclient autostart-off        Turn off automatic startup
  yadclient logout               Forget the saved token
  yadclient mail gui             Select Mail.ru Cloud in the desktop window
  yadclient mail login <email>   Enter a Mail.ru app password
  yadclient mail run [O:]        Mount Mail.ru Cloud until you press Ctrl+C

Mail.ru Cloud also supports mail background, mail status, mail stop,
mail autostart, mail autostart-off and mail logout.

Yandex Disk and Mail.ru Cloud have separate drive letters and connection settings.";

pub fn execute() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (provider, args) = args
        .split_first()
        .and_then(|(name, tail)| Provider::from_command(name).map(|p| (p, tail)))
        .unwrap_or((Provider::Yandex, args.as_slice()));
    let language = Language::preferred();
    command_line(provider, language, args).map_err(|error| {
        format!(
            "{}: {}",
            language.text(Text::Error),
            language.describe(error.as_ref())
        )
        .into()
    })
}

fn command_line(provider: Provider, language: Language, args: &[std::ffi::OsString]) -> Result<()> {
    let command = args.first().and_then(|v| v.to_str()).unwrap_or("");
    let letter = || -> Result<char> {
        match args.get(1) {
            None => Ok(settings::Settings::load_for(provider)?.letter),
            Some(value) => {
                let raw = value.to_str().ok_or(Text::InvalidArguments)?;
                let raw = raw.strip_suffix(':').unwrap_or(raw).to_ascii_uppercase();
                if raw.len() == 1 && matches!(raw.as_bytes()[0], b'D'..=b'Z') {
                    Ok(raw.as_bytes()[0] as char)
                } else {
                    Err(Text::InvalidArguments.into())
                }
            }
        }
    };
    if command == "login"
        && let Some(auth) = &provider.module().password
    {
        let [_, email] = args else {
            return Err(Text::MailLoginNeeded.into());
        };
        return credentials::password_login(
            auth,
            email.to_str().ok_or(Text::MailCredentials)?,
            language,
        );
    }
    match (command, args.len()) {
        ("", 0) | ("gui", 1) => runtime::open_desktop(provider),
        ("help" | "--help" | "-h", 1) => {
            println!(
                "{}",
                match language {
                    Language::Ru => HELP_RU,
                    Language::En => HELP_EN,
                }
            );
            Ok(())
        }
        ("login", 1) => {
            // Сохраняем поддержку передачи готового токена через стандартный ввод.
            let client_id = if std::io::stdin().is_terminal() {
                credentials::project_client_id()
            } else {
                None
            };
            match client_id {
                Some(id) => credentials::login_with_project(&id, language),
                None => credentials::login(None, language),
            }
        }
        ("login", 2) if args[1] == "--token" => credentials::login(None, language),
        ("login", 2) => credentials::login(
            Some(args[1].to_str().ok_or(Text::InvalidClientId)?),
            language,
        ),
        ("logout", 1) => credentials::logout(provider),
        ("run" | "serve", 1 | 2) => runtime::run(provider, letter()?, command == "serve", None),
        ("serve", 3) => {
            let parent = args[2]
                .to_str()
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or(Text::InvalidArguments)?;
            runtime::run(provider, letter()?, true, Some(parent))
        }
        ("background", 1 | 2) => runtime::background(provider, letter()?),
        ("stop", 1) => runtime::stop_volume(provider),
        ("status", 1) => runtime::volume_status(provider, language),
        ("autostart", 1 | 2) => runtime::autostart(provider, Some(letter()?)),
        ("autostart-off", 1) => runtime::autostart(provider, None),
        ("installer-stop", 1) if provider == Provider::Yandex => gui::stop_installed(),
        ("uninstall-cleanup", 1) if provider == Provider::Yandex => runtime::uninstall_cleanup(),
        _ => Err(Text::InvalidArguments.into()),
    }
}
