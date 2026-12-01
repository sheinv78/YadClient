use super::{Authorization, authorization_with_redirect};
use crate::{
    Result,
    i18n::{Language, Text},
    journal::unique_id,
};
use reqwest::Url;
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub(super) const REDIRECT_URI: &str = "http://127.0.0.1:38651/oauth/callback";
const CALLBACK_PATH: &str = "/oauth/callback";

pub struct BrowserLogin {
    pub request: Authorization,
    listener: TcpListener,
    state: String,
}

impl BrowserLogin {
    pub fn new(client_id: &str) -> Result<Self> {
        let port = Url::parse(REDIRECT_URI)?
            .port()
            .expect("fixed OAuth callback port");
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                return Err(Text::LoginPortBusy.into());
            }
            result => result?,
        };
        Self::with_listener(client_id, listener)
    }

    fn with_listener(client_id: &str, listener: TcpListener) -> Result<Self> {
        listener.set_nonblocking(true)?;
        let state = unique_id()?;
        let redirect = format!("http://{}{CALLBACK_PATH}", listener.local_addr()?);
        let mut request = authorization_with_redirect(client_id, &redirect)?;
        request.url.query_pairs_mut().append_pair("state", &state);
        Ok(Self {
            request,
            listener,
            state,
        })
    }

    pub fn receive(
        self,
        cancelled: &AtomicBool,
        language: Language,
    ) -> Result<(Authorization, String)> {
        let expires = Instant::now() + Duration::from_secs(600);
        let address = self.listener.local_addr()?;
        while !cancelled.load(Ordering::Relaxed) {
            if Instant::now() >= expires {
                return Err(Text::LoginExpired.into());
            }
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    if let Some(result) =
                        handle_request(&mut stream, address, &self.state, language)
                    {
                        return Ok((self.request, result?));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(75))
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(Text::LoginCancelled.into())
    }
}

// Посторонний запрос (например, за favicon) не завершает ожидание ответа от Яндекса.
fn handle_request(
    stream: &mut TcpStream,
    address: SocketAddr,
    state: &str,
    language: Language,
) -> Option<Result<String>> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buffer = [0; 8192];
    let mut used = 0;
    while used < buffer.len() && Instant::now() < deadline {
        let read = stream.read(&mut buffer[used..]).ok()?;
        if read == 0 {
            return None;
        }
        used += read;
        if let Some(end) = buffer[..used]
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            let header = std::str::from_utf8(&buffer[..end]).ok()?;
            let result = parse_callback(header, address, state);
            let (status, body) = if result.is_some() {
                ("200 OK", language.text(Text::BrowserReturn))
            } else {
                ("404 Not Found", "Not found")
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            return result;
        }
    }
    None
}

fn parse_callback(
    header: &str,
    address: SocketAddr,
    expected_state: &str,
) -> Option<Result<String>> {
    let mut lines = header.split("\r\n");
    let mut request = lines.next()?.split_ascii_whitespace();
    if request.next()? != "GET" {
        return None;
    }
    let target = request.next()?;
    if !matches!(request.next()?, "HTTP/1.1" | "HTTP/1.0") || request.next().is_some() {
        return None;
    }
    if target.split_once('?')?.0 != CALLBACK_PATH {
        return None;
    }
    let expected_host = address.to_string();
    let mut hosts = lines
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"));
    if hosts.next()?.1.trim() != expected_host || hosts.next().is_some() {
        return None;
    }
    let url = Url::parse(&format!("http://{address}{target}")).ok()?;
    let mut state = None;
    let mut code = None;
    let mut error = None;
    for (key, value) in url.query_pairs() {
        let field = match key.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if value.is_empty() || field.replace(value).is_some() {
            return None;
        }
    }
    if state.as_deref() != Some(expected_state) {
        return None;
    }
    match (code, error.as_deref()) {
        (Some(code), None) => Some(Ok(code.into_owned())),
        (None, Some("access_denied")) => Some(Err(Text::LoginCancelled.into())),
        (None, Some(_)) => Some(Err(Text::SignInFailed.into())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_requires_the_registered_path_host_and_one_matching_state() {
        let address: SocketAddr = "127.0.0.1:38651".parse().unwrap();
        let parse = |path: &str, host: &str| {
            parse_callback(
                &format!("GET {path} HTTP/1.1\r\nHost: {host}"),
                address,
                "expected",
            )
        };
        let host = address.to_string();
        for path in [
            "/?state=expected&code=test",
            "/oauth/callback?state=other&code=test",
            "/oauth/callback?code=test",
            "/oauth/callback?state=expected&state=expected&code=test",
            "/oauth/callback?state=expected&code=test&error=access_denied",
        ] {
            assert!(parse(path, &host).is_none());
        }
        let path = "/oauth/callback?code=example&state=expected";
        assert!(parse(path, "example.org").is_none());
        assert_eq!(parse(path, &host).unwrap().unwrap(), "example");
        assert!(
            parse("/oauth/callback?error=access_denied&state=expected", &host)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn cancelled_sign_in_closes_the_callback_without_a_browser() -> Result<()> {
        let login = BrowserLogin::with_listener(
            "fixtureclient",
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        )?;
        let address = login.listener.local_addr()?;
        assert!(login.receive(&AtomicBool::new(true), Language::En).is_err());
        assert!(TcpStream::connect(address).is_err());
        Ok(())
    }

    #[test]
    fn browser_callback_returns_the_code_and_releases_the_listener() -> Result<()> {
        let login = BrowserLogin::with_listener(
            "fixtureclient",
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?,
        )?;
        let address = login.listener.local_addr()?;
        let query: std::collections::HashMap<_, _> = login.request.url.query_pairs().collect();
        assert_eq!(
            query["redirect_uri"],
            format!("http://{address}{CALLBACK_PATH}")
        );
        let state = query["state"].to_string();
        let worker = thread::spawn(move || {
            login
                .receive(&AtomicBool::new(false), Language::En)
                .map(|(_, code)| code)
        });
        let mut browser = TcpStream::connect(address)?;
        browser.set_read_timeout(Some(Duration::from_secs(3)))?;
        write!(
            browser,
            "GET {CALLBACK_PATH}?state={state}&code=example HTTP/1.1\r\nHost: {address}\r\n\r\n"
        )?;
        let mut response = String::new();
        browser.read_to_string(&mut response)?;
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(worker.join().unwrap()?, "example");
        assert!(TcpStream::connect(address).is_err());
        Ok(())
    }
}
