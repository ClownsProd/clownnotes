//! Accounts: the servers signed in to from this device, its local notes and
//! its notes synced through Google Drive, and what each had open.
//!
//! The open account works from the flat settings the app always used
//! (`server`, `token`, `mode`, `org`, `route`), so nothing had to migrate.
//! This list, the setting `accounts`, remembers every account besides:
//! leaving one writes its organization and page into its entry, and opening
//! one writes its entry back into the flat settings (see `app.rs`).

use serde::{Deserialize, Serialize};

use crate::net;

const SETTING_ACCOUNTS: &str = "accounts";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Server,
    /// The notes kept on this device, without a server.
    Local,
    /// The notes synced through Google Drive (one Google account at a time).
    Drive,
}

/// One account, as remembered between sessions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub kind: Kind,
    /// The server's address (servers only).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    /// The user's id on that server (servers only): one server can have
    /// several accounts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    /// How the menu names it: the user name, or the Google address.
    #[serde(default)]
    pub name: String,
    /// The session (servers only). An account whose session the server
    /// rejected keeps its entry without one, out of the menu, so that
    /// signing in again returns to what it had open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The organization open when it was left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// The page (or screen) open when it was left, as a route fragment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// The pages opened last, in any of its organizations, the latest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<String>,
}

/// How many of the pages opened last are remembered.
const RECENT: usize = 30;

impl Account {
    pub fn server(server: &str, user: &str, name: &str, token: Option<String>) -> Self {
        Self {
            kind: Kind::Server,
            server: server.to_owned(),
            user: user.to_owned(),
            name: name.to_owned(),
            token,
            org: None,
            route: None,
            recent: Vec::new(),
        }
    }

    pub fn local() -> Self {
        Self::other(Kind::Local, "")
    }

    pub fn drive(email: &str) -> Self {
        Self::other(Kind::Drive, email)
    }

    fn other(kind: Kind, name: &str) -> Self {
        Self {
            kind,
            server: String::new(),
            user: String::new(),
            name: name.to_owned(),
            token: None,
            org: None,
            route: None,
            recent: Vec::new(),
        }
    }

    /// Whether both are the same account, whatever each has open.
    pub fn same(&self, other: &Account) -> bool {
        self.kind == other.kind && self.server == other.server && self.user == other.user
    }

    /// The server's address without its scheme.
    pub fn host(&self) -> &str {
        self.server.split_once("://").map_or(self.server.as_str(), |(_, rest)| rest)
    }

    /// The account's name in menus.
    pub fn label(&self) -> String {
        match self.kind {
            Kind::Server => {
                let host = self.host();
                if self.name.is_empty() { host.to_owned() } else { format!("{} · {host}", self.name) }
            }
            Kind::Local => "Local notes".to_owned(),
            Kind::Drive if self.name.is_empty() => "Google Drive".to_owned(),
            Kind::Drive => format!("Google Drive · {}", self.name),
        }
    }
}

/// Every account remembered here.
pub fn load() -> Vec<Account> {
    net::load_setting(SETTING_ACCOUNTS).and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default()
}

fn save(accounts: &[Account]) {
    let json = (!accounts.is_empty()).then(|| serde_json::to_string(accounts).unwrap_or_default());
    net::save_setting(SETTING_ACCOUNTS, json.as_deref());
}

fn change(edit: impl FnOnce(&mut Vec<Account>)) {
    let mut accounts = load();
    edit(&mut accounts);
    save(&accounts);
}

/// The accounts to offer for opening: servers with a session, then Drive
/// and the local notes where this platform has them.
pub fn offered(accounts: &[Account], native: bool) -> Vec<Account> {
    let mut offered: Vec<Account> =
        accounts.iter().filter(|a| a.kind == Kind::Server && a.token.is_some()).cloned().collect();
    if native {
        offered.extend(accounts.iter().filter(|a| a.kind == Kind::Drive).cloned());
        offered.push(accounts.iter().find(|a| a.kind == Kind::Local).cloned().unwrap_or_else(Account::local));
    }
    offered
}

/// The accounts to offer on this platform.
pub fn offered_here() -> Vec<Account> {
    offered(&load(), cfg!(not(target_family = "wasm")))
}

/// Adds `account` or updates its entry: its name and session are the new
/// ones; what it had open is kept unless `account` tells, and the pages
/// opened last are always the entry's own.
fn upsert(accounts: &mut Vec<Account>, account: &Account) {
    match accounts.iter_mut().find(|a| a.same(account)) {
        Some(entry) => {
            let (org, route) = (entry.org.take(), entry.route.take());
            let recent = std::mem::take(&mut entry.recent);
            *entry = Account {
                org: account.org.clone().or(org),
                route: account.route.clone().or(route),
                recent,
                ..account.clone()
            };
        }
        None => accounts.push(account.clone()),
    }
}

/// Remembers the account that just opened. There is one Drive account: a
/// sign-in with another Google account replaces it.
pub fn remember(account: &Account) {
    change(|accounts| {
        if account.kind == Kind::Drive {
            accounts.retain(|a| a.kind != Kind::Drive || a.same(account));
        }
        upsert(accounts, account);
    });
}

/// Remembers what `account` had open when it was left.
pub fn remember_open(account: &Account, org: Option<String>, route: Option<String>) {
    change(|accounts| upsert(accounts, &Account { org, route, ..account.clone() }));
}

/// Remembers that `page` was opened in `account`.
pub fn opened(account: &Account, page: &str) {
    change(|accounts| {
        if let Some(entry) = accounts.iter_mut().find(|a| a.same(account)) {
            put_first(&mut entry.recent, page);
        }
    });
}

fn put_first(recent: &mut Vec<String>, page: &str) {
    recent.retain(|id| id != page);
    recent.insert(0, page.to_owned());
    recent.truncate(RECENT);
}

/// The pages opened last in `account`, the latest first.
pub fn recent(account: &Account) -> Vec<String> {
    load().into_iter().find(|a| a.same(account)).map(|a| a.recent).unwrap_or_default()
}

/// The entry of the account with this server and user, if any.
pub fn find_server(server: &str, user: &str) -> Option<Account> {
    load().into_iter().find(|a| a.kind == Kind::Server && a.server == server && a.user == user)
}

/// Forgets an account: signed out of.
pub fn forget(account: &Account) {
    change(|accounts| accounts.retain(|a| !a.same(account)));
}

/// Forgets a session the server rejected, keeping the rest of its entry.
pub fn drop_token(token: &str) {
    change(|accounts| drop_token_in(accounts, token));
}

fn drop_token_in(accounts: &mut [Account], token: &str) {
    for account in accounts.iter_mut().filter(|a| a.token.as_deref() == Some(token)) {
        account.token = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(url: &str, user: &str, token: &str) -> Account {
        Account::server(url, user, user, Some(token.to_owned()))
    }

    #[test]
    fn updating_an_account_keeps_what_it_had_open() {
        let mut accounts = Vec::new();
        upsert(&mut accounts, &server("https://a.example", "u1", "t1"));
        let left = Account { org: Some("o1".into()), route: Some("#/page/p1".into()), ..accounts[0].clone() };
        upsert(&mut accounts, &left);
        // Signing in again: a new session, the same place open.
        upsert(&mut accounts, &server("https://a.example", "u1", "t2"));
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].token.as_deref(), Some("t2"));
        assert_eq!(accounts[0].org.as_deref(), Some("o1"));
        assert_eq!(accounts[0].route.as_deref(), Some("#/page/p1"));
        // Another user on the same server is another account.
        upsert(&mut accounts, &server("https://a.example", "u2", "t3"));
        assert_eq!(accounts.len(), 2);
    }

    #[test]
    fn the_pages_opened_last_are_kept_latest_first() {
        let mut recent = Vec::new();
        for page in ["a", "b", "a", "c"] {
            put_first(&mut recent, page);
        }
        assert_eq!(recent, ["c", "a", "b"]);
        (0..100).for_each(|n| put_first(&mut recent, &n.to_string()));
        assert_eq!((recent.len(), recent[0].as_str()), (RECENT, "99"));
        // Opening the account again, or leaving it, does not lose them.
        let mut accounts = vec![Account { recent, ..server("https://a.example", "u1", "t1") }];
        upsert(&mut accounts, &server("https://a.example", "u1", "t2"));
        assert_eq!(accounts[0].recent.len(), RECENT);
    }

    #[test]
    fn offered_accounts_have_a_session_and_local_notes_come_last() {
        let mut rejected = server("https://b.example", "u1", "t2");
        rejected.token = None;
        let accounts = vec![Account::drive("me@example.com"), server("https://a.example", "u1", "t1"), rejected];
        let native = offered(&accounts, true);
        let kinds: Vec<Kind> = native.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, [Kind::Server, Kind::Drive, Kind::Local]);
        assert_eq!(native[0].server, "https://a.example");
        // The browser has neither local notes nor Drive (yet).
        assert_eq!(offered(&accounts, false).len(), 1);
    }

    #[test]
    fn a_rejected_session_is_dropped_but_the_entry_stays() {
        let mut accounts = vec![server("https://a.example", "u1", "t1"), server("https://b.example", "u1", "t2")];
        drop_token_in(&mut accounts, "t1");
        assert_eq!(accounts[0].token, None);
        assert_eq!(accounts[1].token.as_deref(), Some("t2"));
    }

    #[test]
    fn labels_name_the_user_and_the_host() {
        assert_eq!(server("https://notes.example.com", "ann", "t").label(), "ann · notes.example.com");
        assert_eq!(Account::local().label(), "Local notes");
        assert_eq!(Account::drive("me@example.com").label(), "Google Drive · me@example.com");
    }

    #[test]
    fn the_list_round_trips_through_json() {
        let accounts = vec![server("https://a.example", "u1", "t1"), Account::local()];
        let json = serde_json::to_string(&accounts).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Account>>(&json).unwrap(), accounts);
    }
}
