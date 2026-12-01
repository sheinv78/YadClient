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

#[cfg(test)]
#[test]
fn pkce_matches_rfc_7636_example() {
    assert_eq!(
        challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").unwrap(),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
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

fn challenge(verifier: &str) -> Result<String> {
    let mut digest = [0; 32];
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            ptr::null(),
            0,
            verifier.as_ptr(),
            verifier.len() as u32,
            digest.as_mut_ptr(),
            32,
        )
    };
    if status < 0 {
        return Err(format!("PKCE hash error 0x{status:08X}").into());
    }
    Ok(URL_SAFE_NO_PAD.encode(digest))
}

pub struct Authorization {
    pub url: Url,
    client_id: String,
    verifier: String,
}

pub fn authorization(id: &str) -> Result<Authorization> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Text::InvalidClientId.into());
    }
    let verifier = format!("{}{}", unique_id()?, unique_id()?);
    let mut url = Url::parse("https://oauth.yandex.ru/authorize")?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", id),
        ("redirect_uri", "https://oauth.yandex.ru/verification_code"),
        (
            "scope",
            "cloud_api:disk.read cloud_api:disk.write cloud_api:disk.info",
        ),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge(&verifier)?),
    ]);
    Ok(Authorization {
        url,
        client_id: id.into(),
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
            ("code", code),
            ("code_verifier", request.verifier.as_str()),
        ])
        .send()?
        .error_for_status()?;
    Ok(response.json::<Token>()?.access_token)
}

pub fn login(client_id: Option<&str>, language: Language) -> Result<()> {
    let token = match client_id {
        Some(id) => {
            let request = authorization(id)?;
            println!("{}\n{}", language.text(Text::Authorize), request.url);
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
            exchange(&request, &input(language.text(Text::ConfirmationCode))?)?
        }
        None => input(language.text(Text::HiddenToken))?,
    };
    save(&token)?;
    println!("{}", language.text(Text::TokenSaved));
    Ok(())
}

pub fn save(token: &str) -> Result<()> {
    let disk = Disk::new(token)?;
    disk.account_id()?;
    // Проверяем оба права до сохранения токена. Запрос ссылки не создаёт файл на Диске.
    disk.check_read_access()?;
    disk.check_write_access(&format!(
        "disk:/.yadclient-check-{}",
        crate::journal::unique_id()?
    ))?;
    let mut credential: CREDENTIALW = unsafe { mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = TARGET.cast_mut();
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    credential.CredentialBlob = token.as_ptr().cast_mut();
    credential.CredentialBlobSize = token.len().try_into()?;
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn read() -> Result<String> {
    if let Ok(token) = std::env::var("YADISK_TOKEN") {
        return Ok(token.trim().to_owned());
    }
    let mut credential = ptr::null_mut();
    if unsafe { CredReadW(TARGET, CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            Err(Text::LoginNeeded.into())
        } else {
            Err(error.into())
        };
    }
    let saved = unsafe { &*credential };
    let token = if saved.CredentialBlobSize == 0 {
        Err("Stored token is empty".into())
    } else {
        let data = unsafe {
            slice::from_raw_parts(saved.CredentialBlob, saved.CredentialBlobSize as usize)
        };
        str::from_utf8(data).map(str::to_owned).map_err(Into::into)
    };
    unsafe {
        CredFree(credential.cast());
    }
    token
}

pub fn logout() -> Result<()> {
    if unsafe { CredDeleteW(TARGET, CRED_TYPE_GENERIC, 0) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            return Err(error.into());
        }
    }
    Ok(())
}
