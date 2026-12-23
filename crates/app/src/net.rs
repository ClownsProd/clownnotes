//! Talking to the server: HTTP requests, the sync socket and small settings.
//!
//! The two targets differ only in this file. Desktop uses blocking clients on
//! background threads; the browser uses `fetch`, `WebSocket` and
//! `localStorage`. Everything above works with the same async API.

use clown_core::{ApiError, Id};
use clown_core::proto::{ClientMsg, ServerMsg};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui_kit::BackgroundExecutor;
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, Clone, PartialEq)]
pub enum NetError {
    /// The session is missing or no longer valid; sign in again.
    Unauthorized,
    /// Anything else, with a message that can be shown as is.
    Message(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Unauthorized => f.write_str("Your session has ended. Sign in again."),
            NetError::Message(message) => f.write_str(message),
        }
    }
}

pub type NetResult<T> = Result<T, NetError>;

/// Something that answers the client's requests in place of a server: a
/// local workspace (`local.rs`). It speaks the same paths and JSON, so no
/// view needs to know which one it talks to.
pub trait Transport: Send + Sync {
    /// Answers a request as the server would: a status and a body.
    fn request(&self, method: &str, path: &str, body: Vec<u8>) -> (u16, Vec<u8>);
    /// Opens a sync connection: the transport sends [`SocketEvent`]s to
    /// `events` and gets [`ClientMsg`] JSON through the returned function,
    /// which says false once the connection is gone.
    fn connect(&self, events: UnboundedSender<SocketEvent>) -> Box<dyn Fn(String) -> bool + Send>;
}

/// How syncing local notes with Google Drive is going (`GET /api/sync` of
/// the local backend).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SyncStatus {
    pub state: SyncState,
    /// What went wrong, for `Offline`, or a sign-in that did not work.
    #[serde(default)]
    pub message: Option<String>,
    /// The Google account's email.
    #[serde(default)]
    pub account: String,
    /// How many files have come from other devices: when it changes,
    /// pictures that could not load before are tried again.
    #[serde(default)]
    pub files: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    /// Local notes that are not synced anywhere.
    #[default]
    Off,
    Syncing,
    Synced,
    /// Google Drive cannot be reached; edits are kept and sent later.
    Offline,
    /// Google no longer accepts the sign-in; sign in again to sync.
    SignedOut,
}

/// A server address plus the session token, cheap to clone into tasks; or a
/// local [`Transport`].
#[derive(Clone)]
pub struct Api {
    base: String,
    token: Option<String>,
    executor: BackgroundExecutor,
    local: Option<std::sync::Arc<dyn Transport>>,
}

impl Api {
    pub fn new(base: &str, token: Option<String>, executor: BackgroundExecutor) -> Self {
        Self { base: base.trim().trim_end_matches('/').to_owned(), token, executor, local: None }
    }

    /// An `Api` answered by `transport` instead of a server. (Only the
    /// desktop app has local notes so far; the browser gets them with
    /// Google Drive sync.)
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub fn local(transport: std::sync::Arc<dyn Transport>, executor: BackgroundExecutor) -> Self {
        Self { base: String::new(), token: None, executor, local: Some(transport) }
    }

    /// Whether this talks to a local workspace rather than a server: the
    /// views then leave out what only a server offers (accounts, sharing,
    /// history, import and export).
    pub fn is_local(&self) -> bool {
        self.local.is_some()
    }

    /// Asks the local transport, off the UI thread.
    async fn ask_local(&self, method: &'static str, path: &str, body: Vec<u8>) -> Option<(u16, Vec<u8>)> {
        let local = self.local.clone()?;
        let path = path.to_owned();
        Some(self.executor.spawn(async move { local.request(method, &path, body) }).await)
    }

    /// Opens the sync connection to the server, or to the local transport.
    pub fn connect_socket(&self) -> (Socket, UnboundedReceiver<SocketEvent>) {
        match &self.local {
            Some(local) => {
                let (events, receiver) = unbounded();
                (Socket { outgoing: Outgoing::Local(local.connect(events)) }, receiver)
            }
            None => connect(self.socket_url()),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn with_token(&self, token: Option<String>) -> Self {
        Self { token, ..self.clone() }
    }

    /// `ws://` or `wss://` address of the sync endpoint, including the token.
    pub fn socket_url(&self) -> String {
        let base = if let Some(rest) = self.base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            format!("ws://{}", self.base)
        };
        format!("{base}/api/ws?token={}", self.token.as_deref().unwrap_or(""))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> NetResult<T> {
        self.call("GET", path, None::<&()>).await
    }

    pub async fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> NetResult<T> {
        self.call("POST", path, Some(body)).await
    }

    pub async fn patch<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> NetResult<T> {
        self.call("PATCH", path, Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> NetResult<()> {
        self.call("DELETE", path, None::<&()>).await
    }

    /// A DELETE whose answer has a body.
    pub async fn call_delete<T: DeserializeOwned>(&self, path: &str) -> NetResult<T> {
        self.call("DELETE", path, None::<&()>).await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> NetResult<T> {
        let url = format!("{}{path}", self.base);
        let body = match body {
            Some(body) => Some(serde_json::to_string(body).map_err(|e| NetError::Message(e.to_string()))?),
            None => None,
        };
        if self.is_local() {
            let answer = self.ask_local(method, path, body.unwrap_or_default().into_bytes()).await.unwrap_or_default();
            return Self::finish(Ok((answer.0, String::from_utf8_lossy(&answer.1).into_owned())));
        }
        let answer = platform::request(&self.executor, method, url, self.token.clone(), body).await;
        Self::finish(answer)
    }

    /// Sends a file chosen by the user as the body of a POST to `path`.
    pub async fn upload<T: DeserializeOwned>(&self, path: &str, file: &PickedFile) -> NetResult<T> {
        #[cfg(not(target_family = "wasm"))]
        if self.local.is_some() {
            let bytes = std::fs::read(&file.handle).map_err(|e| NetError::Message(format!("Could not read the file: {e}")))?;
            return self.upload_bytes(path, bytes, file.mime()).await;
        }
        let url = format!("{}{path}", self.base);
        let answer = platform::send_file(&self.executor, url, self.token.clone(), &file.handle, file.mime()).await;
        Self::finish(answer)
    }

    /// Sends bytes as the body of a POST to `path`.
    pub async fn upload_bytes<T: DeserializeOwned>(&self, path: &str, bytes: Vec<u8>, mime: &str) -> NetResult<T> {
        if self.is_local() {
            let answer = self.ask_local("POST", path, bytes).await.unwrap_or_default();
            return Self::finish(Ok((answer.0, String::from_utf8_lossy(&answer.1).into_owned())));
        }
        let url = format!("{}{path}", self.base);
        let answer = platform::send_bytes(&self.executor, url, self.token.clone(), bytes, mime.to_owned()).await;
        Self::finish(answer)
    }

    /// The raw body of a GET, for files.
    pub async fn get_bytes(&self, path: &str) -> NetResult<Vec<u8>> {
        let url = format!("{}{path}", self.base);
        let (status, bytes) = match self.ask_local("GET", path, Vec::new()).await {
            Some(answer) => answer,
            None => platform::fetch_bytes(&self.executor, url, self.token.clone())
                .await
                .map_err(|e| NetError::Message(format!("Could not reach the server: {e}")))?,
        };
        match status {
            200..=299 => Ok(bytes),
            401 => Err(NetError::Unauthorized),
            status => Err(NetError::Message(format!("The server answered with status {status}."))),
        }
    }

    fn finish<T: DeserializeOwned>(answer: Result<(u16, String), String>) -> NetResult<T> {
        let (status, text) = answer.map_err(|e| NetError::Message(format!("Could not reach the server: {e}")))?;
        if status == 401 {
            return Err(NetError::Unauthorized);
        }
        if !(200..300).contains(&status) {
            let message = serde_json::from_str::<ApiError>(&text)
                .map(|e| e.error)
                .unwrap_or_else(|_| format!("The server answered with status {status}."));
            return Err(NetError::Message(capitalize(&message)));
        }
        // Endpoints without a result answer with an empty body.
        let text = if text.trim().is_empty() { "null" } else { text.as_str() };
        serde_json::from_str(text).map_err(|e| NetError::Message(format!("Unexpected answer from the server: {e}")))
    }
}

fn capitalize(message: &str) -> String {
    let mut chars = message.chars();
    match chars.next() {
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(chars.as_str());
            if !out.ends_with(['.', '!', '?']) {
                out.push('.');
            }
            out
        }
        None => String::new(),
    }
}

// ---- Files ----

/// A file the user chose to upload.
pub struct PickedFile {
    pub name: String,
    pub size: u64,
    handle: platform::FileHandle,
}

impl PickedFile {
    /// The media type to send it with, from its name.
    pub fn mime(&self) -> &'static str {
        mime_of(&self.name)
    }
}

/// The media type of a file from its name.
pub fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "affine" => "application/vnd.sqlite3",
        "txt" | "md" => "text/plain",
        _ => "application/octet-stream",
    }
}

/// What files a picker offers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Accept {
    Any,
    /// Pictures and videos.
    Media,
    /// Anything that can be imported: exports, archives, markdown.
    Import,
}

/// Asks the user for files. Resolves to nothing when they cancel.
pub fn pick_files(accept: Accept, multiple: bool, cx: &mut gpui_kit::App) -> futures::future::LocalBoxFuture<'static, Vec<PickedFile>> {
    platform::pick_files(accept, multiple, cx)
}

/// Files dropped on the window or pasted in the browser, which has no other
/// way to hand them over. Never yields anything on the desktop, where drops
/// arrive as paths through GPUI.
pub fn dropped_files() -> UnboundedReceiver<Dropped> {
    platform::dropped_files()
}

/// Files the browser handed over, and where they were dropped (in window
/// coordinates; `None` for a paste).
pub struct Dropped {
    pub files: Vec<PickedFile>,
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    pub at: Option<(f32, f32)>,
}

/// A dropped file on the desktop, by its path.
#[cfg(not(target_family = "wasm"))]
pub fn file_at(path: std::path::PathBuf) -> Option<PickedFile> {
    let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    Some(PickedFile { name, size: meta.len(), handle: path })
}

// ---- Time ----

/// The time now, in milliseconds since 1970.
pub fn now_ms() -> i64 {
    platform::now_ms()
}

/// How far local time is ahead of UTC, in milliseconds. The desktop app
/// shows UTC, as it has no reliable way to learn the time zone.
pub fn local_offset_ms() -> i64 {
    platform::local_offset_ms()
}

// ---- Sync socket ----

#[derive(Debug)]
pub enum SocketEvent {
    Opened,
    Message(ServerMsg),
    /// The connection ended; no further events follow.
    Closed,
}

/// The sending half of a sync connection. Dropping it closes the connection.
pub struct Socket {
    outgoing: Outgoing,
}

enum Outgoing {
    Net(platform::Outgoing),
    Local(Box<dyn Fn(String) -> bool + Send>),
}

impl Socket {
    /// Queues a message; returns false when the connection is gone.
    pub fn send(&self, msg: &ClientMsg) -> bool {
        let Ok(json) = serde_json::to_string(msg) else { return false };
        match &self.outgoing {
            Outgoing::Net(outgoing) => platform::send(outgoing, json),
            Outgoing::Local(send) => send(json),
        }
    }
}

/// Opens a sync connection. Events arrive on the returned receiver, ending
/// with [`SocketEvent::Closed`].
fn connect(url: String) -> (Socket, UnboundedReceiver<SocketEvent>) {
    let (events, receiver) = unbounded();
    let outgoing = platform::connect(url, events);
    (Socket { outgoing: Outgoing::Net(outgoing) }, receiver)
}

fn deliver(events: &UnboundedSender<SocketEvent>, text: &str) {
    if let Ok(msg) = serde_json::from_str::<ServerMsg>(text) {
        let _ = events.unbounded_send(SocketEvent::Message(msg));
    }
}

// ---- Settings ----

/// A small value remembered between runs (server address, session token).
pub fn load_setting(key: &str) -> Option<String> {
    platform::load_setting(key).filter(|v| !v.is_empty())
}

pub fn save_setting(key: &str, value: Option<&str>) {
    platform::save_setting(key, value);
}

/// The server address to offer before the user has chosen one.
pub fn default_server() -> String {
    platform::default_server()
}

/// What the client shows, as written after the `#` of a browser address:
/// `#/page/<id>`, `#/page/<id>/board`, `#/page/<id>/doc`, `#/admin`,
/// `#/share/<token>[/<page id>[/board|/doc]][?server=<address>]`.
///
/// A page's mode is `Some(true)` for its whiteboard, `Some(false)` for its
/// note, and `None` for whichever the page opens on by default.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Route {
    /// Nothing in particular: the page list.
    #[default]
    Home,
    Page {
        id: Id,
        board: Option<bool>,
    },
    Admin,
    /// The graph of the current organization's pages.
    Graph,
    /// The tasks on the current organization's pages.
    Tasks,
    /// A public link, opened without an account.
    Share {
        token: String,
        page: Option<Id>,
        board: Option<bool>,
        /// The server to ask, for a client hosted apart from it.
        server: Option<String>,
    },
    /// Back from signing in with GitHub, with the one-time ticket to swap
    /// for a session (`#/auth/github?ticket=…`).
    GithubTicket { ticket: String },
}

impl Route {
    pub fn parse(fragment: &str) -> Route {
        let fragment = fragment.trim_start_matches('#');
        let (path, query) = fragment.split_once('?').unwrap_or((fragment, ""));
        let server = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("server="))
            .filter(|value| !value.is_empty())
            .map(crate::page::percent_decode);
        let mode = |part: Option<&str>| match part {
            Some("board") => Some(true),
            Some("doc") => Some(false),
            _ => None,
        };
        let mut parts = path.split('/').filter(|part| !part.is_empty());
        match (parts.next(), parts.next()) {
            (Some("page"), Some(id)) => Route::Page { id: id.to_owned(), board: mode(parts.next()) },
            (Some("admin"), _) => Route::Admin,
            (Some("graph"), _) => Route::Graph,
            (Some("tasks"), _) => Route::Tasks,
            (Some("auth"), Some("github")) => {
                match query.split('&').find_map(|pair| pair.strip_prefix("ticket=")).filter(|t| !t.is_empty()) {
                    Some(ticket) => Route::GithubTicket { ticket: ticket.to_owned() },
                    None => Route::Home,
                }
            }
            (Some("share"), Some(token)) => {
                let rest: Vec<&str> = parts.collect();
                let page = rest.first().filter(|part| mode(Some(part)).is_none()).map(|part| part.to_string());
                let board = mode(rest.last().copied());
                Route::Share { token: token.to_owned(), page, board, server }
            }
            _ => Route::Home,
        }
    }

    /// The fragment for this route, with its `#`; empty for [`Route::Home`].
    pub fn fragment(&self) -> String {
        match self {
            Route::Home => String::new(),
            Route::Page { id, board } => format!("#/page/{id}{}", mode_suffix(*board)),
            Route::Admin => "#/admin".to_owned(),
            Route::Graph => "#/graph".to_owned(),
            Route::Tasks => "#/tasks".to_owned(),
            Route::GithubTicket { ticket } => format!("#/auth/github?ticket={ticket}"),
            Route::Share { token, page, board, server } => {
                let mut out = format!("#/share/{token}");
                if let Some(page) = page {
                    out.push('/');
                    out.push_str(page);
                }
                out.push_str(mode_suffix(*board));
                if let Some(server) = server {
                    out.push_str("?server=");
                    out.push_str(&crate::page::percent_encode(server));
                }
                out
            }
        }
    }
}

fn mode_suffix(board: Option<bool>) -> &'static str {
    match board {
        Some(true) => "/board",
        Some(false) => "/doc",
        None => "",
    }
}

/// Where the client was started. In the browser this comes from its address;
/// the desktop app remembers the route it was last on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Launch {
    /// The origin a browser client was loaded from.
    pub origin: Option<String>,
    /// A browser client's own address without its fragment.
    pub client: Option<String>,
    pub route: Route,
}

#[cfg(not(target_family = "wasm"))]
const SETTING_ROUTE: &str = "route";

pub fn launch() -> Launch {
    platform::launch()
}

/// Records what is shown, so that reloading (or restarting the desktop app)
/// comes back to it. `push` adds a step that Back returns from; otherwise
/// the current step is rewritten.
pub fn set_route(route: &Route, push: bool) {
    platform::set_route(route, push);
}

/// Routes the user goes to with Back, Forward or by editing the address.
pub fn route_changes() -> UnboundedReceiver<Route> {
    platform::route_changes()
}

/// Sends a browser client to `url`, leaving the app (signing in elsewhere
/// and coming back). The desktop app opens it in the system browser instead.
pub fn navigate(url: &str, cx: &mut gpui_kit::App) {
    #[cfg(target_family = "wasm")]
    {
        let _ = cx;
        if let Some(window) = web_sys::window() {
            let _ = window.location().set_href(url);
        }
    }
    #[cfg(not(target_family = "wasm"))]
    cx.open_url(url);
}

/// A fresh random secret, in hex, and its SHA-256 (hex): the desktop app
/// shows the hash in an address and proves it started the sign-in with the
/// secret.
#[cfg(not(target_family = "wasm"))]
pub fn poll_secret() -> (String, String) {
    use sha2::Digest as _;
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let secret = hex(&bytes);
    let hash = hex(sha2::Sha256::digest(secret.as_bytes()).as_slice());
    (secret, hash)
}

/// Loads the client afresh at its current address.
pub fn reload() {
    platform::reload();
}

/// The address that opens a public link in the browser client.
///
/// `client` is where the browser client is served from, when that is known;
/// otherwise the server is taken to serve its own copy, which it normally does.
pub fn share_link(client: Option<&str>, server: &str, token: &str) -> String {
    let server = server.trim_end_matches('/');
    let route = |server: Option<String>| Route::Share { token: token.to_owned(), page: None, board: None, server };
    match client {
        // A client hosted elsewhere has to be told which server to ask.
        Some(client) if !client.starts_with(server) => format!("{client}{}", route(Some(server.to_owned())).fragment()),
        Some(client) => format!("{client}{}", route(None).fragment()),
        None => format!("{server}/{}", route(None).fragment()),
    }
}

/// The address of a page for someone who can sign in, when the client has one.
pub fn page_link(client: Option<&str>, server: &str, page: &str) -> String {
    let route = Route::Page { id: page.to_owned(), board: None }.fragment();
    match client {
        Some(client) => format!("{client}{route}"),
        None => format!("{}/{route}", server.trim_end_matches('/')),
    }
}

#[cfg(test)]
mod tests {
    use super::{Route, share_link};

    #[test]
    fn routes_round_trip() {
        let routes = [
            Route::Home,
            Route::Admin,
            Route::Graph,
            Route::Tasks,
            Route::Page { id: "abc123".into(), board: None },
            Route::Page { id: "abc123".into(), board: Some(true) },
            Route::Page { id: "abc123".into(), board: Some(false) },
            Route::Share { token: "cnl_1".into(), page: None, board: None, server: None },
            Route::Share { token: "cnl_1".into(), page: Some("p9".into()), board: Some(true), server: None },
            Route::Share { token: "cnl_1".into(), page: Some("p9".into()), board: Some(false), server: None },
            Route::Share {
                token: "cnl_1".into(),
                page: None,
                board: Some(true),
                server: Some("https://api.example.com:8443".into()),
            },
            Route::GithubTicket { ticket: "0a1b2c".into() },
        ];
        for route in routes {
            assert_eq!(Route::parse(&route.fragment()), route, "{}", route.fragment());
        }
        assert_eq!(Route::parse("#/nonsense/1"), Route::Home);
        assert_eq!(Route::parse("#/page/"), Route::Home);
        assert_eq!(Route::parse("#/auth/github"), Route::Home);
    }

    #[test]
    fn share_links_name_the_server_only_when_needed() {
        let own = share_link(Some("https://notes.example.com/"), "https://notes.example.com", "cnl_1");
        assert_eq!(own, "https://notes.example.com/#/share/cnl_1");
        assert_eq!(share_link(None, "http://10.0.0.5:8787/", "cnl_1"), "http://10.0.0.5:8787/#/share/cnl_1");
        let apart = share_link(Some("https://app.example.org/notes/"), "https://api.example.com:8443", "cnl_2");
        assert_eq!(
            Route::parse(apart.split_once('#').unwrap().1),
            Route::Share {
                token: "cnl_2".into(),
                page: None,
                board: None,
                server: Some("https://api.example.com:8443".into())
            }
        );
    }
}

#[cfg(not(target_family = "wasm"))]
mod platform {
    use std::collections::BTreeMap;
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
    use std::time::Duration;

    use futures::channel::mpsc::UnboundedSender;
    use gpui_kit::BackgroundExecutor;
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::{Error as WsError, Message};

    use super::{SocketEvent, deliver};

    /// Messages for the server, and (on Unix) a way to wake the connection's
    /// thread, which sleeps until the server or the app has something.
    pub struct Outgoing {
        queue: Sender<String>,
        #[cfg(unix)]
        wake: std::os::unix::net::UnixStream,
    }

    pub async fn request(
        executor: &BackgroundExecutor,
        method: &'static str,
        url: String,
        token: Option<String>,
        body: Option<String>,
    ) -> Result<(u16, String), String> {
        executor
            .spawn(async move {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .timeout_global(Some(Duration::from_secs(30)))
                    .build()
                    .into();
                let mut request = ureq::http::Request::builder().method(method).uri(&url);
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("Bearer {token}"));
                }
                if body.is_some() {
                    request = request.header("Content-Type", "application/json");
                }
                let request = request.body(body.unwrap_or_default()).map_err(|e| e.to_string())?;
                let mut response = agent.run(request).map_err(|e| e.to_string())?;
                let status = response.status().as_u16();
                let text = response.body_mut().read_to_string().map_err(|e| e.to_string())?;
                Ok((status, text))
            })
            .await
    }

    pub type FileHandle = PathBuf;

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
    }

    pub fn local_offset_ms() -> i64 {
        i64::from(jiff::ZonedDateTime::now().offset().seconds()) * 1000
    }

    fn upload_agent() -> ureq::Agent {
        // Large files take long to send: only connecting is timed.
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            .build()
            .into()
    }

    pub async fn send_file(
        executor: &BackgroundExecutor,
        url: String,
        token: Option<String>,
        path: &FileHandle,
        mime: &'static str,
    ) -> Result<(u16, String), String> {
        let path = path.clone();
        executor
            .spawn(async move {
                let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
                let mut request = ureq::http::Request::builder().method("POST").uri(&url).header("Content-Type", mime);
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("Bearer {token}"));
                }
                let request = request.body(file).map_err(|e| e.to_string())?;
                let mut response = upload_agent().run(request).map_err(|e| e.to_string())?;
                let status = response.status().as_u16();
                let text = response.body_mut().read_to_string().map_err(|e| e.to_string())?;
                Ok((status, text))
            })
            .await
    }

    pub async fn send_bytes(
        executor: &BackgroundExecutor,
        url: String,
        token: Option<String>,
        bytes: Vec<u8>,
        mime: String,
    ) -> Result<(u16, String), String> {
        executor
            .spawn(async move {
                let mut request = ureq::http::Request::builder().method("POST").uri(&url).header("Content-Type", mime);
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("Bearer {token}"));
                }
                let request = request.body(bytes).map_err(|e| e.to_string())?;
                let mut response = upload_agent().run(request).map_err(|e| e.to_string())?;
                let status = response.status().as_u16();
                let text = response.body_mut().read_to_string().map_err(|e| e.to_string())?;
                Ok((status, text))
            })
            .await
    }

    pub async fn fetch_bytes(
        executor: &BackgroundExecutor,
        url: String,
        token: Option<String>,
    ) -> Result<(u16, Vec<u8>), String> {
        executor
            .spawn(async move {
                let mut request = ureq::http::Request::builder().method("GET").uri(&url);
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("Bearer {token}"));
                }
                let request = request.body(()).map_err(|e| e.to_string())?;
                let mut response = upload_agent().run(request).map_err(|e| e.to_string())?;
                let status = response.status().as_u16();
                let bytes = response
                    .body_mut()
                    .with_config()
                    .limit(256 * 1024 * 1024)
                    .read_to_vec()
                    .map_err(|e| e.to_string())?;
                Ok((status, bytes))
            })
            .await
    }

    pub fn pick_files(
        _accept: super::Accept,
        multiple: bool,
        cx: &mut gpui_kit::App,
    ) -> futures::future::LocalBoxFuture<'static, Vec<super::PickedFile>> {
        let paths = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple,
            prompt: None,
        });
        Box::pin(async move {
            let paths = paths.await.ok().and_then(Result::ok).flatten().unwrap_or_default();
            paths.into_iter().filter_map(super::file_at).collect()
        })
    }

    pub fn dropped_files() -> futures::channel::mpsc::UnboundedReceiver<super::Dropped> {
        futures::channel::mpsc::unbounded().1
    }

    pub fn send(outgoing: &Outgoing, json: String) -> bool {
        if outgoing.queue.send(json).is_err() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::io::Write as _;
            // A full buffer already holds a wake-up.
            let _ = (&outgoing.wake).write(&[1]);
        }
        true
    }

    pub fn connect(url: String, events: UnboundedSender<SocketEvent>) -> Outgoing {
        let (sender, queue) = channel::<String>();
        #[cfg(unix)]
        let (outgoing, woken) = {
            let (wake, woken) = std::os::unix::net::UnixStream::pair().expect("a socket pair can be made");
            let _ = wake.set_nonblocking(true);
            (Outgoing { queue: sender, wake }, woken)
        };
        #[cfg(not(unix))]
        let outgoing = Outgoing { queue: sender };
        std::thread::Builder::new()
            .name("clownnotes-sync".into())
            .spawn(move || {
                let Ok((socket, _)) = tungstenite::connect(url.as_str()) else {
                    let _ = events.unbounded_send(SocketEvent::Closed);
                    return;
                };
                #[cfg(unix)]
                run(socket, &events, queue, woken);
                #[cfg(not(unix))]
                run(socket, &events, queue);
                let _ = events.unbounded_send(SocketEvent::Closed);
            })
            .expect("a thread can be started");
        outgoing
    }

    type WebSocket = tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>;

    fn tcp(socket: &mut WebSocket) -> Option<&mut std::net::TcpStream> {
        match socket.get_mut() {
            MaybeTlsStream::Plain(stream) => Some(stream),
            MaybeTlsStream::Rustls(stream) => Some(stream.get_mut()),
            _ => None,
        }
    }

    fn would_block(error: &WsError) -> bool {
        matches!(error, WsError::Io(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
    }

    /// One thread reads and writes, sleeping in `poll` until the server
    /// sends something or the app wakes it to send: an idle connection (a
    /// phone with the app in the background) costs no wake-ups.
    #[cfg(unix)]
    fn run(mut socket: WebSocket, events: &UnboundedSender<SocketEvent>, queue: Receiver<String>, woken: std::os::unix::net::UnixStream) {
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;

        let Some(stream) = tcp(&mut socket) else { return };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let socket_fd = stream.as_raw_fd();
        if woken.set_nonblocking(true).is_err() || events.unbounded_send(SocketEvent::Opened).is_err() {
            return;
        }
        // Messages written but not yet all handed to the system.
        let mut unflushed = false;
        loop {
            // Everything that has arrived (TLS may hold more than the system does).
            loop {
                match socket.read() {
                    Ok(Message::Text(text)) => deliver(events, text.as_str()),
                    Ok(Message::Close(_)) => return,
                    Ok(_) => {}
                    Err(e) if would_block(&e) => break,
                    Err(_) => return,
                }
            }
            let mut drained = [0u8; 64];
            while matches!((&woken).read(&mut drained), Ok(n) if n > 0) {}
            loop {
                match queue.try_recv() {
                    Ok(json) => match socket.write(Message::Text(json.into())) {
                        Ok(()) => unflushed = true,
                        Err(e) if would_block(&e) => unflushed = true,
                        Err(_) => return,
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        let _ = socket.close(None);
                        let _ = socket.flush();
                        return;
                    }
                }
            }
            if unflushed {
                match socket.flush() {
                    Ok(()) => unflushed = false,
                    Err(e) if would_block(&e) => {}
                    Err(_) => return,
                }
            }
            if events.is_closed() {
                return;
            }
            let mut fds = [
                libc::pollfd { fd: socket_fd, events: libc::POLLIN | if unflushed { libc::POLLOUT } else { 0 }, revents: 0 },
                libc::pollfd { fd: woken.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: `fds` is a valid array of two pollfd for the call's duration.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, IDLE_POLL_MS) };
            if ready < 0 && std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                return;
            }
        }
    }

    /// Wakes up at the latest this often even when nothing happens, to notice
    /// that the app has gone (it also wakes the thread when it does).
    #[cfg(unix)]
    const IDLE_POLL_MS: libc::c_int = 60_000;

    // Elsewhere one thread both reads and writes: reads time out quickly so
    // queued messages go out promptly.
    #[cfg(not(unix))]
    fn run(mut socket: WebSocket, events: &UnboundedSender<SocketEvent>, queue: Receiver<String>) {
        let poll = Some(Duration::from_millis(25));
        let Some(stream) = tcp(&mut socket) else { return };
        if stream.set_read_timeout(poll).is_err() || events.unbounded_send(SocketEvent::Opened).is_err() {
            return;
        }
        loop {
            loop {
                match queue.try_recv() {
                    Ok(json) => {
                        if socket.send(Message::Text(json.into())).is_err() {
                            return;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        let _ = socket.close(None);
                        return;
                    }
                }
            }
            match socket.read() {
                Ok(Message::Text(text)) => deliver(events, text.as_str()),
                Ok(Message::Close(_)) => return,
                Ok(_) => {}
                Err(e) if would_block(&e) => {}
                Err(_) => return,
            }
            if events.is_closed() {
                return;
            }
        }
    }

    fn settings_path() -> Option<PathBuf> {
        Some(crate::folders::config_dir()?.join("clownnotes").join("settings.json"))
    }

    fn read_settings() -> BTreeMap<String, String> {
        settings_path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn load_setting(key: &str) -> Option<String> {
        read_settings().remove(key)
    }

    pub fn save_setting(key: &str, value: Option<&str>) {
        let Some(path) = settings_path() else { return };
        let mut settings = read_settings();
        match value {
            Some(value) => settings.insert(key.to_owned(), value.to_owned()),
            None => settings.remove(key),
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&settings) {
            // The file holds the session token: keep it private to the user.
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path);
                if let Ok(mut file) = file {
                    let _ = file.write_all(json.as_bytes());
                }
            }
            #[cfg(not(unix))]
            {
                let _ = std::fs::write(&path, json);
            }
        }
    }

    pub fn default_server() -> String {
        "http://localhost:8787".to_owned()
    }

    // The desktop app has no address bar; it reopens where it was closed.
    pub fn launch() -> super::Launch {
        let route = load_setting(super::SETTING_ROUTE).map(|saved| super::Route::parse(&saved)).unwrap_or_default();
        super::Launch { origin: None, client: None, route }
    }

    pub fn set_route(route: &super::Route, _push: bool) {
        // A public link is opened from a browser, never resumed.
        if !matches!(route, super::Route::Share { .. } | super::Route::GithubTicket { .. }) {
            save_setting(super::SETTING_ROUTE, Some(&route.fragment()));
        }
    }

    pub fn route_changes() -> futures::channel::mpsc::UnboundedReceiver<super::Route> {
        // Nothing changes the route from outside the app, so this ends at once.
        futures::channel::mpsc::unbounded().1
    }

    pub fn reload() {}
}

#[cfg(target_family = "wasm")]
mod platform {
    use futures::channel::mpsc::{UnboundedSender, unbounded};
    use futures::{SinkExt, StreamExt};
    use gloo_net::http::{Method, RequestBuilder};
    use gloo_net::websocket::Message;
    use gloo_net::websocket::futures::WebSocket;
    use gpui_kit::BackgroundExecutor;
    use wasm_bindgen_futures::spawn_local;

    use super::{SocketEvent, deliver};

    pub type Outgoing = UnboundedSender<String>;

    pub async fn request(
        _executor: &BackgroundExecutor,
        method: &'static str,
        url: String,
        token: Option<String>,
        body: Option<String>,
    ) -> Result<(u16, String), String> {
        let method = match method {
            "POST" => Method::POST,
            "PATCH" => Method::PATCH,
            "PUT" => Method::PUT,
            "DELETE" => Method::DELETE,
            _ => Method::GET,
        };
        let mut request = RequestBuilder::new(&url).method(method);
        if let Some(token) = &token {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        let response = match body {
            Some(body) => request
                .header("Content-Type", "application/json")
                .body(body)
                .map_err(|e| e.to_string())?
                .send()
                .await,
            None => request.send().await,
        }
        .map_err(|e| e.to_string())?;
        let status = response.status();
        let text = response.text().await.map_err(|e| e.to_string())?;
        Ok((status, text))
    }

    pub type FileHandle = web_sys::File;

    pub fn now_ms() -> i64 {
        js_sys::Date::now() as i64
    }

    pub fn local_offset_ms() -> i64 {
        -(js_sys::Date::new_0().get_timezone_offset() as i64) * 60_000
    }

    async fn post_body(
        url: String,
        token: Option<String>,
        body: wasm_bindgen::JsValue,
        mime: &str,
    ) -> Result<(u16, String), String> {
        let mut request = RequestBuilder::new(&url).method(Method::POST).header("Content-Type", mime);
        if let Some(token) = &token {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        let response = request.body(body).map_err(|e| e.to_string())?.send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        let text = response.text().await.map_err(|e| e.to_string())?;
        Ok((status, text))
    }

    pub async fn send_file(
        _executor: &BackgroundExecutor,
        url: String,
        token: Option<String>,
        file: &FileHandle,
        mime: &'static str,
    ) -> Result<(u16, String), String> {
        // The browser reads the file as it sends it.
        post_body(url, token, file.clone().into(), mime).await
    }

    pub async fn send_bytes(
        _executor: &BackgroundExecutor,
        url: String,
        token: Option<String>,
        bytes: Vec<u8>,
        mime: String,
    ) -> Result<(u16, String), String> {
        let array = js_sys::Uint8Array::from(bytes.as_slice());
        post_body(url, token, array.into(), &mime).await
    }

    pub async fn fetch_bytes(
        _executor: &BackgroundExecutor,
        url: String,
        token: Option<String>,
    ) -> Result<(u16, Vec<u8>), String> {
        let mut request = RequestBuilder::new(&url).method(Method::GET);
        if let Some(token) = &token {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        let bytes = response.binary().await.map_err(|e| e.to_string())?;
        Ok((status, bytes))
    }

    fn files_of(list: Option<web_sys::FileList>) -> Vec<super::PickedFile> {
        let Some(list) = list else { return Vec::new() };
        (0..list.length())
            .filter_map(|i| list.get(i))
            .map(|file| super::PickedFile { name: file.name(), size: file.size() as u64, handle: file })
            .collect()
    }

    pub fn pick_files(
        accept: super::Accept,
        multiple: bool,
        _cx: &mut gpui_kit::App,
    ) -> futures::future::LocalBoxFuture<'static, Vec<super::PickedFile>> {
        use wasm_bindgen::JsCast as _;
        let (sender, receiver) = futures::channel::oneshot::channel();
        let input = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.create_element("input").ok())
            .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok());
        let Some(input) = input else { return Box::pin(async { Vec::new() }) };
        input.set_type("file");
        input.set_multiple(multiple);
        input.set_accept(match accept {
            super::Accept::Any => "",
            super::Accept::Media => "image/*,video/*",
            super::Accept::Import => ".affine,.zip,.md,.markdown,.txt",
        });
        let sender = std::cell::RefCell::new(Some(sender));
        let target = input.clone();
        let on_change = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
            if let Some(sender) = sender.borrow_mut().take() {
                let _ = sender.send(files_of(target.files()));
            }
        });
        input.set_onchange(Some(on_change.as_ref().unchecked_ref()));
        on_change.forget();
        // Called while the click that asked for it is being handled, which
        // browsers require before they show a file chooser.
        input.click();
        Box::pin(async move { receiver.await.unwrap_or_default() })
    }

    pub fn dropped_files() -> futures::channel::mpsc::UnboundedReceiver<super::Dropped> {
        use wasm_bindgen::JsCast as _;
        let (sender, receiver) = unbounded();
        let Some(window) = web_sys::window() else { return receiver };
        let on_drop = {
            let sender = sender.clone();
            wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::DragEvent)>::new(move |event: web_sys::DragEvent| {
                let files = files_of(event.data_transfer().and_then(|d| d.files()));
                if !files.is_empty() {
                    event.prevent_default();
                    let at = Some((event.client_x() as f32, event.client_y() as f32));
                    let _ = sender.unbounded_send(super::Dropped { files, at });
                }
            })
        };
        let on_paste = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::ClipboardEvent)>::new(
            move |event: web_sys::ClipboardEvent| {
                let mut files = files_of(event.clipboard_data().and_then(|d| d.files()));
                // Pasted into the app's text input, GPUI itself hands the
                // pictures it can show to the note or whiteboard being
                // edited (media::pasted); only the other files come here.
                let into_app = event.target().is_some_and(|t| t.is_instance_of::<web_sys::HtmlTextAreaElement>());
                if into_app {
                    files.retain(|file| gpui_kit::ImageFormat::from_mime_type(&file.handle.type_()).is_none());
                }
                if !files.is_empty() {
                    let _ = sender.unbounded_send(super::Dropped { files, at: None });
                }
            },
        );
        // Capturing, so they are seen before the canvas handles the event.
        let _ = window.add_event_listener_with_callback_and_bool("drop", on_drop.as_ref().unchecked_ref(), true);
        let _ = window.add_event_listener_with_callback_and_bool("paste", on_paste.as_ref().unchecked_ref(), true);
        on_drop.forget();
        on_paste.forget();
        receiver
    }

    pub fn send(outgoing: &Outgoing, json: String) -> bool {
        outgoing.unbounded_send(json).is_ok()
    }

    pub fn connect(url: String, events: UnboundedSender<SocketEvent>) -> Outgoing {
        let (outgoing, mut queue) = unbounded::<String>();
        let Ok(socket) = WebSocket::open(&url) else {
            let _ = events.unbounded_send(SocketEvent::Closed);
            return outgoing;
        };
        let (mut sink, mut stream) = socket.split();
        // The browser queues messages sent while the socket is still connecting.
        let _ = events.unbounded_send(SocketEvent::Opened);
        spawn_local(async move {
            while let Some(json) = queue.next().await {
                if sink.send(Message::Text(json)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        spawn_local(async move {
            while let Some(Ok(message)) = stream.next().await {
                if let Message::Text(text) = message {
                    deliver(&events, &text);
                }
            }
            let _ = events.unbounded_send(SocketEvent::Closed);
        });
        outgoing
    }

    fn storage() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok()?
    }

    pub fn load_setting(key: &str) -> Option<String> {
        storage()?.get_item(&format!("clownnotes.{key}")).ok()?
    }

    pub fn save_setting(key: &str, value: Option<&str>) {
        let Some(storage) = storage() else { return };
        let key = format!("clownnotes.{key}");
        let _ = match value {
            Some(value) => storage.set_item(&key, value),
            None => storage.remove_item(&key),
        };
    }

    // A browser client served by a server uses that server; one hosted
    // elsewhere has nothing to suggest.
    pub fn default_server() -> String {
        String::new()
    }

    pub fn launch() -> super::Launch {
        let Some(location) = web_sys::window().map(|window| window.location()) else {
            return super::Launch::default();
        };
        let origin = location.origin().ok().filter(|origin| origin.starts_with("http"));
        let path = location.pathname().unwrap_or_default();
        let route = super::Route::parse(&location.hash().unwrap_or_default());
        super::Launch { client: origin.as_ref().map(|origin| format!("{origin}{path}")), origin, route }
    }

    pub fn set_route(route: &super::Route, push: bool) {
        let Some(window) = web_sys::window() else { return };
        let location = window.location();
        let fragment = route.fragment();
        if location.hash().unwrap_or_default() == fragment {
            return;
        }
        // An empty fragment would leave the old one in place; the bare path clears it.
        let target = if fragment.is_empty() { location.pathname().unwrap_or_else(|_| "/".into()) } else { fragment };
        let Ok(history) = window.history() else { return };
        let none = wasm_bindgen::JsValue::NULL;
        let _ = if push {
            history.push_state_with_url(&none, "", Some(&target))
        } else {
            history.replace_state_with_url(&none, "", Some(&target))
        };
    }

    pub fn route_changes() -> futures::channel::mpsc::UnboundedReceiver<super::Route> {
        use wasm_bindgen::JsCast as _;
        let (sender, receiver) = unbounded();
        let Some(window) = web_sys::window() else { return receiver };
        // Back and Forward fire `popstate`; an address typed or pasted over
        // the current one fires `hashchange` (and `popstate` in some browsers,
        // which is harmless: the same route twice changes nothing).
        for event in ["popstate", "hashchange"] {
            let sender = sender.clone();
            let listener = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
                let hash = web_sys::window().and_then(|w| w.location().hash().ok()).unwrap_or_default();
                let _ = sender.unbounded_send(super::Route::parse(&hash));
            });
            let _ = window.add_event_listener_with_callback(event, listener.as_ref().unchecked_ref());
            // The listeners live as long as the page.
            listener.forget();
        }
        receiver
    }

    pub fn reload() {
        if let Some(window) = web_sys::window() {
            let _ = window.location().reload();
        }
    }
}
