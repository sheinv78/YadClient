mod catalog;
mod cloud;
mod credentials;
mod disk;
mod drive;
mod i18n;
mod instance;
mod journal;
mod names;
mod runtime;
mod settings;

#[cfg(test)]
mod tests;

use i18n::{Language, Text};
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

mod gui;
pub use gui::desktop;

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

const HELP_RU: &str = "YadClient — Яндекс Диск как диск с буквой или отдельная папка в Windows

  yadclient gui                 Открыть окно клиента и значок в трее
  yadclient login               Войти через Яндекс с приложением из сборки
  yadclient login --token       Ввести готовый OAuth-токен
  yadclient login <ClientID>    Войти со своим OAuth-приложением
  yadclient run <папка>         Подключить папку до нажатия Ctrl+C
  yadclient background <папка>  Запустить клиент в фоне
  yadclient stop <папка>        Остановить клиент для этой папки
  yadclient status <папка>      Проверить процесс и ожидающие локальные изменения
  yadclient autostart <папка>   Запускать клиент при входе в Windows
  yadclient autostart-off       Отключить автозапуск
  yadclient detach <папка>      Снять регистрацию остановленной папки
  yadclient logout              Забыть сохранённый токен

Изменения в этой папке синхронизируются с Яндекс Диском. Удалённые файлы попадают в корзину Диска.";

const HELP_EN: &str = "YadClient — Yandex Disk as a drive letter or a separate folder in Windows

  yadclient gui                  Open the desktop window and tray icon
  yadclient login                Sign in to Yandex with the bundled application
  yadclient login --token        Enter an existing OAuth token
  yadclient login <ClientID>     Sign in with your own OAuth application
  yadclient run <folder>         Connect the folder until you press Ctrl+C
  yadclient background <folder>  Run the client in the background
  yadclient stop <folder>        Stop syncing this folder
  yadclient status <folder>      Check the process and pending local changes
  yadclient autostart <folder>   Start the client when you sign in to Windows
  yadclient autostart-off        Turn off automatic startup
  yadclient detach <folder>      Unregister a stopped folder
  yadclient logout               Forget the saved token

Changes in this folder sync to Yandex Disk. Deleted files go to the Disk Trash.";

pub fn execute() -> Result<()> {
    let language = Language::preferred();
    command_line(language).map_err(|error| {
        format!(
            "{}: {}",
            language.text(Text::Error),
            language.describe(error.as_ref())
        )
        .into()
    })
}

fn command_line(language: Language) -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let command = args.first().and_then(|v| v.to_str()).unwrap_or("");
    let path = || {
        args.get(1)
            .map(Path::new)
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(Text::FolderRequired)
    };
    match (command, args.len()) {
        ("", 0) | ("gui", 1) => runtime::open_desktop(),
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
        ("logout", 1) => credentials::logout(),
        ("run" | "serve", 2) => runtime::run(path()?, command == "serve", None),
        ("serve", 3) => {
            let parent = args[2]
                .to_str()
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or(Text::InvalidArguments)?;
            runtime::run(path()?, true, Some(parent))
        }
        ("background", 2) => runtime::background(path()?),
        ("stop", 2) => runtime::stop(path()?),
        ("status", 2) => runtime::status(path()?, language),
        ("autostart", 2) => runtime::autostart(Some(path()?)),
        ("autostart-off", 1) => runtime::autostart(None),
        ("uninstall-cleanup", 1) => runtime::uninstall_cleanup(),
        ("detach", 2) => cloud::detach(path()?),
        _ => Err(Text::InvalidArguments.into()),
    }
}
