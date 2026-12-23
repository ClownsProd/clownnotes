//! The list of every task in the organization, whatever page it is on.

use clown_core::links::mentions;
use clown_core::tasks::{PageTask, TickTask, days_of, due_in};
use clown_core::{Id, PageBrief, Viewer};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetError};
use crate::rich::model;
use crate::ui;

/// How many tasks are drawn; the filters find the others.
const SHOWN: usize = 500;

pub enum TasksEvent {
    /// Go to a task on its page.
    Open(PageTask),
    ShowNavigation,
    Failed(NetError),
}

pub struct TasksView {
    api: Api,
    org_id: Id,
    me: Id,
    /// None until the answer is here.
    tasks: Option<Vec<PageTask>>,
    /// Only the tasks given to this person.
    mine: bool,
    done: bool,
    /// Only the tasks on this page.
    page: Option<Id>,
    _load: Option<Task<()>>,
}

impl EventEmitter<TasksEvent> for TasksView {}

/// When a task is due, as the list is divided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    Overdue,
    Today,
    Week,
    Later,
    NoDate,
    Done,
}

impl When {
    fn of(due: Option<&str>, done: bool, today: i64) -> When {
        match due.and_then(days_of) {
            _ if done => When::Done,
            None => When::NoDate,
            Some(day) if day < today => When::Overdue,
            Some(day) if day == today => When::Today,
            Some(day) if day <= today + 7 => When::Week,
            Some(_) => When::Later,
        }
    }

    fn title(self) -> &'static str {
        match self {
            When::Overdue => "Overdue",
            When::Today => "Today",
            When::Week => "Next 7 days",
            When::Later => "Later",
            When::NoDate => "No date",
            When::Done => "Done",
        }
    }
}

/// What a task says without what is shown beside it: its date, and the
/// people it is for when they are `known`.
fn words(text: &str, known: bool) -> String {
    let mut beside: Vec<_> = due_in(text).map(|(range, _)| range).into_iter().collect();
    if known {
        beside.extend(mentions(text).into_iter().map(|(_, range)| range));
    }
    beside.sort_by_key(|range| range.start);
    let mut rest = text.to_owned();
    for range in beside.into_iter().rev() {
        rest.replace_range(range, "");
    }
    let words = model::plain(&rest);
    if words.is_empty() { "Untitled task".to_owned() } else { words }
}

impl TasksView {
    pub fn new(api: Api, org_id: Id, me: Id, cx: &mut Context<Self>) -> Self {
        let mut this = Self { api, org_id, me, tasks: None, mine: false, done: false, page: None, _load: None };
        this.reload(cx);
        this
    }

    pub fn org_id(&self) -> &str {
        &self.org_id
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let path = format!("/api/orgs/{}/tasks?done={}", self.org_id, self.done);
        // Replacing the task cancels the previous, now outdated, request.
        self._load = Some(cx.spawn(async move |this, cx| {
            let outcome = api.get::<Vec<PageTask>>(&path).await;
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(tasks) => this.tasks = Some(tasks),
                    Err(error) => cx.emit(TasksEvent::Failed(error)),
                }
                cx.notify();
            });
        }));
    }

    fn tick(&mut self, task: &PageTask, cx: &mut Context<Self>) {
        let known = self.tasks.iter_mut().flatten().find(|known| *known == task);
        let Some(known) = known else { return };
        // Shown at once; the server's announcement brings the list up to date.
        known.done = !known.done;
        let tick = TickTask { node_id: task.node_id.clone(), line: task.line, text: task.text.clone(), done: known.done };
        let (api, path) = (self.api.clone(), format!("/api/pages/{}/tasks", task.page.id));
        cx.spawn(async move |this, cx| {
            if let Err(error) = api.post::<()>(&path, &tick).await {
                let _ = this.update(cx, |this, cx| {
                    cx.emit(TasksEvent::Failed(error));
                    this.reload(cx);
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn matching(&self) -> Vec<&PageTask> {
        let wanted = |task: &&PageTask| {
            (!self.mine || task.people.iter().any(|person| person.id == self.me))
                && self.page.as_ref().is_none_or(|page| task.page.id == *page)
        };
        self.tasks.iter().flatten().filter(wanted).collect()
    }

    /// The pages that have tasks, by title.
    fn pages(&self) -> Vec<PageBrief> {
        let mut pages: Vec<PageBrief> = Vec::new();
        for task in self.tasks.iter().flatten() {
            if !pages.iter().any(|page| page.id == task.page.id) {
                pages.push(task.page.clone());
            }
        }
        pages.sort_by_key(|page| page.title.to_lowercase());
        pages
    }

    fn render_filters(&self, cx: &mut Context<Self>) -> Div {
        let toggle = |id: &'static str, label: &'static str, on: bool| Button::new(id).ghost().small().label(label).selected(on);
        let pages = self.pages();
        let chosen = self.page.clone();
        let label: SharedString = match pages.iter().find(|page| Some(&page.id) == chosen.as_ref()) {
            Some(page) => page.title.clone().into(),
            None => "All pages".into(),
        };
        let view = cx.entity();
        h_flex()
            .gap_1()
            .flex_wrap()
            .when(!self.api.is_local(), |this| {
                this.child(toggle("everyone", "Everyone", !self.mine).on_click(cx.listener(|this, _, _, cx| {
                    this.mine = false;
                    cx.notify();
                })))
                .child(toggle("mine", "Mine", self.mine).on_click(cx.listener(|this, _, _, cx| {
                    this.mine = true;
                    cx.notify();
                })))
            })
            .child(toggle("show-done", "Show done", self.done).on_click(cx.listener(|this, _, _, cx| {
                this.done = !this.done;
                this.reload(cx);
                cx.notify();
            })))
            .child(
                Button::new("task-page")
                    .ghost()
                    .small()
                    .max_w(px(220.))
                    .label(label)
                    .icon(IconName::FileText)
                    .dropdown_menu(move |menu, window, _| {
                        let item = |label: SharedString, page: Option<Id>| {
                            PopupMenuItem::new(label).checked(chosen == page).on_click(window.listener_for(
                                &view,
                                move |this: &mut Self, _, _, cx| {
                                    this.page = page.clone();
                                    cx.notify();
                                },
                            ))
                        };
                        let mut menu = menu.scrollable(true).max_h(px(360.)).item(item("All pages".into(), None));
                        for page in &pages {
                            menu = menu.item(item(page.title.clone().into(), Some(page.id.clone())));
                        }
                        menu
                    }),
            )
    }

    fn render_header(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let top = h_flex()
            .h(px(44.))
            .flex_shrink_0()
            .gap_3()
            .when(compact, |this| {
                this.child(
                    Button::new("show-navigation")
                        .ghost()
                        .small()
                        .icon(IconName::Menu)
                        .tooltip("Pages")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(TasksEvent::ShowNavigation))),
                )
            })
            .child(div().text_sm().font_medium().child("Tasks"))
            .when(!compact, |this| this.child(self.render_filters(cx)));
        v_flex()
            .when(compact, |this| this.px_2())
            .when(!compact, |this| this.px_4())
            .border_b_1()
            .border_color(cx.theme().border)
            .child(top)
            .when(compact, |this| this.child(div().pb_2().child(self.render_filters(cx))))
    }

    fn render_task(&self, ix: usize, task: &PageTask, today: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let late = !task.done && task.due.as_deref().is_some_and(|due| due < today);
        let title = if task.page.title.is_empty() { "Untitled".to_owned() } else { task.page.title.clone() };
        let names: Vec<&str> = task.people.iter().map(|person| person.name.as_str()).collect();
        let (ticked, clicked) = (task.clone(), task.clone());
        let check = div()
            .id(("tick", ix))
            // Larger than it looks, for fingers.
            .p(px(6.))
            .m(px(-6.))
            .flex_shrink_0()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.tick(&ticked, cx);
            }))
            .child(
                div()
                    .size(px(16.))
                    .mt(px(2.))
                    .rounded(px(4.))
                    .border_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(task.done, |this| {
                        this.bg(theme.primary)
                            .border_color(theme.primary)
                            .text_color(theme.primary_foreground)
                            .child(Icon::new(Lucide::Check).size(px(12.)))
                    })
                    .when(!task.done, |this| this.border_color(muted)),
            );
        let people = h_flex().flex_shrink_0().children(task.people.iter().take(3).enumerate().map(|(at, person): (_, &Viewer)| {
            div().when(at > 0, |this| this.ml(px(-6.))).child(ui::avatar(person, px(20.), cx))
        }));
        h_flex()
            .id(("task", ix))
            .items_start()
            .gap_3()
            .px_2()
            .py(px(6.))
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.accent))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(TasksEvent::Open(clicked.clone()))))
            .child(check)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .when(task.done, |this| this.text_color(muted).line_through())
                            .child(words(&task.text, !task.people.is_empty())),
                    )
                    .child(div().text_xs().text_color(muted).truncate().child(if names.is_empty() {
                        title
                    } else {
                        format!("{title} · {}", names.join(", "))
                    })),
            )
            .child(people)
            .when_some(task.due.as_deref(), |this, due| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .mt(px(2.))
                        .text_xs()
                        .text_color(if late { theme.danger } else { muted })
                        .child(ui::short_date(due, today)),
                )
            })
    }

    fn render_list(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let today = ui::today();
        let today_days = days_of(&today).unwrap_or_default();
        let mut tasks = self.matching();
        // They come sorted by date; the done ones go below the others.
        if self.done {
            tasks.sort_by_key(|task| task.done);
        }
        let mut list = v_flex().w_full().max_w(px(820.)).mx_auto();
        let mut last = None;
        for (ix, task) in tasks.iter().take(SHOWN).enumerate() {
            let when = When::of(task.due.as_deref(), self.done && task.done, today_days);
            if last.replace(when) != Some(when) {
                let color = if when == When::Overdue { cx.theme().danger } else { muted };
                list = list.child(
                    div().px_2().pt_4().pb_1().text_xs().font_semibold().text_color(color).child(when.title()),
                );
            }
            list = list.child(self.render_task(ix, task, &today, cx));
        }
        let note = match (&self.tasks, tasks.len()) {
            (None, _) => Some("Loading…".to_owned()),
            (Some(all), 0) if all.is_empty() => Some(
                "No tasks. Every to-do on a page is listed here: type [] at the start of a line, @ to give it to \
                 someone, and /due to set a date."
                    .to_owned(),
            ),
            (_, 0) => Some("No tasks with these filters.".to_owned()),
            (_, count) => (count > SHOWN).then(|| format!("Showing {SHOWN} of {count} tasks.")),
        };
        list.when_some(note, |this, note| this.child(div().p_2().py_4().text_sm().text_color(muted).child(note)))
    }
}

impl Render for TasksView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        v_flex()
            .size_full()
            .child(self.render_header(compact, cx))
            .child(
                div()
                    .id("task-list")
                    .flex_1()
                    .min_h_0()
                    .when(compact, |this| this.px_2())
                    .when(!compact, |this| this.px_4())
                    .pb_8()
                    .overflow_y_scrollbar()
                    .child(self.render_list(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports its own `test` attribute, which would shadow the standard one.
    use super::{When, words};

    #[test]
    fn a_task_is_named_without_its_date_and_people() {
        let text = "Call **the** printer [@Ann](user:a) due:2026-12-31 now";
        assert_eq!(words(text, true), "Call the printer now");
        assert_eq!(words(text, false), "Call the printer @Ann now");
        assert_eq!(words("due:2026-12-31", true), "Untitled task");
    }

    #[test]
    fn tasks_are_divided_by_date() {
        let today = clown_core::tasks::days_of("2026-12-23").unwrap();
        let when = |due| When::of(Some(due), false, today);
        assert_eq!(when("2026-12-22"), When::Overdue);
        assert_eq!(when("2026-12-23"), When::Today);
        assert_eq!(when("2026-12-30"), When::Week);
        assert_eq!(when("2026-12-31"), When::Later);
        assert_eq!(When::of(None, false, today), When::NoDate);
        assert_eq!(When::of(Some("2026-12-22"), true, today), When::Done);
    }
}
