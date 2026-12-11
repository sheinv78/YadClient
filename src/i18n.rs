use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use std::{error::Error, fmt};
use windows_sys::Win32::Globalization::{GetUserDefaultUILanguage, SetThreadUILanguage};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Ru,
    En,
}

impl Language {
    pub fn system() -> Self {
        Self::from_windows_id(unsafe { GetUserDefaultUILanguage() })
    }

    pub fn apply_to_ui_thread(self) {
        // Язык системных диалогов выбирается из установленных языковых пакетов Windows.
        let id = match self {
            Self::Ru => 0x0419,
            Self::En => 0x0409,
        };
        unsafe {
            SetThreadUILanguage(id);
        }
    }

    fn from_windows_id(id: u16) -> Self {
        match id & 0x03ff {
            0x19 => Self::Ru,
            _ => Self::En,
        }
    }

    pub fn preferred() -> Self {
        Settings::load()
            .ok()
            .and_then(|s| s.language)
            .unwrap_or_else(Self::system)
    }

    pub fn text(self, message: Text) -> &'static str {
        let (ru, en) = message.translations();
        match self {
            Self::Ru => ru,
            Self::En => en,
        }
    }

    pub fn describe(self, error: &(dyn Error + 'static)) -> String {
        match error.downcast_ref::<Text>() {
            Some(message) => self.text(*message).into(),
            None => error.to_string(),
        }
    }
}

macro_rules! messages {
    ($($key:ident => ($ru:expr, $en:expr)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug)]
        pub enum Text { $($key),+ }

        impl Text {
            fn translations(self) -> (&'static str, &'static str) {
                match self { $(Self::$key => ($ru, $en)),+ }
            }
        }
    };
}

messages! {
    Title => ("YadClient — Яндекс Диск", "YadClient — Yandex Disk"),
    MailTitle => ("YadClient — Облако Mail.ru", "YadClient — Mail.ru Cloud"),
    TabSignIn => ("Нужен вход", "Sign in"),
    TabMounted => ("Подключён", "Connected"),
    TabIdle => ("Отключён", "Offline"),
    TabBusy => ("Подключение", "Connecting"),
    TabSigning => ("Вход", "Signing in"),
    TabStopping => ("Остановка", "Stopping"),
    TabError => ("Ошибка", "Error"),
    MailPasswordHint => ("В настройках Mail выберите «Полный доступ к Облаку».", "In Mail, choose full access to Cloud."),
    MailName => ("Облако Mail.ru", "Mail.ru Cloud"),
    YandexName => ("Яндекс Диск", "Yandex Disk"),
    MailAccount => ("Аккаунт Облака Mail.ru подключён", "Mail.ru Cloud account connected"),
    MailEmail => ("Адрес почты Mail.ru", "Mail.ru email address"),
    MailPassword => ("Пароль внешнего приложения", "App password"),
    CreateMailPassword => ("Создать пароль в Mail…", "Create password in Mail…"),
    MailSignIn => ("Введите адрес почты и пароль внешнего приложения для Облака Mail.ru.", "Enter your email and a Mail.ru Cloud app password."),
    MailCredentials => ("Проверьте адрес почты и введите пароль внешнего приложения.", "Check the email address and enter an app password."),
    MailAccess => ("Mail.ru отклонил запрос. Проверьте пароль приложения и доступ аккаунта по WebDAV.", "Mail.ru denied the request. Check the app password and WebDAV access for this account."),
    MailLoginNeeded => ("Выполните yadclient mail login с адресом почты.", "Run yadclient mail login with your email address."),
    MailSaved => ("Данные входа в Облако Mail.ru сохранены в диспетчере учётных данных Windows.", "Mail.ru Cloud credentials saved in Windows Credential Manager."),
    MailConnecting => ("Подключаемся к Облаку Mail.ru…", "Connecting to Mail.ru Cloud…"),
    MailChecking => ("Проверяем доступ к Облаку Mail.ru…", "Checking access to Mail.ru Cloud…"),
    About => ("О программе", "About"),
    CheckUpdates => ("Проверить обновления", "Check for updates"),
    CheckingUpdates => ("Проверяем наличие обновлений…", "Checking for updates…"),
    DownloadingUpdate => ("Загрузка…", "Downloading…"),
    LatestVersion => ("У вас установлена актуальная версия YadClient.", "YadClient is up to date."),
    UpdateAvailable => ("Доступна новая версия YadClient", "A new version of YadClient is available"),
    UpdatePrompt => ("Скачать обновление и открыть мастер установки?", "Download the update and open the installer?"),
    InstallUpdate => ("Обновить", "Update"),
    Later => ("Позже", "Later"),
    UpdateNotice => ("Нажмите, чтобы открыть обновление.", "Click to review the update."),
    UpdateFailed => ("Не удалось выполнить обновление.", "The update could not be completed."),
    SourceCode => ("Исходный код", "Source code"),
    VirtualFilesystem => ("Виртуальная файловая система", "Virtual file system"),
    LanguageLabel => ("Язык", "Language"),
    SystemLanguage => ("Как в Windows", "Windows default"),
    DefaultFolder => ("Мой Диск", "My Disk"),
    CreateApp => ("Создать приложение…", "Create application…"),
    Status => ("Состояние", "Status"),
    OpenApp => ("Открыть YadClient", "Open YadClient"),
    Exit => ("Выход", "Exit"),
    Pause => ("Пауза", "Pause"),
    Resume => ("Возобновить", "Resume"),
    Connect => ("Подключить", "Connect"),
    ConnectedAccount => ("Аккаунт Яндекса подключён", "Yandex account connected"),
    SignInAgain => ("Повторить вход", "Sign in again"),
    ClientId => ("ClientID приложения Яндекса", "Yandex application client ID"),
    SignIn => ("Войти", "Sign in"),
    YandexSignIn => ("Войти через Яндекс", "Sign in with Yandex"),
    Cancel => ("Отменить вход", "Cancel sign-in"),
    ApproveInBrowser => ("Разрешите YadClient доступ к Диску в браузере. Вход завершится автоматически.", "Allow YadClient to access Disk in your browser. Sign-in will finish automatically."),
    BrowserReturn => ("Ответ Яндекса получен. Вернитесь в YadClient.", "YadClient received the response from Yandex. You can return to the app."),
    LoginExpired => ("Время для входа истекло. Начните вход заново.", "Sign-in timed out. Start sign-in again."),
    LoginCancelled => ("Вход отменён.", "Sign-in cancelled."),
    LoginPortBusy => ("Адрес для ответа браузера уже занят. Завершите другой сеанс входа и повторите попытку.", "The local sign-in address is already in use. Close the other sign-in session and try again."),
    UnsupportedRedirect => ("Проверьте адрес возврата OAuth в настройках сборки YadClient.", "Check the OAuth redirect address configured for this build of YadClient."),
    EnterToken => ("Ввести токен", "Enter token"),
    DriveLetter => ("Буква диска", "Drive letter"),
    AtLogon => ("Запускать при входе в Windows", "Start when I sign in to Windows"),
    OpenDrive => ("Открыть диск", "Open drive"),
    Open => ("Открыть", "Open"),
    DriveOccupied => ("Буква диска занята. Выберите другую букву.", "This drive letter is in use. Choose another letter."),
    FolderOverlap => ("Выберите отдельную рабочую папку вне прежней папки и каталога настроек.", "Choose a separate working folder outside the previous folder and the settings directory."),
    FolderPending => ("В прежней папке есть несинхронизированные изменения или недоступные файлы. Сначала завершите её синхронизацию.", "The previous folder has pending changes or inaccessible files. Finish syncing it first."),
    BrowserCode => ("Код подтверждения из браузера", "Confirmation code from the browser"),
    Confirm => ("Подтвердить", "Confirm"),
    StartOver => ("Начать заново", "Start over"),
    Token => ("OAuth-токен Яндекс Диска", "Yandex Disk OAuth token"),
    BrowserSignIn => ("Войти через браузер", "Sign in via browser"),
    Stopped => ("Синхронизация остановлена.", "Sync stopped."),
    SignInToConnect => ("Войдите в Яндекс, чтобы подключить диск.", "Sign in to Yandex to connect your drive."),
    Connecting => ("Подключаемся к Яндекс Диску…", "Connecting to Yandex Disk…"),
    Finishing => ("Завершаем текущую операцию…", "Finishing the current operation…"),
    WaitingForDriver => ("Ожидаем завершения установки WinFsp…", "Waiting for WinFsp setup to finish…"),
    GrantAccess => ("Разрешите доступ на странице Яндекса и введите полученный код.", "Allow access in your browser and enter the code from Yandex."),
    CheckingAccess => ("Проверяем доступ к файлам Яндекс Диска…", "Checking access to your Yandex Disk files…"),
    FinishingSignIn => ("Завершаем вход…", "Finishing sign-in…"),
    ChooseAndConnect => ("Выберите букву и нажмите «Подключить».", "Choose a drive letter and select Connect."),
    Syncing => ("Синхронизируем файлы…", "Syncing files…"),
    Current => ("Сверка завершена. Ожидаем изменений.", "Up to date. Waiting for changes."),
    DeleteFailed => ("Не удалось завершить удаление.", "Could not complete deletion."),
    Retrying => ("Ожидаем повторной попытки.", "Waiting to retry."),
    SignInFailed => ("Не удалось войти.", "Sign-in failed."),
    ConnectFailed => ("Не удалось подключить диск.", "Could not connect the drive."),
    Error => ("Ошибка", "Error"),
    ActionFailed => ("Не удалось выполнить действие.", "Could not complete the action."),
    FolderRequired => ("Укажите полный путь к отдельной папке.", "Enter the full path to a separate folder."),
    SignInRequired => ("Заполните поле входа.", "Fill in the sign-in field."),
    InvalidClientId => ("Проверьте ClientID приложения Яндекса.", "Check your Yandex application client ID."),
    EmptyCode => ("Введите код подтверждения.", "Enter the confirmation code."),
    EmptyToken => ("Введите OAuth-токен.", "Enter the OAuth token."),
    LoginNeeded => ("Выполните yadclient login, чтобы подключить аккаунт Яндекс Диска.", "Run yadclient login to connect your Yandex Disk account."),
    FolderBelongsToOtherAccount => ("Эта папка принадлежит другому аккаунту.", "This folder belongs to another account."),
    FolderBelongsToOtherProvider => ("Эта папка подключена к другому облачному сервису.", "This folder belongs to another provider."),
    InsideCloudFolder => ("Папка находится внутри уже подключённой облачной папки.", "The folder is inside an existing cloud folder."),
    DirectoryRequired => ("Выберите папку.", "Choose a directory."),
    EmptyFolderRequired => ("Для первого подключения выберите пустую папку.", "Choose an empty folder for the first connection."),
    SeparateFolder => ("Выберите локальную папку вне облачных папок и точек соединения.", "Choose a local folder outside cloud folders and junctions."),
    AlreadyConnected => ("Для этой папки синхронизация уже запущена.", "Sync is already running for this folder."),
    AppRunning => ("YadClient уже запущен. Для запуска другой копии сначала завершите текущую.", "YadClient is already running. Exit the current instance before starting another."),
    BackgroundFailed => ("Фоновый клиент не запустился. Подробности в client.log.", "The background client did not start. See client.log for details."),
    NotConnected => ("Папка не подключена.", "The folder is not connected."),
    TrayUnavailable => ("Область уведомлений Windows пока недоступна. Закрыть программу можно кнопкой «Выход».", "The Windows notification area is unavailable. Select Exit to close YadClient."),
    Registration => (
        "На странице Яндекса выберите «Для доступа к API или отладки». Укажите название и контактную почту.\n\nРазрешения Диска\ncloud_api:disk.read\ncloud_api:disk.write\ncloud_api:disk.info\n\nСкопируйте ClientID созданного приложения в окно YadClient.",
        "On the Yandex registration page, choose “For API access or debugging”. Enter a name and a contact email.\n\nDisk permissions\ncloud_api:disk.read\ncloud_api:disk.write\ncloud_api:disk.info\n\nCopy the new application's client ID into YadClient."
    ),
    Authorize => ("Разрешите доступ в браузере и введите код подтверждения здесь.", "Allow access in your browser and enter the confirmation code here."),
    ConfirmationCode => ("Код подтверждения", "Confirmation code"),
    HiddenToken => ("OAuth-токен (ввод скрыт)", "OAuth token (input hidden)"),
    TokenSaved => ("Аккаунт подключён. Токен сохранён в Диспетчере учётных данных Windows.", "Account connected. Token saved in Windows Credential Manager."),
    Running => ("Синхронизация запущена", "Provider running"),
    Pending => ("Ожидающие локальные изменения", "Pending local entries"),
    Skipped => ("Пропущенные ссылки и недоступные записи", "Skipped links or inaccessible entries"),
    QueuedUpload => ("В очереди на отправку", "Queued upload"),
    Yes => ("да", "true"),
    No => ("нет", "false"),
    InvalidArguments => ("Проверьте аргументы команды. Справка открывается командой yadclient --help.", "Invalid arguments. Run yadclient --help for usage."),
    Conflict => ("конфликт", "conflict"),
}

impl fmt::Display for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(Language::En.text(*self))
    }
}

impl Error for Text {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_display_language_selects_russian_or_english() {
        assert_eq!(Language::from_windows_id(0x0419), Language::Ru);
        assert_eq!(Language::from_windows_id(0x0809), Language::En);
        assert_eq!(Language::from_windows_id(0x0407), Language::En);
    }
}
