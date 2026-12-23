//! The realtime sync endpoint. See `clown_core::proto` for the messages.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use clown_core::proto::{ClientMsg, CursorAt, ServerMsg, b64_decode, b64_encode};
use clown_core::{Id, User, Viewer};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::AppState;
use crate::error::AppResult;
use crate::hub::{CursorMove, Live};
use crate::ops;

#[derive(Deserialize)]
pub struct WsQuery {
    /// Browsers cannot set headers on a WebSocket, so the token travels here.
    token: String,
}

pub async fn handler(
    State(state): State<AppState>,
    Query(query): Query<WsQuery>,
    upgrade: WebSocketUpgrade,
) -> AppResult<Response> {
    // Listening from before the check, so being shut out right after it is heard.
    let shut_out = state.hub.shut_out.subscribe();
    let session = state.store.authenticate(&query.token)?;
    Ok(upgrade.on_upgrade(move |socket| serve(socket, state, session.user, shut_out)))
}

// Connection ids start at 1; 0 marks changes made by the server itself.
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

/// How many cursor moves a connection may send in a second; the app sends
/// about twelve. More are dropped.
const CURSOR_MOVES: u32 = 30;

/// Counts a connection's cursor moves, a second at a time.
struct Allowance {
    since: Instant,
    used: u32,
}

impl Allowance {
    fn take(&mut self) -> bool {
        if self.since.elapsed() >= Duration::from_secs(1) {
            *self = Self { since: Instant::now(), used: 0 };
        }
        self.used += 1;
        self.used <= CURSOR_MOVES
    }
}

fn viewer(user: &User) -> Viewer {
    Viewer { id: user.id.clone(), name: user.display_name.clone() }
}

async fn serve(socket: WebSocket, state: AppState, user: User, mut shut_out: Receiver<Id>) {
    let connection = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
    let (mut sink, mut stream) = socket.split();
    let (out, mut outbox) = mpsc::unbounded_channel::<ServerMsg>();
    let mut events = state.hub.events.subscribe();
    let mut presence = state.hub.presence.subscribe();
    let mut inboxes = state.hub.inboxes.subscribe();
    let mut pages: HashMap<Id, (Arc<Live>, JoinHandle<()>)> = HashMap::new();
    let mut orgs: HashSet<Id> = HashSet::new();
    let mut allowance = Allowance { since: Instant::now(), used: 0 };

    loop {
        tokio::select! {
            who = shut_out.recv() => match who {
                Ok(id) if id != user.id => {}
                // Missed notices: look whether the account may still sign in.
                Err(RecvError::Lagged(_)) if state.store.user(&user.id).is_ok_and(|user| !user.disabled) => {}
                _ => break,
            },
            incoming = stream.next() => {
                let text = match incoming {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                };
                let Ok(msg) = serde_json::from_str::<ClientMsg>(text.as_str()) else {
                    let _ = out.send(ServerMsg::Error { message: "unreadable message".into() });
                    continue;
                };
                if let ClientMsg::Cursor { page, at } = msg {
                    // Access was checked when the page was subscribed; for
                    // any other page there is nobody to tell.
                    if let Some((live, _)) = pages.get(&page)
                        && allowance.take()
                        && at.as_ref().is_none_or(CursorAt::is_sensible)
                    {
                        live.move_cursor(connection, viewer(&user), at);
                    }
                    continue;
                }
                if let Err(e) = handle(&state, &user, connection, msg, &out, &mut pages, &mut orgs) {
                    let _ = out.send(ServerMsg::Error { message: e.message() });
                }
            }
            Some(msg) = outbox.recv() => {
                let Ok(json) = serde_json::to_string(&msg) else { continue };
                if sink.send(Message::Text(json.into())).await.is_err() {
                    break;
                }
            }
            event = events.recv() => match event {
                Ok(event) => {
                    if orgs.contains(&event.org_id) {
                        let _ = out.send(event.msg);
                    }
                }
                // Missed notices: have the client refetch what it is watching.
                Err(RecvError::Lagged(_)) => {
                    for org in &orgs {
                        let _ = out.send(ServerMsg::TreeChanged { org: org.clone() });
                    }
                }
                Err(RecvError::Closed) => break,
            },
            whose = inboxes.recv() => match whose {
                Ok(id) if id != user.id => {}
                // Theirs, or missed notices: it may have been theirs.
                Ok(_) | Err(RecvError::Lagged(_)) => {
                    let _ = out.send(ServerMsg::InboxChanged);
                }
                Err(RecvError::Closed) => break,
            },
            change = presence.recv() => match change {
                Ok(change) => {
                    if pages.contains_key(&change.page_id) {
                        let _ = out.send(ServerMsg::Presence { page: change.page_id, viewers: change.viewers });
                    }
                }
                // Missed notices: send the current state of every open page.
                Err(RecvError::Lagged(_)) => {
                    for page in pages.keys() {
                        let viewers = state.hub.viewers(page);
                        let _ = out.send(ServerMsg::Presence { page: page.clone(), viewers });
                    }
                }
                Err(RecvError::Closed) => break,
            }
        }
    }
    for (page, (live, forwarder)) in pages {
        forwarder.abort();
        live.move_cursor(connection, viewer(&user), None);
        state.hub.leave(&page, connection);
    }
}

fn handle(
    state: &AppState,
    user: &User,
    connection: u64,
    msg: ClientMsg,
    out: &mpsc::UnboundedSender<ServerMsg>,
    pages: &mut HashMap<Id, (Arc<Live>, JoinHandle<()>)>,
    orgs: &mut HashSet<Id>,
) -> AppResult<()> {
    match msg {
        ClientMsg::Ping => {
            let _ = out.send(ServerMsg::Pong);
        }
        ClientMsg::WatchOrg { org } => {
            ops::require_org(state, user, &org)?;
            orgs.insert(org);
        }
        ClientMsg::Subscribe { page } => {
            if pages.contains_key(&page) {
                return Ok(());
            }
            let meta = ops::require_page(state, user, &page)?;
            let live = state.hub.open(&meta)?;
            // Subscribe before taking the snapshot so no update falls between
            // the two; one that is in both is merged twice, which is harmless.
            let mut updates = live.updates.subscribe();
            let mut moves = live.cursor_moves.subscribe();
            let _ = out.send(ServerMsg::Snapshot {
                page: page.clone(),
                data: b64_encode(&state.hub.snapshot(&live)),
            });
            // A person's own other windows are not shown to them.
            let me = user.id.clone();
            let cursor = |page: &Id, CursorMove { connection, viewer, at }| ServerMsg::Cursor {
                page: page.clone(),
                connection,
                viewer,
                at,
            };
            for other in live.cursors().into_iter().filter(|other| other.viewer.id != me) {
                let _ = out.send(cursor(&page, other));
            }
            let forwarder = tokio::spawn({
                let (out, live, hub, page) = (out.clone(), live.clone(), state.hub.clone(), page.clone());
                async move {
                    loop {
                        let msg = tokio::select! {
                            // Edits first: a cursor may be in text just written.
                            biased;
                            update = updates.recv() => match update {
                                Ok(update) if update.origin == connection => continue,
                                Ok(update) => ServerMsg::Update { page: page.clone(), data: b64_encode(&update.data) },
                                // Fell behind: the full document brings the client up to date.
                                Err(RecvError::Lagged(_)) => {
                                    ServerMsg::Snapshot { page: page.clone(), data: b64_encode(&hub.snapshot(&live)) }
                                }
                                Err(RecvError::Closed) => break,
                            },
                            moved = moves.recv() => match moved {
                                Ok(moved) if moved.viewer.id == me => continue,
                                Ok(moved) => cursor(&page, moved),
                                // The next move tells where it is.
                                Err(RecvError::Lagged(_)) => continue,
                                Err(RecvError::Closed) => break,
                            },
                        };
                        if out.send(msg).is_err() {
                            break;
                        }
                    }
                }
            });
            pages.insert(page.clone(), (live, forwarder));
            // After the insert, so this connection hears its own arrival and
            // with it learns who is already here.
            state.hub.join(&page, connection, viewer(user));
        }
        ClientMsg::Unsubscribe { page } => {
            if let Some((live, forwarder)) = pages.remove(&page) {
                forwarder.abort();
                live.move_cursor(connection, viewer(user), None);
                state.hub.leave(&page, connection);
            }
        }
        // Taken care of by the caller, which counts them.
        ClientMsg::Cursor { .. } => {}
        ClientMsg::Update { page, data } => {
            // Access was checked when the page was subscribed.
            let Some((live, _)) = pages.get(&page) else {
                return Err(crate::error::AppError::bad("subscribe to a page before sending updates for it"));
            };
            let bytes = b64_decode(&data).ok_or_else(|| crate::error::AppError::bad("update is not valid base64"))?;
            state.hub.apply_remote(live, bytes, connection, &user.id)?;
        }
    }
    Ok(())
}
