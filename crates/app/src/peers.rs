//! Where the others on a page are: their carets and selections in the note,
//! their pointers and what they have selected on the whiteboard. And telling
//! them where this person is.

use std::time::Duration;

use clown_core::proto::{CursorAt, MAX_SELECTED};
use clown_core::{Id, Viewer};
use gpui_kit::*;

use crate::net;
use crate::page::{Mode, PageEvent, PageView};
use crate::rich::{PeerCaret, RichEditor};
use crate::theme;

/// The least time between two messages about this person's cursor.
const TELL_EVERY: i64 = 80;
/// How long a name stays by a caret after it moved.
const NAMED: i64 = 2_000;
/// How long someone shows after they last moved.
const SHOWN: i64 = 30_000;
/// How long a pointer takes to get where it moved to: about until the next
/// message, so that it moves rather than jumps.
const GLIDE: i64 = 90;
const GLIDE_STEP: i64 = 33;

pub struct Peer {
    connection: u64,
    pub viewer: Viewer,
    pub at: CursorAt,
    moved: i64,
    /// Where the pointer comes from, while it glides.
    from: Option<(f64, f64)>,
}

impl Peer {
    /// Where their pointer is drawn at `now`.
    pub fn pointer(&self, now: i64) -> Option<(f64, f64)> {
        let CursorAt::Board { pointer: Some(to), .. } = &self.at else { return None };
        let part = ((now - self.moved) as f64 / GLIDE as f64).clamp(0., 1.);
        Some(match self.from {
            Some(from) => (from.0 + (to.0 - from.0) * part, from.1 + (to.1 - from.1) * part),
            None => *to,
        })
    }

    fn gliding(&self, now: i64) -> bool {
        self.from.is_some() && now - self.moved < GLIDE && matches!(self.at, CursorAt::Board { pointer: Some(_), .. })
    }
}

#[derive(Default)]
pub struct Peers {
    list: Vec<Peer>,
    /// Redraws when a name or a person is to go, or a pointer glides.
    _clock: Option<Task<()>>,
    /// Where this person was when last looked at.
    seen: Option<Spot>,
    /// What the others were last told, and when.
    told: Option<CursorAt>,
    told_at: i64,
    /// Tells them the latest place once enough time has passed.
    telling: Option<Task<()>>,
}

/// Where this person is, before places in the note are made to last.
#[derive(Clone, PartialEq)]
enum Spot {
    Note(usize, usize),
    Elsewhere(CursorAt),
}

impl Peers {
    fn set(&mut self, connection: u64, viewer: Viewer, at: Option<CursorAt>, now: i64) {
        let known = self.list.iter().position(|peer| peer.connection == connection);
        let Some(at) = at else {
            if let Some(ix) = known {
                self.list.remove(ix);
            }
            return;
        };
        match known {
            Some(ix) => {
                let from = self.list[ix].pointer(now);
                self.list[ix] = Peer { connection, viewer, at, moved: now, from };
            }
            None => self.list.push(Peer { connection, viewer, at, moved: now, from: None }),
        }
    }

    /// Those to draw at `now`.
    pub fn shown(&self, now: i64) -> impl Iterator<Item = &Peer> {
        self.list.iter().filter(move |peer| now - peer.moved < SHOWN)
    }

    /// How long until something changes without news.
    fn next_change(&self, now: i64, on_board: bool) -> Option<i64> {
        self.shown(now)
            .map(|peer| {
                let age = now - peer.moved;
                if on_board && peer.gliding(now) {
                    GLIDE_STEP
                } else if age < NAMED {
                    NAMED - age
                } else {
                    SHOWN - age
                }
            })
            .min()
    }
}

impl PageView {
    /// Someone else's cursor moved, or (with `None`) went away.
    pub fn set_peer(&mut self, connection: u64, viewer: Viewer, at: Option<CursorAt>, cx: &mut Context<Self>) {
        self.peers.set(connection, viewer, at, net::now_ms());
        self.show_peers(cx);
        self.peers._clock = Some(cx.spawn(async move |this, cx| {
            loop {
                let wait = this.read_with(cx, |this, _| this.peers.next_change(net::now_ms(), this.is_board()));
                let Ok(Some(wait)) = wait else { break };
                cx.background_executor().timer(Duration::from_millis(wait.max(1) as u64)).await;
                if this.update(cx, |this, cx| this.show_peers(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// The connection was lost or is new: nobody's place is known, nor is
    /// this person's to the others.
    pub fn forget_peers(&mut self, cx: &mut Context<Self>) {
        self.peers = Peers::default();
        self.show_peers(cx);
    }

    /// Puts the others' carets where they are in the text as it is now.
    pub(crate) fn show_peers(&mut self, cx: &mut Context<Self>) {
        let now = net::now_ms();
        let mut in_note: Vec<PeerCaret> = Vec::new();
        let mut in_card: Vec<PeerCaret> = Vec::new();
        let card = self.edited_card();
        for peer in self.peers.shown(now) {
            let caret = |anchor, head| PeerCaret {
                name: peer.viewer.name.clone().into(),
                color: theme::person(&peer.viewer.id, cx),
                named: now - peer.moved < NAMED,
                anchor,
                head,
            };
            match &peer.at {
                CursorAt::Note { anchor, head } => {
                    // In text that has not arrived yet: shown once it has.
                    let Some(head) = self.doc.offset_of(head) else { continue };
                    let anchor = self.doc.offset_of(anchor).unwrap_or(head);
                    if matches!(card, Some((_, true))) {
                        in_card.push(caret(anchor, head));
                    }
                    in_note.push(caret(anchor, head));
                }
                CursorAt::Card { node, anchor, head } => {
                    if card.as_ref().is_some_and(|(id, _)| id == node) {
                        in_card.push(caret(*anchor, *head));
                    }
                }
                CursorAt::Board { .. } => {}
            }
        }
        self.note.update(cx, |note, cx| note.set_peers(in_note, cx));
        self.note_editor.update(cx, |note, cx| note.set_peers(in_card, cx));
        if self.is_board() {
            cx.notify();
        }
    }

    /// Where this person is, if anywhere worth showing.
    fn spot(&self, window: &Window, cx: &App) -> Option<Spot> {
        let writing = |editor: &Entity<RichEditor>| {
            let editor = editor.read(cx);
            editor.is_focused(window).then(|| editor.source_selection())
        };
        match self.mode() {
            Mode::Page => writing(&self.note).map(|(anchor, head)| Spot::Note(anchor, head)),
            Mode::Source => {
                let editor = self.editor.read(cx);
                let selected = editor.selected_range();
                editor.focus_handle(cx).is_focused(window).then_some(Spot::Note(selected.start, selected.end))
            }
            Mode::Board => match (self.edited_card(), writing(&self.note_editor)) {
                (Some((_, true)), Some((anchor, head))) => Some(Spot::Note(anchor, head)),
                (Some((node, false)), Some((anchor, head))) => {
                    Some(Spot::Elsewhere(CursorAt::Card { node, anchor, head }))
                }
                _ => {
                    let (pointer, mut selected) = self.board_spot();
                    selected.truncate(MAX_SELECTED);
                    let somewhere = pointer.is_some() || !selected.is_empty();
                    somewhere.then_some(Spot::Elsewhere(CursorAt::Board { pointer, selected }))
                }
            },
        }
    }

    /// Tells the others on the page where this person is, if that changed.
    pub(crate) fn tell_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // With nobody else here there is nobody to tell.
        if self.read_only() || !self.loaded || !self.has_viewers() || self.peers.telling.is_some() {
            return;
        }
        let spot = self.spot(window, cx);
        if spot == self.peers.seen {
            return;
        }
        let now = net::now_ms();
        let wait = TELL_EVERY - (now - self.peers.told_at);
        if (1..=TELL_EVERY).contains(&wait) {
            self.peers.telling = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(wait as u64)).await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.peers.telling = None;
                    this.tell_cursor(window, cx);
                });
            }));
            return;
        }
        self.peers.seen = spot.clone();
        let at = spot.and_then(|spot| match spot {
            Spot::Note(anchor, head) => {
                Some(CursorAt::Note { anchor: self.doc.cursor_at(anchor)?, head: self.doc.cursor_at(head)? })
            }
            Spot::Elsewhere(at) => Some(at),
        });
        // When others write before the caret its place shifts along, but it
        // is in the same text still: no news.
        if at != self.peers.told {
            self.peers.told = at.clone();
            self.peers.told_at = now;
            cx.emit(PageEvent::Cursor(at));
        }
    }

    /// The ids of what someone has selected or is writing in on the board,
    /// for the outlines round it, and whether they are writing.
    pub(crate) fn peer_items(&self, at: &CursorAt, body: &str) -> (Vec<Id>, bool) {
        match at {
            CursorAt::Note { .. } => (vec![body.to_owned()], true),
            CursorAt::Card { node, .. } => (vec![node.clone()], true),
            CursorAt::Board { selected, .. } => (selected.clone(), false),
        }
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports its own `test` attribute, which would shadow the standard one.
    use super::{GLIDE, NAMED, Peers, SHOWN};
    use clown_core::Viewer;
    use clown_core::proto::CursorAt;

    #[test]
    fn pointers_glide_names_go_and_people_fade() {
        let ann = || Viewer { id: "u1".into(), name: "Ann".into() };
        let at = |x: f64| Some(CursorAt::Board { pointer: Some((x, 0.)), selected: Vec::new() });
        let mut peers = Peers::default();
        peers.set(1, ann(), at(0.), 1_000);
        assert_eq!(peers.list[0].pointer(1_000), Some((0., 0.)));
        // It moves over some time, and from where it is when it moves on.
        peers.set(1, ann(), at(90.), 2_000);
        assert_eq!(peers.list[0].pointer(2_000 + GLIDE / 2), Some((45., 0.)));
        peers.set(1, ann(), at(0.), 2_000 + GLIDE / 2);
        assert_eq!(peers.list[0].pointer(2_000 + GLIDE / 2), Some((45., 0.)));
        assert_eq!(peers.list[0].pointer(9_000), Some((0., 0.)));

        let moved = 2_000 + GLIDE / 2;
        assert!(peers.next_change(moved, true).unwrap() < GLIDE);
        // Only a board shows pointers.
        assert_eq!(peers.next_change(moved, false), Some(NAMED));
        assert_eq!(peers.next_change(moved + NAMED, true), Some(SHOWN - NAMED));
        assert_eq!(peers.shown(moved + SHOWN).count(), 0);
        assert_eq!(peers.next_change(moved + SHOWN, true), None);

        // Two windows of one person are two; leaving takes one away.
        peers.set(2, ann(), at(5.), moved);
        assert_eq!(peers.shown(moved).count(), 2);
        peers.set(1, ann(), None, moved);
        assert_eq!(peers.shown(moved).count(), 1);
    }
}
