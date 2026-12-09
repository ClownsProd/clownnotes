//! Administration (accounts, organizations and their members) and the
//! dialog for personal API tokens.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;

use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetError, NetResult};
use crate::ui::{self, format_date};

pub enum AdminEvent {
    /// Organizations or memberships changed; the workspace should refetch.
    OrgsChanged,
    /// Show the page list; on a narrow window it is not beside this screen.
    ShowNavigation,
    Failed(NetError),
}

pub struct AdminView {
    api: Api,
    me: User,
    users: Vec<User>,
    orgs: Vec<Org>,
    selected_org: Option<Id>,
    members: Vec<OrgMember>,
    new_username: Entity<InputState>,
    new_display_name: Entity<InputState>,
    new_password: Entity<InputState>,
    new_is_admin: bool,
    new_org: Entity<InputState>,
    creating_user: bool,
    creating_org: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AdminEvent> for AdminView {}

impl AdminView {
    pub fn new(api: Api, me: User, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let new_username = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let new_display_name = cx.new(|cx| InputState::new(window, cx).placeholder("Name shown to others (optional)"));
        let new_password =
            cx.new(|cx| InputState::new(window, cx).placeholder("Password, at least 8 characters").masked(true));
        let new_org = cx.new(|cx| InputState::new(window, cx).placeholder("New organization name"));
        let on_enter = |submit: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            move |this: &mut Self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    submit(this, window, cx);
                }
            }
        };
        let _subscriptions = vec![
            cx.subscribe_in(&new_password, window, on_enter(Self::create_user)),
            cx.subscribe_in(&new_org, window, on_enter(Self::create_org)),
        ];
        let mut this = Self {
            api,
            me,
            users: Vec::new(),
            orgs: Vec::new(),
            selected_org: None,
            members: Vec::new(),
            new_username,
            new_display_name,
            new_password,
            new_is_admin: false,
            new_org,
            creating_user: false,
            creating_org: false,
            _subscriptions,
        };
        this.reload(window, cx);
        this
    }

    /// Runs a request and hands its result to `done`; failures are reported
    /// through [`AdminEvent::Failed`].
    fn request<T: 'static, F: Future<Output = NetResult<T>> + 'static>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        call: impl FnOnce(Api) -> F + 'static,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.run(None, window, cx, call, done);
    }

    /// Like [`Self::request`], for a form: does nothing while an earlier
    /// submission of the same form (tracked by `flag`) is still under way.
    /// In the browser build, one press of Enter in a field outside a dialog
    /// was seen to submit twice.
    fn submit<T: 'static, F: Future<Output = NetResult<T>> + 'static>(
        &mut self,
        flag: fn(&mut Self) -> &mut bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        call: impl FnOnce(Api) -> F + 'static,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if !std::mem::replace(flag(self), true) {
            self.run(Some(flag), window, cx, call, done);
        }
    }

    fn run<T: 'static, F: Future<Output = NetResult<T>> + 'static>(
        &mut self,
        flag: Option<fn(&mut Self) -> &mut bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
        call: impl FnOnce(Api) -> F + 'static,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = call(api).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(flag) = flag {
                    *flag(this) = false;
                }
                match outcome {
                    Ok(value) => done(this, value, window, cx),
                    Err(error) => cx.emit(AdminEvent::Failed(error)),
                }
            });
        })
        .detach();
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request(
            window,
            cx,
            |api| async move {
                let users = api.get::<Vec<User>>("/api/admin/users").await?;
                // An administrator's own organization list is the full list.
                let me = api.get::<MeResponse>("/api/me").await?;
                Ok((users, me.orgs))
            },
            |this, (users, orgs), window, cx| {
                this.users = users;
                this.orgs = orgs;
                if !this.orgs.iter().any(|org| Some(&org.id) == this.selected_org.as_ref()) {
                    this.selected_org = this.orgs.first().map(|org| org.id.clone());
                }
                this.reload_members(window, cx);
                cx.notify();
            },
        );
    }

    fn reload_members(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.selected_org.clone() else {
            self.members.clear();
            cx.notify();
            return;
        };
        let path = format!("/api/orgs/{org}/members");
        self.request(
            window,
            cx,
            |api| async move { api.get::<Vec<OrgMember>>(&path).await },
            move |this, members, _, cx| {
                if this.selected_org.as_ref() == Some(&org) {
                    this.members = members;
                    cx.notify();
                }
            },
        );
    }

    // ---- People ----

    fn create_user(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let username = self.new_username.read(cx).value().trim().to_owned();
        let display_name = self.new_display_name.read(cx).value().trim().to_owned();
        let password = self.new_password.read(cx).value().to_string();
        if username.is_empty() && display_name.is_empty() && password.is_empty() {
            return; // an empty form: nothing was asked for
        }
        if username.is_empty() || password.is_empty() {
            cx.emit(AdminEvent::Failed(NetError::Message("Enter a username and a password.".into())));
            return;
        }
        let request = CreateUserRequest {
            username,
            display_name: (!display_name.is_empty()).then_some(display_name),
            password,
            is_admin: self.new_is_admin,
        };
        self.submit(
            |this| &mut this.creating_user,
            window,
            cx,
            |api| async move { api.post::<User>("/api/admin/users", &request).await },
            |this, _, window, cx| {
                for input in [&this.new_username, &this.new_display_name, &this.new_password] {
                    input.update(cx, |state, cx| state.set_value("", window, cx));
                }
                this.new_is_admin = false;
                this.reload(window, cx);
            },
        );
    }

    fn update_user(&mut self, id: Id, request: UpdateUserRequest, window: &mut Window, cx: &mut Context<Self>) {
        self.request(
            window,
            cx,
            move |api| async move { api.patch::<User>(&format!("/api/admin/users/{id}"), &request).await },
            |this, _, window, cx| this.reload(window, cx),
        );
    }

    fn prompt_password(&mut self, user: &User, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let id = user.id.clone();
        let title = format!("New password for {}", user.display_name);
        ui::prompt_text(title, "", "Set password", true, window, cx, move |password, window, cx| {
            let request = UpdateUserRequest { password: Some(password), ..Default::default() };
            let _ = view.update(cx, |this, cx| this.update_user(id.clone(), request, window, cx));
        });
    }

    // ---- Organizations ----

    fn create_org(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_org.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.submit(
            |this| &mut this.creating_org,
            window,
            cx,
            |api| async move { api.post::<Org>("/api/admin/orgs", &CreateOrgRequest { name }).await },
            |this, org, window, cx| {
                this.new_org.update(cx, |state, cx| state.set_value("", window, cx));
                this.selected_org = Some(org.id);
                this.reload(window, cx);
                cx.emit(AdminEvent::OrgsChanged);
            },
        );
    }

    fn prompt_rename_org(&mut self, org: &Org, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let id = org.id.clone();
        ui::prompt_text("Rename organization", &org.name, "Rename", false, window, cx, move |name, window, cx| {
            let name = name.trim().to_owned();
            if name.is_empty() {
                return;
            }
            let id = id.clone();
            let _ = view.update(cx, |this, cx| {
                this.request(
                    window,
                    cx,
                    move |api| async move {
                        api.patch::<Org>(&format!("/api/admin/orgs/{id}"), &CreateOrgRequest { name }).await
                    },
                    |this, _, window, cx| {
                        this.reload(window, cx);
                        cx.emit(AdminEvent::OrgsChanged);
                    },
                );
            });
        });
    }

    fn confirm_delete_org(&mut self, org: &Org, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let (id, name) = (org.id.clone(), org.name.clone());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, id) = (view.clone(), id.clone());
            alert
                .confirm()
                .title(format!("Delete “{name}”?"))
                .description("All of its pages and whiteboards are deleted for everyone. This cannot be undone.")
                .ok_text("Delete organization")
                .on_ok(move |_, window, cx| {
                    let id = id.clone();
                    let _ = view.update(cx, |this, cx| {
                        this.request(
                            window,
                            cx,
                            move |api| async move { api.delete(&format!("/api/admin/orgs/{id}")).await },
                            |this, (), window, cx| {
                                this.reload(window, cx);
                                cx.emit(AdminEvent::OrgsChanged);
                            },
                        );
                    });
                    true
                })
        });
    }

    fn set_member(&mut self, user_id: Id, role: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.selected_org.clone() else { return };
        self.request(
            window,
            cx,
            move |api| async move {
                match role {
                    Some(role) => {
                        let request = AddMemberRequest { user_id, role: Some(role.to_owned()) };
                        api.post::<()>(&format!("/api/admin/orgs/{org}/members"), &request).await
                    }
                    None => api.delete(&format!("/api/admin/orgs/{org}/members/{user_id}")).await,
                }
            },
            |this, (), window, cx| {
                this.reload_members(window, cx);
                cx.emit(AdminEvent::OrgsChanged);
            },
        );
    }

    // ---- Rendering ----

    fn render_people(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let mut list = v_flex().gap_1();
        for (ix, user) in self.users.iter().enumerate() {
            let is_me = user.id == self.me.id;
            let menu_user = user.clone();
            let view = view.clone();
            list = list.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .rounded_md()
                    .hover(|style| style.bg(cx.theme().accent))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .truncate()
                                    .when(user.disabled, |this| this.text_color(cx.theme().muted_foreground))
                                    .child(user.display_name.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .truncate()
                                    .child(format!("@{}", user.username)),
                            ),
                    )
                    .when(is_me, |this| this.child(badge("you", cx)))
                    .when(user.is_admin, |this| this.child(badge("admin", cx)))
                    .when(user.disabled, |this| this.child(badge("disabled", cx)))
                    .child(Button::new(("user-menu", ix)).ghost().small().icon(IconName::Ellipsis).dropdown_menu(
                        move |mut menu, window, _| {
                            let user = menu_user.clone();
                            let for_password = user.clone();
                            menu = menu.item(PopupMenuItem::new("Set password…").on_click(window.listener_for(
                                &view,
                                move |this, _, window, cx| this.prompt_password(&for_password, window, cx),
                            )));
                            // Changing one's own role or access is left to another administrator.
                            if !is_me {
                                let (id, is_admin) = (user.id.clone(), user.is_admin);
                                menu = menu.item(
                                    PopupMenuItem::new(if is_admin { "Remove administrator role" } else { "Make administrator" })
                                        .on_click(window.listener_for(&view, move |this, _, window, cx| {
                                            let request =
                                                UpdateUserRequest { is_admin: Some(!is_admin), ..Default::default() };
                                            this.update_user(id.clone(), request, window, cx);
                                        })),
                                );
                                let (id, disabled) = (user.id.clone(), user.disabled);
                                menu = menu.item(
                                    PopupMenuItem::new(if disabled { "Enable account" } else { "Disable account" })
                                        .on_click(window.listener_for(&view, move |this, _, window, cx| {
                                            let request =
                                                UpdateUserRequest { disabled: Some(!disabled), ..Default::default() };
                                            this.update_user(id.clone(), request, window, cx);
                                        })),
                                );
                            }
                            menu
                        },
                    )),
            );
        }

        v_flex()
            .flex_1()
            .min_w(px(280.))
            .gap_3()
            .child(heading("People", cx))
            .child(list)
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(div().text_sm().font_medium().child("Add a person"))
                    .child(Input::new(&self.new_username))
                    .child(Input::new(&self.new_display_name))
                    .child(Input::new(&self.new_password))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(Checkbox::new("new-is-admin").label("Administrator").checked(self.new_is_admin).on_click(
                                cx.listener(|this, checked: &bool, _, cx| {
                                    this.new_is_admin = *checked;
                                    cx.notify();
                                }),
                            ))
                            .child(
                                Button::new("create-user")
                                    .primary()
                                    .small()
                                    .label("Add person")
                                    .on_click(cx.listener(|this, _, window, cx| this.create_user(window, cx))),
                            ),
                    ),
            )
    }

    fn render_orgs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let mut list = v_flex().gap_1();
        if self.orgs.is_empty() {
            list = list.child(
                div().px_2().text_sm().text_color(cx.theme().muted_foreground).child("No organizations yet. Create the first one below."),
            );
        }
        for (ix, org) in self.orgs.iter().enumerate() {
            let selected = self.selected_org.as_ref() == Some(&org.id);
            let id = org.id.clone();
            let menu_org = org.clone();
            let view = view.clone();
            list = list.child(
                h_flex()
                    .id(("org", ix))
                    .px_2()
                    .py_1()
                    .gap_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(cx.theme().accent).font_medium())
                    .hover(|style| style.bg(cx.theme().accent))
                    .child(div().flex_1().min_w_0().truncate().child(org.name.clone()))
                    .child(Button::new(("org-menu", ix)).ghost().small().icon(IconName::Ellipsis).dropdown_menu(
                        move |menu, window, _| {
                            let (rename, delete) = (menu_org.clone(), menu_org.clone());
                            menu.item(PopupMenuItem::new("Rename…").on_click(window.listener_for(
                                &view,
                                move |this, _, window, cx| this.prompt_rename_org(&rename, window, cx),
                            )))
                            .separator()
                            .item(PopupMenuItem::new("Delete…").on_click(window.listener_for(
                                &view,
                                move |this, _, window, cx| this.confirm_delete_org(&delete, window, cx),
                            )))
                        },
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected_org = Some(id.clone());
                        this.members.clear();
                        this.reload_members(window, cx);
                    })),
            );
        }

        let selected = self.orgs.iter().find(|org| Some(&org.id) == self.selected_org.as_ref());
        v_flex()
            .flex_1()
            .min_w(px(280.))
            .gap_3()
            .child(heading("Organizations", cx))
            .child(list)
            .child(
                h_flex().gap_2().child(div().flex_1().child(Input::new(&self.new_org))).child(
                    Button::new("create-org")
                        .primary()
                        .label("Create")
                        .on_click(cx.listener(|this, _, window, cx| this.create_org(window, cx))),
                ),
            )
            .when_some(selected, |this, org| this.child(self.render_members(org, cx)))
    }

    fn render_members(&self, org: &Org, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let candidates: Vec<User> = self
            .users
            .iter()
            .filter(|user| !user.disabled && !self.members.iter().any(|member| member.user.id == user.id))
            .cloned()
            .collect();
        let mut list = v_flex().gap_1();
        if self.members.is_empty() {
            list = list.child(
                div().px_2().text_sm().text_color(cx.theme().muted_foreground).child(
                    "Nobody yet. Administrators can open every organization; everyone else has to be added here.",
                ),
            );
        }
        for (ix, member) in self.members.iter().enumerate() {
            let id = member.user.id.clone();
            list = list.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .text_sm()
                    .child(div().flex_1().min_w_0().truncate().child(member.user.display_name.clone()))
                    .when(member.role == "owner", |this| this.child(badge("owner", cx)))
                    .child(
                        Button::new(("remove-member", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Remove from this organization")
                            .on_click(cx.listener(move |this, _, window, cx| this.set_member(id.clone(), None, window, cx))),
                    ),
            );
        }
        v_flex()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(div().text_sm().font_medium().truncate().child(format!("Members of {}", org.name)))
                    .child(
                        Button::new("add-member")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add member")
                            .disabled(candidates.is_empty())
                            .dropdown_menu(move |mut menu, window, _| {
                                for user in &candidates {
                                    let id = user.id.clone();
                                    menu = menu.item(PopupMenuItem::new(user.display_name.clone()).on_click(
                                        window.listener_for(&view, move |this, _, window, cx| {
                                            this.set_member(id.clone(), Some("member"), window, cx)
                                        }),
                                    ));
                                }
                                menu
                            }),
                    ),
            )
            .child(list)
    }
}

fn heading(text: &'static str, cx: &App) -> impl IntoElement {
    div().text_lg().font_semibold().text_color(cx.theme().foreground).child(text)
}

fn badge(text: &'static str, cx: &App) -> impl IntoElement {
    div()
        .px_1p5()
        .rounded_sm()
        .bg(cx.theme().muted)
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .flex_shrink_0()
        .child(text)
}

impl Render for AdminView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .h(px(44.))
                    .when(compact, |this| this.px_2())
                    .when(!compact, |this| this.px_4())
                    .gap_1()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .text_sm()
                    .when(compact, |this| {
                        this.child(
                            Button::new("show-navigation")
                                .ghost()
                                .small()
                                .icon(IconName::Menu)
                                .tooltip("Pages")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(AdminEvent::ShowNavigation))),
                        )
                    })
                    .child("Administration"),
            )
            .child(
                div().id("admin-body").flex_1().min_h_0().overflow_y_scrollbar().child(
                    h_flex()
                        .items_start()
                        .flex_wrap()
                        .gap_8()
                        .when(compact, |this| this.p_4())
                        .when(!compact, |this| this.p_8())
                        .max_w(px(980.))
                        .child(self.render_people(cx))
                        .child(self.render_orgs(cx)),
                ),
            )
    }
}

// ---- API tokens ----

/// Personal API tokens, which let agents use the MCP endpoint as this user.
struct TokensView {
    api: Api,
    tokens: Vec<ApiToken>,
    name: Entity<InputState>,
    /// The token just created, shown once so it can be copied.
    fresh: Option<Entity<InputState>>,
    error: Option<SharedString>,
    creating: bool,
    _subscription: Subscription,
}

impl TokensView {
    fn new(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("What the token is for, e.g. “research agent”"));
        let _subscription = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.create(window, cx);
            }
        });
        let mut this = Self { api, tokens: Vec::new(), name, fresh: None, error: None, creating: false, _subscription };
        this.reload(window, cx);
        this
    }

    fn finish<T>(&mut self, outcome: NetResult<T>, cx: &mut Context<Self>) -> Option<T> {
        self.error = outcome.as_ref().err().map(|error| error.to_string().into());
        cx.notify();
        outcome.ok()
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<Vec<ApiToken>>("/api/tokens").await;
            let _ = this.update(cx, |this, cx| {
                if let Some(mut tokens) = this.finish(outcome, cx) {
                    tokens.sort_by_key(|token| std::cmp::Reverse(token.created_at));
                    this.tokens = tokens;
                }
            });
        })
        .detach();
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.creating {
            return;
        }
        let name = self.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.error = Some("Give the token a name first.".into());
            cx.notify();
            return;
        }
        self.creating = true;
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.post::<CreateTokenResponse>("/api/tokens", &CreateTokenRequest { name }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.creating = false;
                if let Some(created) = this.finish(outcome, cx) {
                    this.name.update(cx, |state, cx| state.set_value("", window, cx));
                    this.fresh = Some(cx.new(|cx| InputState::new(window, cx).default_value(created.token)));
                    this.tokens.insert(0, created.info);
                }
            });
        })
        .detach();
    }

    fn confirm_revoke(&mut self, token: &ApiToken, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let (id, name) = (token.id.clone(), token.name.clone());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, id) = (view.clone(), id.clone());
            alert
                .confirm()
                .title(format!("Revoke “{name}”?"))
                .description("Agents using this token lose access at once. This cannot be undone.")
                .ok_text("Revoke")
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| this.revoke(id.clone(), window, cx));
                    true
                })
        });
    }

    fn revoke(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.delete(&format!("/api/tokens/{id}")).await;
            let _ = this.update(cx, |this, cx| {
                if this.finish(outcome, cx).is_some() {
                    this.tokens.retain(|token| token.id != id);
                }
            });
        })
        .detach();
    }
}

impl Render for TokensView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex().gap_1();
        if self.tokens.is_empty() {
            list = list.child(div().text_sm().text_color(muted).child("No tokens yet."));
        }
        for (ix, token) in self.tokens.iter().enumerate() {
            let for_revoke = token.clone();
            let used = match token.last_used_at {
                Some(at) => format!("created {}, last used {}", format_date(token.created_at), format_date(at)),
                None => format!("created {}, never used", format_date(token.created_at)),
            };
            list = list.child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(token.name.clone()))
                            .child(div().text_xs().text_color(muted).child(used)),
                    )
                    .child(
                        Button::new(("revoke", ix))
                            .ghost()
                            .small()
                            .label("Revoke")
                            .on_click(cx.listener(move |this, _, window, cx| this.confirm_revoke(&for_revoke, window, cx))),
                    ),
            );
        }

        v_flex()
            .gap_3()
            .child(div().text_sm().text_color(muted).child(format!(
                "An agent connects over MCP at {}/mcp and sends a token as its Bearer credential. \
                 It can then read and change everything you can.",
                self.api.base()
            )))
            .child(list)
            .child(
                h_flex().gap_2().child(div().flex_1().child(Input::new(&self.name))).child(
                    Button::new("create-token")
                        .primary()
                        .label("Create token")
                        .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                ),
            )
            .when_some(self.fresh.clone(), |this, fresh| {
                let for_copy = fresh.clone();
                this.child(
                    v_flex()
                        .gap_2()
                        .p_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(div().text_sm().child("Copy the new token now. It is not shown again."))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().min_w_0().child(Input::new(&fresh).readonly(true)))
                                .child(Button::new("copy-token").outline().icon(IconName::Copy).label("Copy").on_click(
                                    move |_, _, cx| {
                                        let token = for_copy.read(cx).value().to_string();
                                        cx.write_to_clipboard(ClipboardItem::new_string(token));
                                    },
                                )),
                        ),
                )
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
    }
}

pub fn open_tokens_dialog(api: Api, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| TokensView::new(api, window, cx));
    let name = view.read(cx).name.clone();
    let focus_once = Rc::new(Cell::new(true));
    window.open_dialog(cx, move |dialog, window, cx| {
        // Start in the name field. An opening dialog otherwise gives keyboard
        // focus to its first button, which here is a token's "Revoke".
        if focus_once.replace(false) {
            name.update(cx, |state, cx| state.focus(window, cx));
        }
        // Enter creates a token (see `TokensView::new`); it must not also
        // dismiss the dialog, or the new token would never be seen.
        dialog.title("API tokens for agents").width(ui::dialog_width(560., window)).on_ok(|_, _, _| false).child(view.clone())
    });
}

// ---- Changing one's own password ----

struct PasswordView {
    api: Api,
    current: Entity<InputState>,
    new: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    _subscription: Subscription,
}

impl PasswordView {
    fn new(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = cx.new(|cx| InputState::new(window, cx).placeholder("Current password").masked(true));
        let new =
            cx.new(|cx| InputState::new(window, cx).placeholder("New password, at least 8 characters").masked(true));
        let _subscription = cx.subscribe_in(&new, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit(window, cx);
            }
        });
        Self { api, current, new, error: None, busy: false, _subscription }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let request = ChangePasswordRequest {
            current_password: self.current.read(cx).value().to_string(),
            new_password: self.new.read(cx).value().to_string(),
        };
        if request.current_password.is_empty() || request.new_password.is_empty() {
            self.error = Some("Enter your current password and a new one.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.post::<()>("/api/me/password", &request).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match outcome {
                    Ok(()) => {
                        window.close_dialog(cx);
                        window.push_notification((NotificationType::Success, "Your password was changed."), cx);
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for PasswordView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .child(Input::new(&self.current))
            .child(Input::new(&self.new))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("change-password")
                        .primary()
                        .label("Change password")
                        .loading(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                ),
            )
    }
}

pub fn open_password_dialog(api: Api, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| PasswordView::new(api, window, cx));
    let current = view.read(cx).current.clone();
    let focus_once = Rc::new(Cell::new(true));
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus_once.replace(false) {
            current.update(cx, |state, cx| state.focus(window, cx));
        }
        // Enter is handled by the fields; it must not dismiss the dialog.
        dialog.title("Change password").width(ui::dialog_width(420., window)).on_ok(|_, _, _| false).child(view.clone())
    });
}
