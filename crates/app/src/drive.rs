//! Google Drive, as far as sync needs it (desktop app).
//!
//! [`Drive`] is the handful of operations the sync engine uses; [`DriveHttp`]
//! does them with Drive's REST API (v3) and the tests use an in-memory one.
//! Files are found by their *app properties*: key/value tags only this app
//! can see or search for, so sync never depends on folder or file names the
//! person may change.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::google::{self, AuthError, Grant};
use crate::page::percent_encode;

/// A file's app properties.
pub type Props = BTreeMap<String, String>;

pub fn props(pairs: &[(&str, &str)]) -> Props {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

const FOLDER: &str = "application/vnd.google-apps.folder";

/// Above this, files are sent with a resumable upload: Drive takes at most
/// 5 MB in one plain request.
const SMALL: usize = 4 << 20;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct File {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "md5Checksum")]
    pub md5: Option<String>,
    #[serde(default, rename = "appProperties")]
    pub props: Props,
    #[serde(default)]
    pub trashed: bool,
}

/// The Google account signed in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    /// Stable across renames and email changes.
    pub id: String,
    pub name: String,
    pub email: String,
}

#[derive(Debug, PartialEq)]
pub enum DriveError {
    /// Google no longer accepts the sign-in: sign in again.
    SignedOut,
    /// The file (or the changes token) does not exist any more.
    Missing,
    /// Offline, Google unwell, or a limit reached: try again later.
    Net(String),
}

impl std::fmt::Display for DriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriveError::SignedOut => f.write_str("Sign in to Google again to sync"),
            DriveError::Missing => f.write_str("not found in Google Drive"),
            DriveError::Net(message) => f.write_str(message),
        }
    }
}

pub type DriveResult<T> = Result<T, DriveError>;

pub trait Drive: Send + Sync {
    fn about(&self) -> DriveResult<Account>;
    /// Every file (or folder) not in the trash with all these properties.
    fn find(&self, props: &[(&str, &str)]) -> DriveResult<Vec<File>>;
    /// A folder; at the top of My Drive without a parent.
    fn create_folder(&self, name: &str, parent: Option<&str>, props: Props) -> DriveResult<File>;
    fn create_file(&self, name: &str, parent: &str, props: Props, bytes: &[u8]) -> DriveResult<File>;
    /// Replaces a file's content; [`DriveError::Missing`] when it is gone.
    fn update_file(&self, id: &str, bytes: &[u8]) -> DriveResult<File>;
    /// Moves a file to Drive's trash (emptied by Google after 30 days).
    fn trash(&self, id: &str) -> DriveResult<()>;
    fn download(&self, id: &str) -> DriveResult<Vec<u8>>;
    /// A token for [`Drive::changes`] from now on.
    fn start_token(&self) -> DriveResult<String>;
    /// Files changed since `token` (not trashed or removed ones) and the
    /// token to ask with next time.
    fn changes(&self, token: &str) -> DriveResult<(Vec<File>, String)>;
}

/// The query for files with all these app properties.
fn query(props: &[(&str, &str)]) -> String {
    let quote = |s: &str| s.replace('\\', "\\\\").replace('\'', "\\'");
    let mut parts: Vec<String> = props
        .iter()
        .map(|(k, v)| format!("appProperties has {{ key='{}' and value='{}' }}", quote(k), quote(v)))
        .collect();
    parts.push("trashed=false".into());
    parts.join(" and ")
}

const FILE_FIELDS: &str = "id,name,md5Checksum,appProperties,trashed";

/// Drive over HTTPS, with access tokens from a [`Grant`].
pub struct DriveHttp {
    grant: Grant,
    api: String,
    auth: Mutex<Auth>,
    agent: ureq::Agent,
}

struct Auth {
    access: Option<(String, Instant)>,
}

struct Answer {
    location: Option<String>,
    body: Vec<u8>,
}

impl Answer {
    fn json<T: serde::de::DeserializeOwned>(&self) -> DriveResult<T> {
        serde_json::from_slice(&self.body).map_err(|e| DriveError::Net(format!("unexpected answer from Google Drive: {e}")))
    }
}

impl DriveHttp {
    pub fn new(grant: Grant, access: Option<(String, Instant)>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .into();
        Self { grant, api: google::api_url(), auth: Mutex::new(Auth { access }), agent }
    }

    /// An access token, made afresh when the last one is (nearly) expired
    /// or when `renew` says Google turned it down.
    fn token(&self, renew: bool) -> DriveResult<String> {
        let mut auth = self.auth.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((token, expires)) = &auth.access
            && !renew
            && *expires > Instant::now() + Duration::from_secs(60)
        {
            return Ok(token.clone());
        }
        let stale = if renew { auth.access.as_ref().map(|(token, _)| token.clone()) } else { None };
        match self.grant.access_token(stale.as_deref()) {
            Ok((token, expires)) => {
                auth.access = Some((token.clone(), expires));
                Ok(token)
            }
            Err(AuthError::Revoked) => Err(DriveError::SignedOut),
            Err(AuthError::Other(message)) => Err(DriveError::Net(message)),
        }
    }

    fn send(&self, method: &str, url: &str, content_type: Option<&str>, body: &[u8]) -> DriveResult<Answer> {
        let mut renew = false;
        loop {
            let token = self.token(renew)?;
            let mut request = ureq::http::Request::builder()
                .method(method)
                .uri(url)
                .header("Authorization", format!("Bearer {token}"));
            if let Some(content_type) = content_type {
                request = request.header("Content-Type", content_type);
            }
            let request = request.body(body.to_vec()).map_err(|e| DriveError::Net(e.to_string()))?;
            let mut response =
                self.agent.run(request).map_err(|e| DriveError::Net(format!("Could not reach Google Drive: {e}")))?;
            let status = response.status().as_u16();
            let location = response.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_owned);
            let body = response
                .body_mut()
                .with_config()
                .limit(u64::MAX)
                .read_to_vec()
                .map_err(|e| DriveError::Net(format!("Could not read from Google Drive: {e}")))?;
            match status {
                200..=299 => return Ok(Answer { location, body }),
                401 if !renew => renew = true,
                401 => return Err(DriveError::SignedOut),
                404 => return Err(DriveError::Missing),
                _ => {
                    let text = String::from_utf8_lossy(&body);
                    // Losing the Drive permission reads as a sign-in to redo.
                    if status == 403 && text.contains("insufficient") {
                        return Err(DriveError::SignedOut);
                    }
                    return Err(DriveError::Net(format!("Google Drive answered with status {status}: {}", text.trim())));
                }
            }
        }
    }

    fn files_url(&self) -> String {
        format!("{}/drive/v3/files", self.api)
    }

    fn upload_url(&self) -> String {
        format!("{}/upload/drive/v3/files", self.api)
    }

    /// Sends file content to a resumable upload session started by `start`.
    fn resumable(&self, start: Answer, bytes: &[u8]) -> DriveResult<File> {
        let session = start.location.ok_or_else(|| DriveError::Net("Google Drive gave no upload address".into()))?;
        self.send("PUT", &session, Some("application/octet-stream"), bytes)?.json()
    }
}

impl Drive for DriveHttp {
    fn about(&self) -> DriveResult<Account> {
        #[derive(Deserialize)]
        struct About {
            user: User,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct User {
            #[serde(default)]
            display_name: String,
            #[serde(default)]
            email_address: String,
            permission_id: String,
        }
        let url = format!("{}/drive/v3/about?fields=user(displayName,emailAddress,permissionId)", self.api);
        let about: About = self.send("GET", &url, None, &[])?.json()?;
        Ok(Account { id: about.user.permission_id, name: about.user.display_name, email: about.user.email_address })
    }

    fn find(&self, props: &[(&str, &str)]) -> DriveResult<Vec<File>> {
        #[derive(Deserialize)]
        struct Page {
            #[serde(default)]
            files: Vec<File>,
            #[serde(default, rename = "nextPageToken")]
            next: Option<String>,
        }
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url = format!(
                "{}?q={}&spaces=drive&pageSize=1000&fields=nextPageToken,files({FILE_FIELDS})",
                self.files_url(),
                percent_encode(&query(props))
            );
            if let Some(token) = &page_token {
                url.push_str(&format!("&pageToken={}", percent_encode(token)));
            }
            let page: Page = self.send("GET", &url, None, &[])?.json()?;
            out.extend(page.files);
            match page.next {
                Some(next) => page_token = Some(next),
                None => return Ok(out),
            }
        }
    }

    fn create_folder(&self, name: &str, parent: Option<&str>, props: Props) -> DriveResult<File> {
        let mut meta = serde_json::json!({ "name": name, "mimeType": FOLDER, "appProperties": props });
        if let Some(parent) = parent {
            meta["parents"] = serde_json::json!([parent]);
        }
        let url = format!("{}?fields={FILE_FIELDS}", self.files_url());
        self.send("POST", &url, Some("application/json"), meta.to_string().as_bytes())?.json()
    }

    fn create_file(&self, name: &str, parent: &str, props: Props, bytes: &[u8]) -> DriveResult<File> {
        let meta = serde_json::json!({ "name": name, "parents": [parent], "appProperties": props }).to_string();
        if bytes.len() > SMALL {
            let url = format!("{}?uploadType=resumable&fields={FILE_FIELDS}", self.upload_url());
            let start = self.send("POST", &url, Some("application/json; charset=UTF-8"), meta.as_bytes())?;
            return self.resumable(start, bytes);
        }
        let boundary = format!("clownnotes{}", google_boundary());
        let mut body = Vec::with_capacity(bytes.len() + meta.len() + 200);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let url = format!("{}?uploadType=multipart&fields={FILE_FIELDS}", self.upload_url());
        self.send("POST", &url, Some(&format!("multipart/related; boundary={boundary}")), &body)?.json()
    }

    fn update_file(&self, id: &str, bytes: &[u8]) -> DriveResult<File> {
        if bytes.len() > SMALL {
            let url = format!("{}/{id}?uploadType=resumable&fields={FILE_FIELDS}", self.upload_url());
            let start = self.send("PATCH", &url, Some("application/json; charset=UTF-8"), b"{}")?;
            return self.resumable(start, bytes);
        }
        let url = format!("{}/{id}?uploadType=media&fields={FILE_FIELDS}", self.upload_url());
        self.send("PATCH", &url, Some("application/octet-stream"), bytes)?.json()
    }

    fn trash(&self, id: &str) -> DriveResult<()> {
        let url = format!("{}/{id}?fields=id", self.files_url());
        self.send("PATCH", &url, Some("application/json"), br#"{"trashed":true}"#).map(|_| ())
    }

    fn download(&self, id: &str) -> DriveResult<Vec<u8>> {
        let url = format!("{}/{id}?alt=media", self.files_url());
        Ok(self.send("GET", &url, None, &[])?.body)
    }

    fn start_token(&self) -> DriveResult<String> {
        #[derive(Deserialize)]
        struct Start {
            #[serde(rename = "startPageToken")]
            token: String,
        }
        let url = format!("{}/drive/v3/changes/startPageToken", self.api);
        Ok(self.send("GET", &url, None, &[])?.json::<Start>()?.token)
    }

    fn changes(&self, token: &str) -> DriveResult<(Vec<File>, String)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            changes: Vec<Change>,
            next_page_token: Option<String>,
            new_start_page_token: Option<String>,
        }
        #[derive(Deserialize)]
        struct Change {
            #[serde(default)]
            removed: bool,
            file: Option<File>,
        }
        let mut out = Vec::new();
        let mut token = token.to_owned();
        loop {
            let url = format!(
                "{}/drive/v3/changes?pageToken={}&spaces=drive&pageSize=1000&fields=nextPageToken,newStartPageToken,changes(removed,file({FILE_FIELDS}))",
                self.api,
                percent_encode(&token)
            );
            let page: Page = match self.send("GET", &url, None, &[]) {
                Ok(answer) => answer.json()?,
                // A token Drive no longer knows: start over with a full look.
                Err(DriveError::Net(message)) if message.contains("status 400") => return Err(DriveError::Missing),
                Err(e) => return Err(e),
            };
            out.extend(page.changes.into_iter().filter(|c| !c.removed).filter_map(|c| c.file).filter(|f| !f.trashed));
            match (page.new_start_page_token, page.next_page_token) {
                (Some(next), _) => return Ok((out, next)),
                (None, Some(next)) => token = next,
                (None, None) => return Err(DriveError::Net("Google Drive gave no changes token".into())),
            }
        }
    }
}

fn google_boundary() -> String {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Drive in memory, for tests: one instance stands for one person's Drive
/// shared by several devices.
#[cfg(test)]
pub mod memory {
    use super::*;

    #[derive(Default)]
    pub struct MemoryDrive {
        state: Mutex<State>,
        /// Set to make every call fail as if offline.
        pub offline: std::sync::atomic::AtomicBool,
        /// Set to make every call fail as if the sign-in was revoked.
        pub revoked: std::sync::atomic::AtomicBool,
    }

    #[derive(Default)]
    struct State {
        files: Vec<(File, Option<String>, Vec<u8>)>,
        /// File ids in the order they changed; a token is an index into it.
        log: Vec<String>,
        next_id: u32,
    }

    impl MemoryDrive {
        fn check(&self) -> DriveResult<std::sync::MutexGuard<'_, State>> {
            use std::sync::atomic::Ordering;
            if self.offline.load(Ordering::Relaxed) {
                return Err(DriveError::Net("offline".into()));
            }
            if self.revoked.load(Ordering::Relaxed) {
                return Err(DriveError::SignedOut);
            }
            Ok(self.state.lock().unwrap())
        }

        /// Whether a file is in the trash.
        pub fn trashed(&self, name: &str) -> bool {
            self.state.lock().unwrap().files.iter().any(|(f, _, _)| f.name == name && f.trashed)
        }

        /// How many files have this name, and how many of them are trashed.
        pub fn copies(&self, name: &str) -> (usize, usize) {
            let state = self.state.lock().unwrap();
            let named: Vec<bool> = state.files.iter().filter(|(f, _, _)| f.name == name).map(|(f, _, _)| f.trashed).collect();
            (named.len(), named.iter().filter(|trashed| **trashed).count())
        }

        /// The names of all files and folders, oldest first.
        pub fn names(&self) -> Vec<String> {
            self.state.lock().unwrap().files.iter().map(|(f, _, _)| f.name.clone()).collect()
        }

        /// How many files (not folders) there are.
        pub fn file_count(&self) -> usize {
            self.state.lock().unwrap().files.iter().filter(|(f, _, _)| f.md5.is_some()).count()
        }

        fn add(state: &mut State, name: &str, parent: Option<&str>, props: Props, bytes: Option<&[u8]>) -> File {
            state.next_id += 1;
            let file = File {
                id: format!("f{}", state.next_id),
                name: name.to_owned(),
                md5: bytes.map(md5ish),
                props,
                trashed: false,
            };
            state.files.push((file.clone(), parent.map(str::to_owned), bytes.unwrap_or_default().to_vec()));
            state.log.push(file.id.clone());
            file
        }
    }

    /// Stands in for MD5: any digest of the content does.
    fn md5ish(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(bytes).iter().take(8).map(|b| format!("{b:02x}")).collect()
    }

    impl Drive for MemoryDrive {
        fn about(&self) -> DriveResult<Account> {
            drop(self.check()?);
            Ok(Account { id: "acct".into(), name: "Ann".into(), email: "ann@example.com".into() })
        }

        fn find(&self, props: &[(&str, &str)]) -> DriveResult<Vec<File>> {
            let state = self.check()?;
            Ok(state
                .files
                .iter()
                .map(|(f, _, _)| f)
                .filter(|f| !f.trashed && props.iter().all(|(k, v)| f.props.get(*k).map(String::as_str) == Some(*v)))
                .cloned()
                .collect())
        }

        fn create_folder(&self, name: &str, parent: Option<&str>, props: Props) -> DriveResult<File> {
            let mut state = self.check()?;
            Ok(Self::add(&mut state, name, parent, props, None))
        }

        fn create_file(&self, name: &str, parent: &str, props: Props, bytes: &[u8]) -> DriveResult<File> {
            let mut state = self.check()?;
            if !state.files.iter().any(|(f, _, _)| f.id == parent) {
                return Err(DriveError::Missing);
            }
            Ok(Self::add(&mut state, name, Some(parent), props, Some(bytes)))
        }

        fn update_file(&self, id: &str, bytes: &[u8]) -> DriveResult<File> {
            let mut state = self.check()?;
            let entry = state.files.iter_mut().find(|(f, _, _)| f.id == id).ok_or(DriveError::Missing)?;
            entry.0.md5 = Some(md5ish(bytes));
            entry.2 = bytes.to_vec();
            let file = entry.0.clone();
            state.log.push(id.to_owned());
            Ok(file)
        }

        fn trash(&self, id: &str) -> DriveResult<()> {
            let mut state = self.check()?;
            let entry = state.files.iter_mut().find(|(f, _, _)| f.id == id).ok_or(DriveError::Missing)?;
            entry.0.trashed = true;
            state.log.push(id.to_owned());
            Ok(())
        }

        fn download(&self, id: &str) -> DriveResult<Vec<u8>> {
            let state = self.check()?;
            state.files.iter().find(|(f, _, _)| f.id == id).map(|(_, _, b)| b.clone()).ok_or(DriveError::Missing)
        }

        fn start_token(&self) -> DriveResult<String> {
            Ok(self.check()?.log.len().to_string())
        }

        fn changes(&self, token: &str) -> DriveResult<(Vec<File>, String)> {
            let state = self.check()?;
            let from: usize = token.parse().map_err(|_| DriveError::Missing)?;
            let ids = state.log.get(from..).ok_or(DriveError::Missing)?;
            // Like Drive's own feed here: trashed files are left out.
            let files = ids
                .iter()
                .filter_map(|id| state.files.iter().find(|(f, _, _)| &f.id == id))
                .map(|(f, _, _)| f.clone())
                .filter(|f| !f.trashed)
                .collect();
            Ok((files, state.log.len().to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_match_on_app_properties() {
        assert_eq!(
            query(&[("space", "ab"), ("kind", "it's")]),
            "appProperties has { key='space' and value='ab' } and appProperties has { key='kind' and value='it\\'s' } and trashed=false"
        );
    }

    #[test]
    fn files_read_from_drive_json() {
        let file: File = serde_json::from_str(r#"{"id":"1","name":"a","md5Checksum":"x","appProperties":{"k":"v"}}"#).unwrap();
        assert_eq!(file.props, props(&[("k", "v")]));
        assert_eq!(file.md5.as_deref(), Some("x"));
        let folder: File = serde_json::from_str(r#"{"id":"2"}"#).unwrap();
        assert!(folder.props.is_empty() && folder.md5.is_none());
    }
}
