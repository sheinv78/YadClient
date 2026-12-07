use crate::provider::CloudStorage;
mod callback;
pub use callback::BrowserLogin;

use crate::{
    Result,
    disk::Disk,
    i18n::{Language, Text},
    journal::unique_id,
    wide,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Url, blocking::Client, redirect};
use serde::Deserialize;
use std::io::{self, IsTerminal, Write};
use std::{mem, ptr, slice, str};
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE};
use windows_sys::Win32::Security::Credentials::*;
use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::core::w;

const TARGET: *const u16 = w!("YadClient/YandexDisk");
const MAIL_TARGET: *const u16 = w!("YadClient/MailCloud");
pub const MAIL_PASSWORD_URL: &str = "https://account.mail.ru/user/2-step-auth/passwords";
const SCREEN_REDIRECT: &str = "https://oauth.yandex.ru/verification_code";

pub fn project_client_id() -> Option<String> {
    let runtime_id = std::env::var("YADCLIENT_CLIENT_ID").ok();
    configured_value(runtime_id.as_deref(), option_env!("YADCLIENT_CLIENT_ID")).map(str::to_owned)
}

fn configured_value<'a>(runtime: Option<&'a str>, bundled: Option<&'a str>) -> Option<&'a str> {
    [runtime, bundled]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
}

pub fn uses_browser_callback() -> Result<bool> {
    let runtime = std::env::var("YADCLIENT_REDIRECT_URI").ok();
    match configured_value(runtime.as_deref(), option_env!("YADCLIENT_REDIRECT_URI")) {
        None | Some(callback::REDIRECT_URI) => Ok(true),
        Some(SCREEN_REDIRECT) => Ok(false),
        _ => Err(Text::UnsupportedRedirect.into()),
    }
}

#[cfg(test)]
#[test]
fn pkce_matches_rfc_7636_example() {
    assert_eq!(
        sha256_base64url("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").unwrap(),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[cfg(test)]
#[test]
fn shared_client_id_is_selected_for_the_build_or_local_run() {
    assert_eq!(configured_value(None, Some("bundled")), Some("bundled"));
    assert_eq!(
        configured_value(Some("  "), Some("bundled")),
        Some("bundled")
    );
    assert_eq!(
        configured_value(Some(" local "), Some("bundled")),
        Some("local")
    );
    assert_eq!(configured_value(None, None), None);
}

#[cfg(test)]
#[test]
fn each_sign_in_uses_the_project_id_and_its_own_pkce_challenge() {
    let first = authorization("fixtureclient").unwrap();
    let second = authorization("fixtureclient").unwrap();
    let query: std::collections::HashMap<_, _> = first.url.query_pairs().collect();
    assert_eq!(query["client_id"], "fixtureclient");
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["code_challenge"],
        sha256_base64url(&first.verifier).unwrap()
    );
    assert_ne!(first.verifier, second.verifier);
    assert!(!query.contains_key("client_secret"));
}
struct ConsoleMode(HANDLE, u32);
impl Drop for ConsoleMode {
    fn drop(&mut self) {
        unsafe {
            SetConsoleMode(self.0, self.1);
        }
    }
}

fn input(label: &str) -> Result<String> {
    let stdin = io::stdin();
    let mut mode = None;
    if stdin.is_terminal() {
        eprint!("{label}: ");
        io::stderr().flush()?;
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut flags = 0;
        if unsafe { GetConsoleMode(handle, &mut flags) } == 0
            || unsafe { SetConsoleMode(handle, flags & !ENABLE_ECHO_INPUT) } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        mode = Some(ConsoleMode(handle, flags));
    }
    let mut token = String::new();
    stdin.read_line(&mut token)?;
    if mode.is_some() {
        eprintln!();
    }
    Ok(token.trim().to_owned())
}

pub(crate) fn sha256_base64url(value: &str) -> Result<String> {
    let mut digest = [0; 32];
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            ptr::null(),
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
    Ok(URL_SAFE_NO_PAD.encode(digest))
}

pub struct Authorization {
    pub url: Url,
    client_id: String,
    redirect_uri: String,
    verifier: String,
}

pub fn authorization(id: &str) -> Result<Authorization> {
    authorization_with_redirect(id, SCREEN_REDIRECT)
}

fn authorization_with_redirect(id: &str, redirect: &str) -> Result<Authorization> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Text::InvalidClientId.into());
    }
    let verifier = format!("{}{}", unique_id()?, unique_id()?);
    let mut url = Url::parse("https://oauth.yandex.ru/authorize")?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", id),
        ("redirect_uri", redirect),
        (
            "scope",
            "cloud_api:disk.read cloud_api:disk.write cloud_api:disk.info",
        ),
        ("code_challenge_method", "S256"),
        ("code_challenge", &sha256_base64url(&verifier)?),
    ]);
    Ok(Authorization {
        url,
        client_id: id.into(),
        redirect_uri: redirect.into(),
        verifier,
    })
}

pub fn exchange(request: &Authorization, code: &str) -> Result<String> {
    if code.is_empty() {
        return Err(Text::EmptyCode.into());
    }
    #[derive(Deserialize)]
    struct Token {
        access_token: String,
    }
    let response = Client::builder()
        .https_only(true)
        .redirect(redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?
        .post("https://oauth.yandex.ru/token")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", request.client_id.as_str()),
            ("redirect_uri", request.redirect_uri.as_str()),
            ("code", code),
            ("code_verifier", request.verifier.as_str()),
        ])
        .send()?
        .error_for_status()?;
    Ok(response.json::<Token>()?.access_token)
}

fn open_in_browser(request: &Authorization, language: Language, message: Text) {
    println!("{}\n{}", language.text(message), request.url);
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            w!("open"),
            wide(request.url.as_str()).as_ptr(),
            ptr::null(),
            ptr::null(),
            1,
        );
    }
}

pub fn login_with_project(client_id: &str, language: Language) -> Result<()> {
    if !uses_browser_callback()? {
        return login(Some(client_id), language);
    }
    let login = BrowserLogin::new(client_id)?;
    open_in_browser(&login.request, language, Text::ApproveInBrowser);
    let (request, code) = login.receive(&std::sync::atomic::AtomicBool::new(false), language)?;
    save_for_console(&exchange(&request, &code)?, language)
}

pub fn login(client_id: Option<&str>, language: Language) -> Result<()> {
    let token = match client_id {
        Some(id) => {
            let request = authorization(id)?;
            open_in_browser(&request, language, Text::Authorize);
            exchange(&request, &input(language.text(Text::ConfirmationCode))?)?
        }
        None => input(language.text(Text::HiddenToken))?,
    };
    save_for_console(&token, language)
}

fn save_for_console(token: &str, language: Language) -> Result<()> {
    save(token)?;
    println!("{}", language.text(Text::TokenSaved));
    Ok(())
}

pub fn save(token: &str) -> Result<()> {
    let disk = Disk::new(token)?;
    disk.user()?;
    // Проверяем оба права до сохранения токена. Запрос ссылки не создаёт файл на Диске.
    disk.check_read_access()?;
    disk.check_write_access(&format!(
        "disk:/.yadclient-check-{}",
        crate::journal::unique_id()?
    ))?;
    write_secret(TARGET, "", token)
}

pub fn password_login(
    auth: &crate::provider::PasswordLogin,
    email: &str,
    language: Language,
) -> Result<()> {
    let password = input(language.text(Text::MailPassword))?;
    (auth.save)(email, &password)?;
    println!("{}", language.text(Text::MailSaved));
    Ok(())
}

pub fn save_mail(email: &str, password: &str) -> Result<()> {
    crate::mail::MailDisk::new(email, password)?.user()?;
    write_secret(MAIL_TARGET, email.trim(), password)
}

fn write_secret(target: *const u16, user: &str, secret: &str) -> Result<()> {
    let name = wide(user);
    let mut credential: CREDENTIALW = unsafe { mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = target.cast_mut();
    credential.UserName = name.as_ptr().cast_mut();
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    credential.CredentialBlob = secret.as_ptr().cast_mut();
    credential.CredentialBlobSize = secret.len().try_into()?;
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn read() -> Result<String> {
    if let Ok(token) = std::env::var("YADISK_TOKEN") {
        return Ok(token.trim().to_owned());
    }
    read_secret(TARGET, Text::LoginNeeded).map(|(_, secret)| secret)
}

pub fn read_mail() -> Result<(String, String)> {
    read_secret(MAIL_TARGET, Text::MailLoginNeeded)
}

fn read_secret(target: *const u16, missing: Text) -> Result<(String, String)> {
    let mut credential = ptr::null_mut();
    if unsafe { CredReadW(target, CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            Err(missing.into())
        } else {
            Err(error.into())
        };
    }
    let saved = unsafe { &*credential };
    let token = if saved.CredentialBlobSize == 0 {
        Err("Stored credential is empty".into())
    } else {
        let data = unsafe {
            slice::from_raw_parts(saved.CredentialBlob, saved.CredentialBlobSize as usize)
        };
        let user = if saved.UserName.is_null() {
            String::new()
        } else {
            unsafe { widestring::U16CStr::from_ptr_str(saved.UserName).to_string_lossy() }
        };
        str::from_utf8(data)
            .map(|secret| (user, secret.to_owned()))
            .map_err(Into::into)
    };
    unsafe {
        CredFree(credential.cast());
    }
    token
}

pub fn logout(provider: crate::Provider) -> Result<()> {
    let target = match provider {
        crate::Provider::Yandex => TARGET,
        crate::Provider::Mail => MAIL_TARGET,
    };
    if unsafe { CredDeleteW(target, CRED_TYPE_GENERIC, 0) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            return Err(error.into());
        }
    }
    Ok(())
}
