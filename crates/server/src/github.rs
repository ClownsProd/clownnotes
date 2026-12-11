//! Signing in with GitHub, when the server is configured for it.
//!
//! There is no sign-up: a GitHub account only signs in to the ClownNotes
//! account it was linked to, and people link their own from the account
//! menu after signing in with their password. Passwords stay, so unlinking
//! never locks anyone out.
//!
//! The flow is OAuth's authorization-code flow, in steps kept in the
//! `oauth_states` table (see [`crate::store::OAuthState`]):
//!
//! 1. `GET /api/auth/github/start?return=<client address>` (a browser) or
//!    `?poll=<sha256 of a secret>` (the desktop app) stores a random state
//!    and sends the browser to GitHub. The return address must belong to an
//!    allowed origin; without that check a crafted link could send someone's
//!    sign-in to another site.
//! 2. GitHub sends the browser to `GET /api/auth/github/callback`, where the
//!    server swaps the code for the account's id and login.
//! 3. A browser is sent to `<return>#/auth/github?ticket=…` and swaps the
//!    one-time ticket for a session with `POST /api/auth/github/finish`, so
//!    the session token never appears in an address. The desktop app polls
//!    `POST /api/auth/github/poll` with its secret until the sign-in ends.
//!
//! Linking (`POST /api/me/github/link`) uses the same callback with a state
//! that carries the signed-in user.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use clown_core::{GithubFinishRequest, GithubLinkRequest, GithubLinkResponse, GithubPollRequest, LoginResponse, User};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::auth::SignedIn;
use crate::error::{AppError, AppResult};
use crate::store::{OAuthState, now_ms};

/// How long someone has to approve at GitHub.
const STATE_TTL_MS: i64 = 10 * 60 * 1000;
/// How long a finished sign-in waits to be picked up.
const HANDOVER_TTL_MS: i64 = 2 * 60 * 1000;

const NOT_LINKED: &str = "This GitHub account is not linked to a ClownNotes account. \
    Sign in with your password, then link it from the account menu.";

/// The server's GitHub settings, from the environment.
#[derive(Clone, Debug)]
pub struct GithubConfig {
    pub client_id: String,
    pub client_secret: String,
    /// Where this server is reached, without a trailing slash.
    pub public_url: String,
    /// Origins of browser clients hosted elsewhere that may get a sign-in.
    pub client_origins: Vec<String>,
    /// GitHub's site (`https://github.com`, or a GitHub Enterprise Server).
    pub web_url: String,
    /// GitHub's API (`https://api.github.com`, or `<site>/api/v3`).
    pub api_url: String,
}

impl GithubConfig {
    /// Reads `CLOWN_GITHUB_CLIENT_ID`, `CLOWN_GITHUB_CLIENT_SECRET`,
    /// `CLOWN_PUBLIC_URL`, `CLOWN_CLIENT_ORIGINS` and, for GitHub Enterprise
    /// Server, `CLOWN_GITHUB_URL` and `CLOWN_GITHUB_API_URL` through `get`.
    /// GitHub is off (`Ok(None)`) unless both credentials are set; then the
    /// public address is required.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let (Some(client_id), Some(client_secret)) = (get("CLOWN_GITHUB_CLIENT_ID"), get("CLOWN_GITHUB_CLIENT_SECRET"))
        else {
            return Ok(None);
        };
        let public_url = get("CLOWN_PUBLIC_URL")
            .ok_or("GitHub sign-in needs CLOWN_PUBLIC_URL, the server's public address")?
            .trim_end_matches('/')
            .to_owned();
        if origin(&public_url).is_none() {
            return Err(format!("CLOWN_PUBLIC_URL is not an http(s) address: {public_url}"));
        }
        let mut client_origins = Vec::new();
        for item in get("CLOWN_CLIENT_ORIGINS").unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()) {
            client_origins.push(origin(item).ok_or_else(|| format!("CLOWN_CLIENT_ORIGINS: not an http(s) origin: {item}"))?);
        }
        let web_url = get("CLOWN_GITHUB_URL").unwrap_or_else(|| "https://github.com".into()).trim_end_matches('/').to_owned();
        let api_url = match get("CLOWN_GITHUB_API_URL") {
            Some(url) => url.trim_end_matches('/').to_owned(),
            None if web_url == "https://github.com" => "https://api.github.com".to_owned(),
            None => format!("{web_url}/api/v3"),
        };
        for (name, url) in [("CLOWN_GITHUB_URL", &web_url), ("CLOWN_GITHUB_API_URL", &api_url)] {
            if origin(url).is_none() {
                return Err(format!("{name} is not an http(s) address: {url}"));
            }
        }
        Ok(Some(Self { client_id, client_secret, public_url, client_origins, web_url, api_url }))
    }

    fn redirect_uri(&self) -> String {
        format!("{}/api/auth/github/callback", self.public_url)
    }

    /// GitHub's approval page for one sign-in. No scope is asked for: the
    /// public profile (id and login) is all the server reads.
    fn authorize_url(&self, state: &str) -> String {
        format!(
            "{}/login/oauth/authorize?client_id={}&redirect_uri={}&state={}&allow_signup=false",
            self.web_url,
            encode(&self.client_id),
            encode(&self.redirect_uri()),
            encode(state),
        )
    }

    /// Whether a sign-in may be sent back to `address`: its origin must be
    /// exactly this server's or one of the configured client origins.
    pub fn allows_return(&self, address: &str) -> bool {
        let Some(wanted) = origin(address) else {
            return false;
        };
        origin(&self.public_url).as_deref() == Some(&wanted) || self.client_origins.contains(&wanted)
    }
}

/// A GitHub account, as far as signing in cares.
#[derive(Clone, Debug, PartialEq)]
pub struct GithubAccount {
    pub id: i64,
    pub login: String,
}

/// The calls made to GitHub, behind a trait so tests use a fake.
pub trait GithubApi: Send + Sync {
    /// Swaps an authorization code for the account that approved it.
    fn account(&self, code: &str, redirect_uri: &str) -> Result<GithubAccount, String>;
}

/// GitHub sign-in for an [`AppState`]: settings and the way to reach GitHub.
pub struct Github {
    pub config: GithubConfig,
    pub api: Arc<dyn GithubApi>,
}

impl Github {
    pub fn new(config: GithubConfig) -> Self {
        let api = Arc::new(GithubHttp {
            client_id: config.client_id.clone(),
            client_secret: config.client_secret.clone(),
            web_url: config.web_url.clone(),
            api_url: config.api_url.clone(),
        });
        Self { config, api }
    }
}

/// The real [`GithubApi`], over HTTPS.
struct GithubHttp {
    client_id: String,
    client_secret: String,
    web_url: String,
    api_url: String,
}

impl GithubApi for GithubHttp {
    fn account(&self, code: &str, redirect_uri: &str) -> Result<GithubAccount, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .build()
            .into();
        let body = agent
            .post(format!("{}/login/oauth/access_token", self.web_url))
            .header("Accept", "application/json")
            .header("User-Agent", "clownnotes")
            .send_form([
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", code),
                ("redirect_uri", redirect_uri),
            ])
            .map_err(|e| format!("GitHub did not answer: {e}"))?
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("GitHub's answer could not be read: {e}"))?;
        let answer: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("GitHub's answer: {e}"))?;
        let Some(token) = answer["access_token"].as_str() else {
            let why = answer["error_description"].as_str().or(answer["error"].as_str()).unwrap_or("no access token");
            return Err(format!("GitHub refused the sign-in: {why}"));
        };
        let body = agent
            .get(format!("{}/user", self.api_url))
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "clownnotes")
            .call()
            .map_err(|e| format!("GitHub did not answer: {e}"))?
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("GitHub's answer could not be read: {e}"))?;
        let user: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("GitHub's answer: {e}"))?;
        match (user["id"].as_i64(), user["login"].as_str()) {
            (Some(id), Some(login)) => Ok(GithubAccount { id, login: login.to_owned() }),
            _ => Err("GitHub's answer has no account id".to_owned()),
        }
    }
}

// ---- Steps of the flow, free of HTTP so tests can drive them ----

/// What the browser is shown at the end of a step.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Go on to this address.
    Redirect(String),
    /// A short page; `back` is where its link leads.
    Page { title: &'static str, message: String, back: Option<String> },
}

fn configured(state: &AppState) -> AppResult<&Github> {
    state.github.as_deref().ok_or(AppError::NotFound("GitHub sign-in"))
}

fn random_key() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// The checked return address, without any `#…` part.
fn checked_return(github: &Github, address: &str) -> AppResult<String> {
    let address = address.split('#').next().unwrap_or_default().to_owned();
    if !github.config.allows_return(&address) {
        return Err(AppError::bad("this sign-in cannot return to that address"));
    }
    Ok(address)
}

/// Step 1 of signing in: where to send the browser. Exactly one of a return
/// address (a browser client) or a poll hash (the desktop app) is given.
pub fn start_login(state: &AppState, return_to: Option<&str>, poll: Option<&str>) -> AppResult<String> {
    let github = configured(state)?;
    let (return_to, poll) = match (return_to, poll) {
        (Some(address), None) => (Some(checked_return(github, address)?), None),
        (None, Some(poll)) => {
            if poll.len() != 64 || !poll.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(AppError::bad("poll must be a SHA-256 in hex"));
            }
            (None, Some(poll.to_ascii_lowercase()))
        }
        _ => return Err(AppError::bad("give either a return address or a poll value")),
    };
    let key = random_key();
    let step = OAuthState { key: key.clone(), purpose: "login".into(), return_to, poll, ..Default::default() };
    state.store.put_oauth_state(&step, now_ms() + STATE_TTL_MS)?;
    Ok(github.config.authorize_url(&key))
}

/// Starts linking `user`'s GitHub account: the GitHub address to open.
pub fn start_link(state: &AppState, user: &User, return_to: Option<&str>) -> AppResult<String> {
    let github = configured(state)?;
    let return_to = return_to.map(|address| checked_return(github, address)).transpose()?;
    let key = random_key();
    let step =
        OAuthState { key: key.clone(), purpose: "link".into(), user_id: Some(user.id.clone()), return_to, ..Default::default() };
    state.store.put_oauth_state(&step, now_ms() + STATE_TTL_MS)?;
    Ok(github.config.authorize_url(&key))
}

/// What GitHub sends back to the callback address.
#[derive(Deserialize, Default)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

/// Step 2: GitHub sent the browser back. Never fails: whatever happens, the
/// browser gets a page or an address, and a waiting desktop app the outcome.
pub async fn callback(state: &AppState, params: CallbackParams) -> Outcome {
    let refused = |message: String, back: Option<String>| Outcome::Page { title: "Not signed in", message, back };
    let Ok(github) = configured(state) else {
        return refused("GitHub sign-in is not set up on this server.".into(), None);
    };
    let step = match params.state.as_deref() {
        Some(key) => state.store.take_oauth_state(key, &["login", "link"], STATE_TTL_MS),
        None => Ok(None),
    };
    let step = match step {
        Ok(Some(step)) => step,
        Ok(None) => return refused("This sign-in has expired or was already used. Start again from ClownNotes.".into(), None),
        Err(e) => return refused(e.message(), None),
    };
    let back = step.return_to.clone();
    let result = match (params.error.as_deref(), params.code) {
        (Some(_), _) | (None, None) => Err("The sign-in was cancelled at GitHub.".to_owned()),
        (None, Some(code)) => {
            let api = github.api.clone();
            let redirect_uri = github.config.redirect_uri();
            tokio::task::spawn_blocking(move || api.account(&code, &redirect_uri))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        }
    };
    let account = match result {
        Ok(account) => account,
        Err(message) => return settle_refused(state, &step, message),
    };
    if step.purpose == "link" {
        return finish_link(state, &step, &account);
    }
    let user = match state.store.user_by_github(account.id) {
        Ok(Some(user)) if !user.disabled => user,
        Ok(_) => return settle_refused(state, &step, NOT_LINKED.into()),
        Err(e) => return settle_refused(state, &step, e.message()),
    };
    // GitHub logins can be renamed; keep the shown one current.
    if user.github_login.as_deref() != Some(&account.login) {
        let _ = state.store.link_github(&user.id, account.id, &account.login);
    }
    if let Some(poll) = &step.poll {
        if let Err(e) = state.store.settle_oauth_poll(poll, "signed_in", Some(&user.id), None, now_ms() + HANDOVER_TTL_MS) {
            return refused(e.message(), None);
        }
        return Outcome::Page {
            title: "Signed in",
            message: format!("Signed in as {}. You can close this window and go back to ClownNotes.", user.display_name),
            back: None,
        };
    }
    let ticket = OAuthState { key: random_key(), purpose: "ticket".into(), user_id: Some(user.id), ..Default::default() };
    if let Err(e) = state.store.put_oauth_state(&ticket, now_ms() + HANDOVER_TTL_MS) {
        return refused(e.message(), back);
    }
    Outcome::Redirect(format!("{}#/auth/github?ticket={}", back.unwrap_or_default(), ticket.key))
}

/// Ends a sign-in that did not work: tells a waiting desktop app, and the
/// browser.
fn settle_refused(state: &AppState, step: &OAuthState, message: String) -> Outcome {
    if let Some(poll) = &step.poll {
        let _ = state.store.settle_oauth_poll(poll, "refused", None, Some(&message), now_ms() + HANDOVER_TTL_MS);
    }
    let title = if step.purpose == "link" { "Not linked" } else { "Not signed in" };
    Outcome::Page { title, message, back: step.return_to.clone() }
}

fn finish_link(state: &AppState, step: &OAuthState, account: &GithubAccount) -> Outcome {
    let user = match step.user_id.as_deref().map(|id| state.store.user(id)) {
        Some(Ok(user)) if !user.disabled => user,
        _ => return settle_refused(state, step, "The account to link no longer exists.".into()),
    };
    if let Err(e) = state.store.link_github(&user.id, account.id, &account.login) {
        return settle_refused(state, step, format!("{}.", capitalized(&e.message())));
    }
    match &step.return_to {
        Some(address) => Outcome::Redirect(address.clone()),
        None => Outcome::Page {
            title: "Linked",
            message: format!(
                "GitHub account @{} is now linked to {}. You can close this window and go back to ClownNotes.",
                account.login, user.display_name
            ),
            back: None,
        },
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Step 3 for a browser: the ticket from the address, for a session.
pub fn finish(state: &AppState, ticket: &str) -> AppResult<LoginResponse> {
    configured(state)?;
    let expired = || AppError::bad("this GitHub sign-in has expired; sign in again");
    let step = state.store.take_oauth_state(ticket, &["ticket"], 0)?.ok_or_else(expired)?;
    session_for(state, step.user_id.as_deref().ok_or_else(expired)?)
}

/// Step 3 for the desktop app: `None` while the sign-in is still under way.
pub fn poll(state: &AppState, secret: &str) -> AppResult<Option<LoginResponse>> {
    configured(state)?;
    let step = state
        .store
        .poll_oauth_state(&sha256_hex(secret))?
        .ok_or_else(|| AppError::bad("this GitHub sign-in has expired or was not started"))?;
    match step.purpose.as_str() {
        "signed_in" => {
            let user_id = step.user_id.ok_or_else(|| AppError::Internal("a sign-in without a user".into()))?;
            session_for(state, &user_id).map(Some)
        }
        "refused" => Err(AppError::bad(step.note.unwrap_or_else(|| NOT_LINKED.into()))),
        _ => Ok(None),
    }
}

fn session_for(state: &AppState, user_id: &str) -> AppResult<LoginResponse> {
    let user = state.store.user(user_id)?;
    if user.disabled {
        return Err(AppError::bad("this account is disabled"));
    }
    let (token, _) = state.store.create_token(&user.id, "session", "")?;
    Ok(LoginResponse { token, user })
}

// ---- HTTP handlers ----

#[derive(Deserialize)]
pub struct StartParams {
    #[serde(rename = "return")]
    return_to: Option<String>,
    poll: Option<String>,
}

pub async fn start_handler(State(state): State<AppState>, Query(params): Query<StartParams>) -> Response {
    match start_login(&state, params.return_to.as_deref(), params.poll.as_deref()) {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => page(StatusCode::BAD_REQUEST, "Not signed in", &format!("{}.", capitalized(&e.message())), None),
    }
}

pub async fn callback_handler(State(state): State<AppState>, Query(params): Query<CallbackParams>) -> Response {
    match callback(&state, params).await {
        Outcome::Redirect(url) => Redirect::to(&url).into_response(),
        Outcome::Page { title, message, back } => page(StatusCode::OK, title, &message, back.as_deref()),
    }
}

pub async fn finish_handler(
    State(state): State<AppState>,
    Json(req): Json<GithubFinishRequest>,
) -> AppResult<Json<LoginResponse>> {
    finish(&state, &req.ticket).map(Json)
}

/// `202 Accepted` while waiting, then the session.
pub async fn poll_handler(State(state): State<AppState>, Json(req): Json<GithubPollRequest>) -> AppResult<Response> {
    Ok(match poll(&state, &req.poll)? {
        Some(login) => Json(login).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    })
}

pub async fn link_handler(
    State(state): State<AppState>,
    SignedIn(auth): SignedIn,
    Json(req): Json<GithubLinkRequest>,
) -> AppResult<Json<GithubLinkResponse>> {
    let url = start_link(&state, &auth.user, req.return_to.as_deref())?;
    Ok(Json(GithubLinkResponse { url }))
}

pub async fn unlink_handler(State(state): State<AppState>, SignedIn(auth): SignedIn) -> AppResult<Json<User>> {
    Ok(Json(state.store.unlink_github(&auth.user.id)?))
}

/// A small self-contained page for the browser window of a sign-in.
fn page(status: StatusCode, title: &str, message: &str, back: Option<&str>) -> Response {
    let link = back
        .map(|address| format!(r#"<p><a href="{}">Back to ClownNotes</a></p>"#, escape(address)))
        .unwrap_or_default();
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>{title} · ClownNotes</title>
<style>body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:15vh auto;padding:0 1.5rem;color:#222}}
h1{{font-size:1.4rem}}a{{color:#3b6fd8}}@media(prefers-color-scheme:dark){{body{{background:#1b1b1d;color:#ddd}}a{{color:#8ab4ff}}}}</style>
</head><body><h1>{title}</h1><p>{message}</p>{link}</body></html>"#,
        title = escape(title),
        message = escape(message),
    );
    (status, Html(html)).into_response()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The origin (`scheme://host[:port]`, lowercase) of an http(s) address;
/// `None` for anything else, or for an address with user info or odd
/// characters that browsers might read differently.
fn origin(address: &str) -> Option<String> {
    if address.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
        return None;
    }
    let (scheme, rest) = address.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{}", host.to_ascii_lowercase()))
}

/// Percent-encodes a query value.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::store::Store;

    /// GitHub, as far as tests need it: codes that belong to accounts.
    struct FakeGithub(HashMap<&'static str, GithubAccount>);

    impl GithubApi for FakeGithub {
        fn account(&self, code: &str, redirect_uri: &str) -> Result<GithubAccount, String> {
            assert_eq!(redirect_uri, "https://notes.example.com/api/auth/github/callback");
            self.0.get(code).cloned().ok_or_else(|| "bad code".to_owned())
        }
    }

    fn config() -> GithubConfig {
        let vars: HashMap<&str, &str> = [
            ("CLOWN_GITHUB_CLIENT_ID", "client"),
            ("CLOWN_GITHUB_CLIENT_SECRET", "secret"),
            ("CLOWN_PUBLIC_URL", "https://notes.example.com/"),
            ("CLOWN_CLIENT_ORIGINS", "https://app.example.org, http://localhost:3000"),
        ]
        .into();
        GithubConfig::from_env(|name| vars.get(name).map(|v| v.to_string())).unwrap().unwrap()
    }

    fn setup() -> (AppState, User) {
        let store = Arc::new(Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-github-{}", crate::store::new_id()));
        let api = FakeGithub(
            [
                ("ann-code", GithubAccount { id: 11, login: "ann-gh".into() }),
                ("bob-code", GithubAccount { id: 22, login: "bob-gh".into() }),
            ]
            .into(),
        );
        let state = AppState {
            hub: Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: Arc::new(crate::blobs::BlobStore::new(dir, 1 << 20).unwrap()),
            github: Some(Arc::new(Github { config: config(), api: Arc::new(api) })),
            store,
        };
        let ann = state.store.create_user("ann", "Ann", "x", false).unwrap();
        (state, ann)
    }

    /// The state GitHub would echo back, from the address it was sent.
    fn state_of(url: &str) -> String {
        url.split("state=").nth(1).unwrap().split('&').next().unwrap().to_owned()
    }

    fn back(state: String, code: &str) -> CallbackParams {
        CallbackParams { code: Some(code.into()), state: Some(state), error: None }
    }

    #[test]
    fn settings_come_from_the_environment() {
        assert!(GithubConfig::from_env(|_| None).unwrap().is_none());
        let no_url = GithubConfig::from_env(|name| (name != "CLOWN_PUBLIC_URL").then(|| "x".to_owned()));
        assert!(no_url.is_err());
        let config = config();
        assert_eq!(config.public_url, "https://notes.example.com");
        let url = config.authorize_url("abc");
        assert!(url.starts_with("https://github.com/login/oauth/authorize?client_id=client&"));
        assert!(url.contains("redirect_uri=https%3A%2F%2Fnotes.example.com%2Fapi%2Fauth%2Fgithub%2Fcallback"));
        assert_eq!(config.api_url, "https://api.github.com");
        let enterprise = GithubConfig::from_env(|name| match name {
            "CLOWN_GITHUB_URL" => Some("https://ghe.example.com/".into()),
            "CLOWN_PUBLIC_URL" => Some("https://notes.example.com".into()),
            "CLOWN_CLIENT_ORIGINS" | "CLOWN_GITHUB_API_URL" => None,
            _ => Some("x".into()),
        });
        let enterprise = enterprise.unwrap().unwrap();
        assert_eq!(enterprise.api_url, "https://ghe.example.com/api/v3");
        assert!(enterprise.authorize_url("s").starts_with("https://ghe.example.com/login/oauth/authorize?"));
    }

    #[test]
    fn only_allowed_origins_receive_a_sign_in() {
        let config = config();
        for good in [
            "https://notes.example.com/",
            "https://NOTES.example.com/app?x=1",
            "https://app.example.org",
            "http://localhost:3000/#/page/1",
        ] {
            assert!(config.allows_return(good), "{good}");
        }
        for bad in [
            "http://notes.example.com/",
            "https://notes.example.com.evil.net/",
            "https://notes.example.com@evil.net/",
            "https://evil.net/?https://notes.example.com",
            "https://evil.net\\@notes.example.com/",
            "javascript:alert(1)//https://notes.example.com",
            "//notes.example.com/",
            "http://localhost:3001",
            "https://notes.example.com:444/",
            "",
        ] {
            assert!(!config.allows_return(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_browser_sign_in_hands_over_a_one_time_ticket() {
        let (state, ann) = setup();
        state.store.link_github(&ann.id, 11, "old-name").unwrap();
        assert!(start_login(&state, Some("https://evil.net/"), None).is_err());
        let url = start_login(&state, Some("https://notes.example.com/#/page/x"), None).unwrap();
        let key = state_of(&url);

        let Outcome::Redirect(to) = callback(&state, back(key.clone(), "ann-code")).await else { panic!() };
        let ticket = to.strip_prefix("https://notes.example.com/#/auth/github?ticket=").unwrap();
        // The state works once.
        assert!(matches!(callback(&state, back(key, "ann-code")).await, Outcome::Page { .. }));

        let login = finish(&state, ticket).unwrap();
        assert_eq!(login.user.id, ann.id);
        assert_eq!(login.user.github_login.as_deref(), Some("ann-gh"), "the login is kept current");
        assert_eq!(state.store.authenticate(&login.token).unwrap().user.id, ann.id);
        assert!(finish(&state, ticket).is_err(), "a ticket works once");
    }

    #[tokio::test]
    async fn an_unlinked_or_cancelled_sign_in_is_refused() {
        let (state, _) = setup();
        let url = start_login(&state, Some("https://app.example.org/"), None).unwrap();
        let outcome = callback(&state, back(state_of(&url), "bob-code")).await;
        assert_eq!(
            outcome,
            Outcome::Page { title: "Not signed in", message: NOT_LINKED.into(), back: Some("https://app.example.org/".into()) }
        );
        let url = start_login(&state, Some("https://app.example.org/"), None).unwrap();
        let cancelled = CallbackParams { code: None, state: Some(state_of(&url)), error: Some("access_denied".into()) };
        assert!(matches!(callback(&state, cancelled).await, Outcome::Page { title: "Not signed in", .. }));
        assert!(matches!(callback(&state, back("made-up".into(), "ann-code")).await, Outcome::Page { .. }));
    }

    #[tokio::test]
    async fn the_desktop_app_polls_with_its_secret() {
        let (state, ann) = setup();
        state.store.link_github(&ann.id, 11, "ann-gh").unwrap();
        let secret = "a secret only the app knows";
        assert!(start_login(&state, None, Some("short")).is_err());
        assert!(start_login(&state, None, None).is_err());
        let url = start_login(&state, None, Some(&sha256_hex(secret))).unwrap();
        assert!(start_login(&state, None, Some(&sha256_hex(secret))).is_err(), "one sign-in per secret");

        assert_eq!(poll(&state, secret).unwrap().map(|l| l.user.id), None, "still at GitHub");
        assert!(poll(&state, &sha256_hex(secret)).is_err(), "the hash itself is not the secret");
        let outcome = callback(&state, back(state_of(&url), "ann-code")).await;
        assert!(matches!(outcome, Outcome::Page { title: "Signed in", .. }));
        let login = poll(&state, secret).unwrap().unwrap();
        assert_eq!(login.user.id, ann.id);
        assert!(poll(&state, secret).is_err(), "the session is handed over once");

        let other = "another secret";
        let url = start_login(&state, None, Some(&sha256_hex(other))).unwrap();
        callback(&state, back(state_of(&url), "bob-code")).await;
        assert_eq!(poll(&state, other).unwrap_err().message(), NOT_LINKED);
    }

    #[test]
    fn steps_expire() {
        let (state, ann) = setup();
        let step = OAuthState { key: "k".into(), purpose: "ticket".into(), user_id: Some(ann.id), ..Default::default() };
        state.store.put_oauth_state(&step, now_ms() - 1).unwrap();
        assert!(finish(&state, "k").is_err());
    }

    #[tokio::test]
    async fn linking_and_unlinking() {
        let (state, ann) = setup();
        let bob = state.store.create_user("bob", "Bob", "x", false).unwrap();
        state.store.link_github(&bob.id, 22, "bob-gh").unwrap();

        assert!(start_link(&state, &ann, Some("https://evil.net/")).is_err());
        let url = start_link(&state, &ann, Some("https://notes.example.com/")).unwrap();
        let outcome = callback(&state, back(state_of(&url), "ann-code")).await;
        assert_eq!(outcome, Outcome::Redirect("https://notes.example.com/".into()));
        assert_eq!(state.store.user(&ann.id).unwrap().github_login.as_deref(), Some("ann-gh"));
        assert_eq!(state.store.user_by_github(11).unwrap().map(|u| u.id), Some(ann.id.clone()));

        // Bob's GitHub account cannot also be Ann's.
        let url = start_link(&state, &ann, None).unwrap();
        let Outcome::Page { title, message, .. } = callback(&state, back(state_of(&url), "bob-code")).await else {
            panic!()
        };
        assert_eq!(title, "Not linked");
        assert!(message.contains("@bob-gh is already linked"), "{message}");
        assert_eq!(state.store.user_by_github(22).unwrap().map(|u| u.id), Some(bob.id));

        let ann = state.store.unlink_github(&ann.id).unwrap();
        assert_eq!(ann.github_login, None);
        assert_eq!(state.store.user_by_github(11).unwrap(), None);
    }
}
