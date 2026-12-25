//! Signing in: OAuth 2 authorization code flow with PKCE. The browser of the system asks for
//! the password and comes back to a one-time listener on the loopback interface.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::http::{Http, Request};
use super::{encode, now, Account, Endpoints, Error, Kind, Result};

pub const SIGN_IN_AGAIN: &str = "Přihlášení vypršelo nebo bylo odvoláno; přihlaste účet znovu v nabídce Cloudové účty";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Tokens {
    pub access: String,
    /// Unix time.
    pub expires: i64,
    pub refresh: String,
}

pub struct Config {
    auth_url: String,
    token_url: String,
    client_id: String,
    client_secret: String,
    scopes: &'static str,
    /// Microsoft registers `localhost`, Google prefers the address.
    redirect_host: &'static str,
    extra: &'static str,
}

impl Config {
    pub fn new(account: &Account, endpoints: &Endpoints) -> Config {
        match account.kind {
            Kind::OneDrive => {
                let tenant = if account.tenant.is_empty() { "common" } else { &account.tenant };
                let base = format!("{}/{}/oauth2/v2.0", endpoints.microsoft_login, encode(tenant));
                Config {
                    auth_url: format!("{base}/authorize"),
                    token_url: format!("{base}/token"),
                    client_id: account.client_id.clone(),
                    client_secret: String::new(),
                    scopes: "Files.ReadWrite.All offline_access User.Read",
                    redirect_host: "localhost",
                    extra: "&prompt=select_account",
                }
            }
            Kind::GoogleDrive => Config {
                auth_url: endpoints.google_auth.clone(),
                token_url: endpoints.google_token.clone(),
                client_id: account.client_id.clone(),
                client_secret: account.client_secret.clone(),
                scopes: "https://www.googleapis.com/auth/drive",
                redirect_host: "127.0.0.1",
                extra: "&access_type=offline&prompt=consent",
            },
            Kind::Sftp | Kind::Smb => unreachable!("servers have no accounts"),
        }
    }

    fn request(&self, http: &dyn Http, parameters: &[(&str, &str)], refresh: &str, cancel: &AtomicBool) -> Result<Tokens> {
        let mut form = format!("client_id={}", encode(&self.client_id));
        if !self.client_secret.is_empty() {
            form += &format!("&client_secret={}", encode(&self.client_secret));
        }
        for (name, value) in parameters {
            form += &format!("&{name}={}", encode(value));
        }
        let mut request = Request::new("POST", self.token_url.as_str());
        request.headers.push(("Content-Type", "application/x-www-form-urlencoded".to_owned()));
        let request = Request { body: Some(form.as_bytes()), ..request };
        let response = http.send(&request, None, cancel, &mut |_| {})?;
        let answer: Value = serde_json::from_slice(&response.body).unwrap_or_default();
        if !response.is_success() {
            if answer["error"] == "invalid_grant" {
                return Err(Error::Status(401, SIGN_IN_AGAIN.to_owned()));
            }
            let reason = ["error_description", "error"].iter().find_map(|key| answer[key].as_str()).map(str::to_owned);
            let reason = reason.unwrap_or_else(|| format!("HTTP {}", response.status));
            let reason = reason.lines().next().unwrap_or_default();
            return Err(Error::Status(response.status, format!("Přihlášení selhalo: {reason}")));
        }
        let access = answer["access_token"].as_str().filter(|token| !token.is_empty());
        Ok(Tokens {
            access: access.ok_or_else(|| Error::Other("Služba neposlala přístupový token.".to_owned()))?.to_owned(),
            expires: now() + answer["expires_in"].as_i64().unwrap_or(3600),
            // Google sends it only once, Microsoft a new one every time.
            refresh: answer["refresh_token"].as_str().unwrap_or(refresh).to_owned(),
        })
    }

    pub fn refresh(&self, http: &dyn Http, refresh: &str, cancel: &AtomicBool) -> Result<Tokens> {
        let parameters = [("grant_type", "refresh_token"), ("refresh_token", refresh), ("scope", self.scopes)];
        self.request(http, &parameters, refresh, cancel)
    }
}

/// URL-safe base64 without padding.
pub fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for chunk in data.chunks(3) {
        let bits = chunk.iter().enumerate().fold(0u32, |bits, (at, byte)| bits | u32::from(*byte) << (16 - 8 * at));
        for digit in 0..=chunk.len() {
            text.push(DIGITS[(bits >> (18 - 6 * digit) & 63) as usize] as char);
        }
    }
    text
}

pub fn challenge(verifier: &str) -> String {
    base64(&Sha256::digest(verifier.as_bytes()))
}

fn random(length: usize) -> Result<String> {
    let mut data = vec![0; length];
    getrandom::fill(&mut data).map_err(|error| Error::Other(format!("Systém nedal náhodná čísla: {error}")))?;
    Ok(base64(&data))
}

/// A sign-in that waits for the browser. Dropping it closes the listener.
pub struct SignIn {
    config: Config,
    /// What to open in the browser.
    pub url: String,
    listeners: Vec<TcpListener>,
    redirect: String,
    verifier: String,
    state: String,
}

impl SignIn {
    pub fn start(config: Config) -> Result<SignIn> {
        let failed = |error: std::io::Error| Error::Other(format!("Nelze čekat na odpověď prohlížeče: {error}"));
        let listener = TcpListener::bind("127.0.0.1:0").map_err(failed)?;
        let port = listener.local_addr().map_err(failed)?.port();
        let mut listeners = vec![listener];
        // The browser may take "localhost" for the IPv6 loopback.
        listeners.extend(TcpListener::bind(("::1", port)));
        for listener in &listeners {
            listener.set_nonblocking(true).map_err(failed)?;
        }
        let (verifier, state) = (random(48)?, random(16)?);
        let redirect = format!("http://{}:{port}", config.redirect_host);
        let url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={state}&code_challenge={}&code_challenge_method=S256{}",
            config.auth_url,
            encode(&config.client_id),
            encode(&redirect),
            encode(config.scopes),
            challenge(&verifier),
            config.extra,
        );
        Ok(SignIn { config, url, listeners, redirect, verifier, state })
    }

    /// Blocks until the browser comes back.
    pub fn finish(self, http: &dyn Http, timeout: Duration, cancel: &AtomicBool) -> Result<Tokens> {
        let started = Instant::now();
        let code = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if started.elapsed() > timeout {
                return Err(Error::Other("Přihlášení nebylo dokončeno včas.".to_owned()));
            }
            let accepted = self.listeners.iter().find_map(|listener| listener.accept().ok());
            match accepted {
                Some((stream, _)) => {
                    if let Some(result) = self.answer(stream) {
                        break result?;
                    }
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let parameters = [
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", self.redirect.as_str()),
            ("code_verifier", self.verifier.as_str()),
        ];
        let tokens = self.config.request(http, &parameters, "", cancel)?;
        if tokens.refresh.is_empty() {
            return Err(Error::Other("Služba nepovolila trvalé přihlášení (chybí refresh token).".to_owned()));
        }
        Ok(tokens)
    }

    /// The code from the browser; `None` for requests that do not belong to this sign-in.
    fn answer(&self, mut stream: TcpStream) -> Option<Result<String>> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut head = Vec::new();
        let mut buffer = [0; 4096];
        while head.len() < 64 * 1024 && !head.windows(4).any(|end| end == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(length) if length > 0 => head.extend_from_slice(&buffer[..length]),
                _ => break,
            }
        }
        let head = String::from_utf8_lossy(&head);
        let target = head.split(' ').nth(1).unwrap_or_default();
        let query = target.split_once('?').map_or("", |(_, query)| query);
        let value = |wanted: &str| {
            let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
            pairs.find(|(name, _)| *name == wanted).map(|(_, value)| decode(value))
        };
        let (title, text, result) = if value("state").as_deref() != Some(self.state.as_str()) {
            ("Salamander RS", "Tato stránka slouží jen k dokončení přihlášení.".to_owned(), None)
        } else if let Some(code) = value("code") {
            ("Přihlášení dokončeno", "Vraťte se do aplikace Salamander RS.".to_owned(), Some(Ok(code)))
        } else {
            let reason = value("error_description").or_else(|| value("error")).unwrap_or_else(|| "neznámá chyba".to_owned());
            ("Přihlášení se nezdařilo", reason.clone(), Some(Err(Error::Other(format!("Přihlášení se nezdařilo: {reason}")))))
        };
        let text = text.replace('&', "&amp;").replace('<', "&lt;");
        let page = format!(
            "<!doctype html><html lang=\"cs\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
             <title>Salamander RS</title><body style=\"font-family:sans-serif;margin:3em\"><h2>{title}</h2><p>{text}</p></html>"
        );
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        result
    }
}

/// Decodes a value of a form or a query.
pub fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes.get(at + 1..at + 3).and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                at += 2;
            }
            (b'+', _) => decoded.push(b' '),
            (byte, _) => decoded.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Authorized requests of one account.
pub struct Session {
    http: std::sync::Arc<dyn Http>,
    config: Config,
    tokens: std::sync::Mutex<Tokens>,
    /// Stores refreshed tokens.
    changed: Box<dyn Fn(&Tokens) + Send + Sync>,
    identity: std::sync::OnceLock<String>,
}

fn origin(url: &str) -> &str {
    let host = url.find("://").map_or(0, |at| at + 3);
    &url[..url[host..].find(['/', '?', '#']).map_or(url.len(), |end| host + end)]
}

impl Session {
    pub fn new(
        http: std::sync::Arc<dyn Http>,
        config: Config,
        tokens: Tokens,
        changed: Box<dyn Fn(&Tokens) + Send + Sync>,
    ) -> Session {
        Session { http, config, tokens: tokens.into(), changed, identity: Default::default() }
    }

    /// `rejected` is a token the service has refused.
    fn access(&self, rejected: Option<&str>, cancel: &AtomicBool) -> Result<String> {
        let mut tokens = self.tokens.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if tokens.expires - 60 < now() || rejected == Some(tokens.access.as_str()) {
            if tokens.refresh.is_empty() {
                return Err(Error::Status(401, SIGN_IN_AGAIN.to_owned()));
            }
            *tokens = self.config.refresh(&*self.http, &tokens.refresh, cancel)?;
            (self.changed)(&tokens);
        }
        Ok(tokens.access.clone())
    }

    /// Sends a request with (`authorized`) or without the token; any status is a success.
    pub fn send(
        &self,
        mut request: Request,
        authorized: bool,
        output: Option<&Path>,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<super::http::Response> {
        let mut rejected: Option<String> = None;
        let mut authorized = authorized;
        let (mut waits, mut redirects) = (0, 0);
        let headers = std::mem::take(&mut request.headers);
        loop {
            request.headers = headers.clone();
            let token = if authorized { Some(self.access(rejected.as_deref(), cancel)?) } else { None };
            if let Some(token) = &token {
                request.headers.push(("Authorization", format!("Bearer {token}")));
            }
            let response = self.http.send(&request, output, cancel, progress)?;
            match response.status {
                401 if token.is_some() && rejected.is_none() => rejected = token,
                429 | 503 if waits < 3 => {
                    let asked = response.header(super::http::Header::RetryAfter).and_then(|text| text.parse().ok());
                    let wait = Duration::from_secs(asked.unwrap_or(1u64 << waits).clamp(1, 30));
                    waits += 1;
                    let started = Instant::now();
                    while started.elapsed() < wait {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(Error::Cancelled);
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                301 | 302 | 303 | 307 | 308 if request.method == "GET" && redirects < 5 => {
                    let Some(target) = response.header(super::http::Header::Location) else { return Ok(response) };
                    redirects += 1;
                    let target = if target.starts_with('/') { format!("{}{target}", origin(&request.url)) } else { target.to_owned() };
                    // The address of the data carries its own permission; the token is for the service only.
                    authorized &= origin(&target) == origin(&request.url);
                    request.url = target;
                }
                _ => return Ok(response),
            }
        }
    }

    /// The JSON of a successful answer.
    pub fn json(&self, request: Request, cancel: &AtomicBool) -> Result<Value> {
        let response = self.send(request, true, None, cancel, &mut |_| {})?;
        check(&response)?;
        if response.body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&response.body).map_err(|_| Error::Other("služba poslala nečekanou odpověď".to_owned()))
    }

    /// The id in the answer from `url`, asked for only once.
    pub fn identity(&self, url: String, cancel: &AtomicBool) -> Result<String> {
        if let Some(known) = self.identity.get() {
            return Ok(known.clone());
        }
        let answer = self.json(Request::new("GET", url), cancel)?;
        match answer["id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => Ok(self.identity.get_or_init(|| id.to_owned()).clone()),
            None => super::other("služba poslala nečekanou odpověď"),
        }
    }

    /// Follows only addresses of the same service, because they get the token.
    pub fn same_service(&self, url: &str, base: &str) -> bool {
        origin(url) == origin(base)
    }
}

/// Turns an unsuccessful answer into a readable error.
pub fn check(response: &super::http::Response) -> Result<()> {
    if response.is_success() {
        return Ok(());
    }
    let answer: Value = serde_json::from_slice(&response.body).unwrap_or_default();
    let detail = answer["error"]["message"].as_str().or_else(|| answer["error"].as_str());
    let message = match response.status {
        401 => SIGN_IN_AGAIN.to_owned(),
        403 => format!("přístup odepřen{}", detail.map(|detail| format!(" ({detail})")).unwrap_or_default()),
        404 => "neexistuje".to_owned(),
        409 | 412 => "cíl již existuje nebo se mezitím změnil".to_owned(),
        507 => "v cloudu není dost místa".to_owned(),
        status => detail.map_or_else(|| format!("HTTP {status}"), str::to_owned),
    };
    Err(Error::Status(response.status, message))
}
