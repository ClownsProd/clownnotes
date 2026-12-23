//! Small pieces of interface shared by several screens.

use std::cell::Cell;
use std::rc::Rc;

use clown_core::Id;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Below this window width the sidebar and the open page take turns filling
/// the window, as on a phone.
const COMPACT_BELOW: f32 = 720.;

/// What the app runs on, as the notes' place is named: "this computer",
/// or on a phone "this device".
pub const THIS_DEVICE: &str = if cfg!(target_os = "android") { "this device" } else { "this computer" };
/// The same, for "your other …".
pub const DEVICES: &str = if cfg!(target_os = "android") { "devices" } else { "computers" };

pub fn is_compact(window: &Window) -> bool {
    f32::from(window.viewport_size().width) < COMPACT_BELOW
}

/// The width for a dialog that would like `wanted` pixels, which a small
/// screen may not have.
pub fn dialog_width(wanted: f32, window: &Window) -> Pixels {
    px(wanted.min(f32::from(window.viewport_size().width) - 24.).max(240.))
}

/// Lays its child out with a different size for `rem`, so that everything
/// in it that is sized in rems (text, padding, gaps) scales together. The
/// whiteboard uses it to zoom cards.
pub struct Scaled {
    rem_size: Pixels,
    child: AnyElement,
}

impl Scaled {
    /// `scale` 1 is the window's own size.
    pub fn new(scale: f32, child: impl IntoElement) -> Self {
        Self { rem_size: px(16. * scale), child: child.into_any_element() }
    }
}

impl Element for Scaled {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.with_rem_size(Some(self.rem_size), |window| self.child.request_layout(window, cx)), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_rem_size(Some(self.rem_size), |window| self.child.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_rem_size(Some(self.rem_size), |window| self.child.paint(window, cx));
    }
}

/// A person's initials on their colour.
pub fn avatar(person: &clown_core::Viewer, size: Pixels, cx: &App) -> Div {
    div()
        .size(size)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(crate::theme::person_back(crate::theme::person(&person.id, cx)))
        .text_color(white())
        .text_size(size * 0.45)
        .child(initials(&person.name))
}

/// The letters shown for a person where there is no room for their name.
pub fn initials(name: &str) -> String {
    let mut words = name.split_whitespace().filter_map(|word| word.chars().find(|c| c.is_alphanumeric()));
    let out: String = match (words.next(), words.next()) {
        (Some(first), Some(second)) => [first, second].iter().collect(),
        (Some(first), None) => first.to_string(),
        _ => "?".to_owned(),
    };
    out.to_uppercase()
}

/// `text` with the words of `query` found in it in bold.
pub fn marked(text: &str, query: Option<&clown_core::search::Query>) -> StyledText {
    let bold = HighlightStyle { font_weight: Some(FontWeight::BOLD), ..HighlightStyle::default() };
    let marks = query.map(|query| query.marks(text)).unwrap_or_default();
    StyledText::new(text.to_owned()).with_highlights(marks.into_iter().map(|range| (range, bold)))
}

/// Asks for one line of text in a dialog and passes it to `on_submit`.
pub fn prompt_text(
    title: impl Into<SharedString>,
    initial: &str,
    ok_label: &'static str,
    masked: bool,
    window: &mut Window,
    cx: &mut App,
    on_submit: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let title = title.into();
    let initial = initial.to_owned();
    let input = cx.new(|cx| InputState::new(window, cx).default_value(initial).masked(masked));
    let focus_once = Rc::new(Cell::new(true));
    let on_submit = Rc::new(on_submit);
    // Enter confirms as well: the dialog maps it to its OK button.
    window.open_alert_dialog(cx, move |alert, window, cx| {
        // The builder can run again while the dialog is open; only the first
        // run may move focus.
        if focus_once.replace(false) {
            input.update(cx, |state, cx| state.focus(window, cx));
        }
        let (value_of, on_submit) = (input.clone(), on_submit.clone());
        alert.confirm().title(title.clone()).child(Input::new(&input)).ok_text(ok_label).on_ok(move |_, window, cx| {
            let value = value_of.read(cx).value().to_string();
            on_submit(value, window, cx);
            true
        })
    });
}

/// Emitted by [`PagePicker`] when a page is chosen.
pub struct Picked(pub Id);

/// A filterable list of pages, shown inside a dialog.
pub struct PagePicker {
    filter: Entity<InputState>,
    pages: Vec<(Id, String)>,
    _subscription: Subscription,
}

impl EventEmitter<Picked> for PagePicker {}

impl PagePicker {
    pub fn new(mut pages: Vec<(Id, String)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        pages.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter pages"));
        let _subscription = cx.subscribe(&filter, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            // Enter takes the first page shown.
            InputEvent::PressEnter { .. } => {
                let first = this.matching(cx).first().map(|(id, _)| id.clone());
                if let Some(id) = first {
                    cx.emit(Picked(id));
                }
            }
            _ => {}
        });
        filter.update(cx, |state, cx| state.focus(window, cx));
        Self { filter, pages, _subscription }
    }

    /// The pages whose titles have what was typed.
    fn matching(&self, cx: &App) -> Vec<&(Id, String)> {
        let needle = self.filter.read(cx).value().trim().to_lowercase();
        self.pages.iter().filter(|(_, title)| needle.is_empty() || title.to_lowercase().contains(&needle)).collect()
    }
}

impl Render for PagePicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        const SHOWN: usize = 60;
        let matching = self.matching(cx);
        let mut list = v_flex().id("picker-list").max_h(px(320.)).overflow_y_scrollbar();
        if matching.is_empty() {
            list = list.child(div().p_2().text_sm().text_color(cx.theme().muted_foreground).child("No pages match."));
        }
        for (ix, (id, title)) in matching.iter().take(SHOWN).enumerate() {
            let id = id.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("pick-{id}")))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().accent))
                    // The one that Enter takes.
                    .when(ix == 0, |this| this.bg(cx.theme().accent.opacity(0.6)))
                    .child(title.clone())
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Picked(id.clone())))),
            );
        }
        v_flex().gap_2().child(Input::new(&self.filter)).child(list).when(matching.len() > SHOWN, |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("Showing {SHOWN} of {} pages. Type to narrow the list.", matching.len())),
            )
        })
    }
}

/// A UTC calendar date (`2026-12-09`) for milliseconds since the Unix epoch.
/// A moment for people: how long ago when recent, otherwise the date and
/// time of day.
pub fn format_moment(ms: i64) -> String {
    let ago = crate::net::now_ms() - ms;
    let minutes = ago / 60_000;
    match minutes {
        i64::MIN..=0 => "just now".to_owned(),
        1 => "a minute ago".to_owned(),
        2..=59 => format!("{minutes} minutes ago"),
        60..=119 => "an hour ago".to_owned(),
        120..=719 => format!("{} hours ago", minutes / 60),
        _ => {
            let local = ms + crate::net::local_offset_ms();
            let minute_of_day = local.rem_euclid(86_400_000) / 60_000;
            let zone = if crate::net::local_offset_ms() == 0 && cfg!(not(target_family = "wasm")) { " UTC" } else { "" };
            format!("{} {:02}:{:02}{zone}", format_date(local), minute_of_day / 60, minute_of_day % 60)
        }
    }
}

/// Today's date where the person is, as `2026-12-31`.
pub fn today() -> String {
    format_date(crate::net::now_ms() + crate::net::local_offset_ms())
}

/// A date written `2026-12-31` in a few letters: the year only when it is
/// not the one of `today`.
pub fn short_date(date: &str, today: &str) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut parts = date.split('-');
    let year = parts.next().unwrap_or_default();
    let mut number = || parts.next().and_then(|part| part.parse::<usize>().ok()).unwrap_or(1);
    let (month, day) = (MONTHS[(number() - 1).min(11)], number());
    if today.starts_with(year) { format!("{month} {day}") } else { format!("{month} {day}, {year}") }
}

pub fn format_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::{format_date, short_date};

    #[test]
    fn short_dates_leave_out_this_year() {
        assert_eq!(short_date("2026-01-05", "2026-12-23"), "Jan 5");
        assert_eq!(short_date("2027-12-31", "2026-12-23"), "Dec 31, 2027");
    }

    #[test]
    fn dates_are_calendar_dates() {
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(951_782_400_000), "2000-02-29");
        assert_eq!(format_date(951_868_799_999), "2000-02-29");
        assert_eq!(format_date(1_000_000_000_000), "2001-09-09");
        assert_eq!(format_date(-1), "1969-12-31");
    }
}
