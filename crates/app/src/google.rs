//! Signing in with Google, for keeping notes in Google Drive (desktop app).
//!
//! The desktop app is an "installed app" to Google: it opens Google's
//! sign-in page in the system browser and listens on a random port of
//! `127.0.0.1` for Google to send the browser back with a one-time code
//! (the loopback flow, with PKCE so a code caught by another program is
//! useless). The code is swapped for a refresh token, kept in the app's
//! settings, and short-lived access tokens are made from it as needed.
//!
//! The only permission asked for is `drive.file`: the app sees the files it
//! made and nothing else in the person's Drive.
//!
//! The OAuth client (one per Google Cloud project, see the README) is built
//! in from `CLOWN_GOOGLE_CLIENT_ID` and `CLOWN_GOOGLE_CLIENT_SECRET` at
//! compile time; one entered on the sign-in screen (saved in the settings)
//! takes its place. Google's addresses can be pointed elsewhere for tests
//! with `CLOWN_GOOGLE_AUTH_URL`, `CLOWN_GOOGLE_TOKEN_URL` and
//! `CLOWN_GOOGLE_API_URL`.

// The browser sign-in is the desktop's: on Android Google Play services signs in.
#![cfg_attr(target_os = "android", allow(dead_code))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::Digest as _;

use crate::net;
use crate::page::{percent_decode, percent_encode};

/// The permission asked for: files this app created, nothing else.
pub const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

/// Settings holding an OAuth client entered on the sign-in screen.
pub const SETTING_CLIENT_ID: &str = "google_client_id";
pub const SETTING_CLIENT_SECRET: &str = "google_client_secret";

/// How long the browser has to come back with a code.
const SIGN_IN_TIME: Duration = Duration::from_secs(300);

fn endpoint(env: &str, default: &str) -> String {
    std::env::var(env).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned()).trim_end_matches('/').to_owned()
}

fn auth_url() -> String {
    endpoint("CLOWN_GOOGLE_AUTH_URL", "https://accounts.google.com/o/oauth2/v2/auth")
}

fn token_url() -> String {
    endpoint("CLOWN_GOOGLE_TOKEN_URL", "https://oauth2.googleapis.com/token")
}

/// Google's API host: Drive lives under `/drive/v3` and `/upload/drive/v3`.
pub fn api_url() -> String {
    endpoint("CLOWN_GOOGLE_API_URL", "https://www.googleapis.com")
}

/// A Google OAuth client of the "Desktop app" kind. Google documents its
/// secret as not confidential for installed apps, so it ships in the app.
#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    pub id: String,
    pub secret: String,
}

/// The client to sign in with: one entered on the sign-in screen, else the
/// one this build came with, else none.
pub fn client() -> Option<Client> {
    let saved = net::load_setting(SETTING_CLIENT_ID).map(|id| id.trim().to_owned()).filter(|id| !id.is_empty());
    match saved {
        Some(id) => Some(Client { id, secret: net::load_setting(SETTING_CLIENT_SECRET).unwrap_or_default().trim().to_owned() }),
        None => built_in(),
    }
}

/// The client this build came with.
pub fn built_in() -> Option<Client> {
    let id = option_env!("CLOWN_GOOGLE_CLIENT_ID").filter(|id| !id.is_empty())?;
    Some(Client { id: id.to_owned(), secret: option_env!("CLOWN_GOOGLE_CLIENT_SECRET").unwrap_or_default().to_owned() })
}

/// Where Drive's access tokens come from.
#[derive(Clone, Debug)]
pub enum Grant {
    /// The desktop app: an installed-app client and the refresh token its
    /// browser sign-in gave.
    Refresh { client: Client, token: String },
    /// Android: Google Play services hands out tokens for this account (its
    /// address; empty before the first sign-in has said whose it is).
    #[cfg(target_os = "android")]
    Phone { email: String },
}

/// How long a token from Play services is used: Google's last an hour, and
/// Play services hands out the same one until then.
#[cfg(target_os = "android")]
const PHONE_TOKEN_LIFE: Duration = Duration::from_secs(45 * 60);

impl Grant {
    /// A fresh access token and when to stop using it. `stale` is one Drive
    /// turned down, which Play services must forget before handing out
    /// another.
    pub fn access_token(&self, stale: Option<&str>) -> Result<(String, Instant), AuthError> {
        match self {
            Grant::Refresh { client, token } => {
                let _ = stale;
                refresh(client, token)
            }
            #[cfg(target_os = "android")]
            Grant::Phone { email } => {
                use crate::google_android::{self as phone, Failure};
                if let Some(stale) = stale {
                    phone::clear_token(stale);
                }
                match phone::authorize(Some(email).filter(|e| !e.is_empty()).map(String::as_str), false) {
                    Ok(token) => Ok((token, Instant::now() + PHONE_TOKEN_LIFE)),
                    Err(Failure::NeedsSignIn) => Err(AuthError::Revoked),
                    Err(failure) => Err(AuthError::Other(failure.to_string())),
                }
            }
        }
    }
}

/// What a finished sign-in gives.
#[derive(Clone, Debug)]
pub struct Tokens {
    pub access: String,
    pub expires: Instant,
    pub refresh: String,
}

#[derive(Debug, PartialEq)]
pub enum AuthError {
    /// Google no longer accepts the refresh token: the person revoked the
    /// app's access, changed their password, or the token expired.
    Revoked,
    Other(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Revoked => f.write_str("Google no longer accepts this sign-in"),
            AuthError::Other(message) => f.write_str(message),
        }
    }
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 3);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..chunk.len() + 1 {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    base64url(&bytes)
}

/// The PKCE challenge for a verifier.
fn challenge(verifier: &str) -> String {
    base64url(&sha2::Sha256::digest(verifier.as_bytes()))
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into()
}

/// POSTs a form to Google's token endpoint.
fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<(u16, String), String> {
    let body = fields.iter().map(|(k, v)| format!("{k}={}", percent_encode(v))).collect::<Vec<_>>().join("&");
    let request = ureq::http::Request::builder()
        .method("POST")
        .uri(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .map_err(|e| e.to_string())?;
    let mut response = agent().run(request).map_err(|e| format!("Could not reach Google: {e}"))?;
    let status = response.status().as_u16();
    Ok((status, response.body_mut().read_to_string().map_err(|e| e.to_string())?))
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: Option<String>,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
    scope: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

impl TokenAnswer {
    fn parse(status: u16, text: &str) -> Result<Self, AuthError> {
        let answer: TokenAnswer = serde_json::from_str(text)
            .map_err(|_| AuthError::Other(format!("Google answered with status {status}.")))?;
        match answer.error.as_deref() {
            None if answer.access_token.is_some() => Ok(answer),
            Some("invalid_grant") => Err(AuthError::Revoked),
            _ => Err(AuthError::Other(format!(
                "Google refused the sign-in: {}",
                answer.error_description.or(answer.error).unwrap_or_else(|| format!("status {status}"))
            ))),
        }
    }

    fn expires(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.expires_in.unwrap_or(3600))
    }
}

/// A fresh access token from a refresh token.
pub fn refresh(client: &Client, refresh_token: &str) -> Result<(String, Instant), AuthError> {
    let (status, text) = post_form(&token_url(), &[
        ("client_id", &client.id),
        ("client_secret", &client.secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ])
    .map_err(AuthError::Other)?;
    let answer = TokenAnswer::parse(status, &text)?;
    let expires = answer.expires();
    Ok((answer.access_token.unwrap_or_default(), expires))
}

/// Tells Google to forget a sign-in (best effort, when signing out).
pub fn revoke(token: &str) {
    let url = endpoint("CLOWN_GOOGLE_REVOKE_URL", "https://oauth2.googleapis.com/revoke");
    if let Err(e) = post_form(&url, &[("token", token)]) {
        log::warn!("could not revoke the Google sign-in: {e}");
    }
}

/// A sign-in under way: the browser has (or is about to have) Google's page
/// open, and this waits for it to come back to the loopback address.
pub struct SignIn {
    listener: TcpListener,
    client: Client,
    verifier: String,
    state: String,
    redirect: String,
    /// The address to open in the browser.
    pub url: String,
}

impl SignIn {
    pub fn start(client: Client) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Could not listen for Google's answer: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let redirect = format!("http://127.0.0.1:{port}");
        let (verifier, state) = (random_token(), random_token());
        let url = format!(
            "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256&state={}&access_type=offline&prompt=consent",
            auth_url(),
            percent_encode(&client.id),
            percent_encode(&redirect),
            percent_encode(SCOPE),
            challenge(&verifier),
            state,
        );
        Ok(Self { listener, client, verifier, state, redirect, url })
    }

    /// Waits up to five minutes for the browser, then swaps the code for
    /// tokens. Gives up early once `cancel` is set.
    pub fn wait(self, cancel: &AtomicBool) -> Result<Tokens, String> {
        let deadline = Instant::now() + SIGN_IN_TIME;
        let code = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("The sign-in was cancelled.".into());
            }
            if Instant::now() > deadline {
                return Err("The sign-in with Google took too long; try again.".into());
            }
            match self.listener.accept() {
                Ok((stream, _)) => match self.answer(stream) {
                    Some(Ok(code)) => break code,
                    Some(Err(e)) => return Err(e),
                    None => continue,
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(format!("Could not listen for Google's answer: {e}")),
            }
        };
        let (status, text) = post_form(&token_url(), &[
            ("code", &code),
            ("client_id", &self.client.id),
            ("client_secret", &self.client.secret),
            ("redirect_uri", &self.redirect),
            ("grant_type", "authorization_code"),
            ("code_verifier", &self.verifier),
        ])?;
        let answer = TokenAnswer::parse(status, &text).map_err(|e| e.to_string())?;
        // Google lets people untick permissions on its consent page.
        if answer.scope.as_deref().is_some_and(|scope| !scope.split(' ').any(|s| s == SCOPE)) {
            return Err("ClownNotes needs to keep its files in your Google Drive. Sign in again and leave that permission ticked.".into());
        }
        let expires = answer.expires();
        let refresh = answer.refresh_token.ok_or("Google gave no lasting sign-in; try again.")?;
        Ok(Tokens { access: answer.access_token.unwrap_or_default(), expires, refresh })
    }

    /// Reads one request from the browser and answers it. `None` for
    /// requests that are not Google's answer (a favicon, a stray visit).
    fn answer(&self, mut stream: TcpStream) -> Option<Result<String, String>> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).ok()?;
        let target = line.split_whitespace().nth(1)?;
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or_default();
        let param = |name: &str| {
            query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=').map(percent_decode))
        };
        let outcome = if param("state").as_deref() != Some(self.state.as_str()) {
            None
        } else if let Some(code) = param("code") {
            Some(Ok(code))
        } else {
            Some(Err(match param("error").as_deref() {
                Some("access_denied") => "The sign-in with Google was cancelled.".to_owned(),
                Some(error) => format!("Google refused the sign-in: {error}"),
                None => "Google sent the browser back without a sign-in.".to_owned(),
            }))
        };
        let (status, text) = match &outcome {
            None => ("404 Not Found", "Nothing here."),
            Some(Ok(_)) => ("200 OK", "Signed in. You can close this tab and go back to ClownNotes."),
            Some(Err(_)) => ("200 OK", "The sign-in did not finish. You can close this tab and try again in ClownNotes."),
        };
        let page = format!(
            "<!doctype html><meta charset=utf-8><title>ClownNotes</title><body style=\"font-family:sans-serif;margin:3em\"><p>{text}</p>"
        );
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_unpadded_base64url_of_sha256() {
        // Computed with Python: base64.urlsafe_b64encode(sha256(v)).rstrip(b"=")
        assert_eq!(challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r7wW1gFWFOEjXk"), "bwWFMyPfdG9qreDhH2lmftFx_dFeLDalzcT1gb_j68g");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
    }

    #[test]
    fn the_browser_coming_back_gives_the_code() {
        let client = Client { id: "id".into(), secret: "s".into() };
        let sign_in = SignIn::start(client).unwrap();
        assert!(sign_in.url.contains("code_challenge_method=S256") && sign_in.url.contains("access_type=offline"));
        let address = sign_in.redirect.trim_start_matches("http://").to_owned();
        let state = sign_in.state.clone();
        let visit = |target: String| {
            let address = address.clone();
            std::thread::spawn(move || {
                let mut stream = TcpStream::connect(address).unwrap();
                write!(stream, "GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut answer = String::new();
                let _ = std::io::Read::read_to_string(&mut stream, &mut answer);
                answer
            })
        };
        // A stray request is answered and ignored; a wrong state too.
        let stray = visit("/favicon.ico".into());
        let wrong = visit("/?state=nope&code=x".into());
        let right = visit(format!("/?state={state}&code=4%2Fabc"));
        let mut codes = Vec::new();
        for _ in 0..3 {
            loop {
                if let Ok((stream, _)) = sign_in.listener.accept() {
                    if let Some(code) = sign_in.answer(stream) {
                        codes.push(code);
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(stray.join().unwrap().starts_with("HTTP/1.1 404"));
        assert!(wrong.join().unwrap().starts_with("HTTP/1.1 404"));
        assert!(right.join().unwrap().contains("Signed in."));
        assert_eq!(codes, [Ok("4/abc".to_owned())]);
    }

    #[test]
    fn token_errors_are_told_apart() {
        assert_eq!(TokenAnswer::parse(400, r#"{"error":"invalid_grant"}"#).err(), Some(AuthError::Revoked));
        assert!(matches!(TokenAnswer::parse(500, "oops"), Err(AuthError::Other(_))));
        let ok = TokenAnswer::parse(200, r#"{"access_token":"a","expires_in":10}"#).unwrap();
        assert_eq!(ok.access_token.as_deref(), Some("a"));
    }
}
