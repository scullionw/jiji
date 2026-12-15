//! The title bar. Repo tabs have the run of the bar from the traffic
//! lights to the palette, sync and window controls at the trailing edge.

use gpui::{
    div, prelude::*, px, Anchor, AnyElement, Context, Div, FontWeight, MouseButton, Role,
    ScrollHandle, SharedString, Window,
};
use jiji_core::snapshot::SyncState;

use super::Shell;
use crate::app::{tab_titles, Section, ThemeMode, UPSTREAM_INTERVALS};
use crate::host::license::{PERSONAL_CHECKOUT_URL, PERSONAL_PRICE, SOLO_CHECKOUT_URL, SOLO_PRICE};
use crate::logic::palette::cli_notice;
use crate::theme::{
    theme, theme_defs, Scheme, RADIUS_M, RADIUS_S, TEXT_M, TEXT_S, TEXT_XS, TITLEBAR_H,
};
use crate::ui::focus::FocusRow;
use crate::ui::{
    btn, checkbox, h_flex, icon, icon_btn, input::field, kbd, popover, popover_layer, ring,
    scrollbar, segmented, text_width, tooltip, truncated, v_flex, IconName, NodeExt as _,
    PopoverState, ScrollY as _, Segment, Tabbable as _, Tabular as _,
};

/// "just now", "3m ago", "2h ago" — minutes-granular like the chip's
/// heartbeat; clamped so clock skew never reads negative.
pub fn checked_age_label(last_checked: u64, now: u64) -> String {
    let minutes = now.saturating_sub(last_checked) / 60_000;
    if minutes < 1 {
        "just now".into()
    } else if minutes < 60 {
        format!("{minutes}m ago")
    } else {
        format!("{}h ago", minutes / 60)
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UpstreamTone {
    Quiet,
    Busy,
    Error,
}

/// The chip for the current check state: its label, tone and the full
/// story for the tooltip. `None` when the repo has no remotes — no
/// upstream, nothing to check, no dead affordance.
pub fn upstream_chip(
    checking: bool,
    last_checked: Option<u64>,
    error: Option<&str>,
    remote_names: &[&str],
    now: u64,
) -> Option<(String, UpstreamTone, String)> {
    let remotes = match remote_names {
        [] => return None,
        [only] => (*only).to_owned(),
        many => format!("{} remotes", many.len()),
    };
    Some(if checking {
        (
            "Checking…".into(),
            UpstreamTone::Busy,
            format!("Checking {remotes} for new changes"),
        )
    } else if let Some(error) = error {
        (
            "Fetch failed".into(),
            UpstreamTone::Error,
            format!("Could not fetch from {remotes}: {error} — click to retry"),
        )
    } else if let Some(at) = last_checked {
        let age = checked_age_label(at, now);
        (
            format!("Checked {age}"),
            UpstreamTone::Quiet,
            format!("Upstream last checked {age} — click to fetch from {remotes} now"),
        )
    } else {
        (
            "Fetch".into(),
            UpstreamTone::Quiet,
            format!("Fetch from {remotes}"),
        )
    })
}

fn sync_text(sync: SyncState) -> &'static str {
    match sync {
        SyncState::Synced => "up to date",
        SyncState::Ahead => "ahead",
        SyncState::Behind => "behind",
        SyncState::Diverged => "diverged",
        SyncState::LocalOnly => "local only",
        SyncState::RemoteOnly => "remote only",
    }
}

/// Tabs and controls center in the band below the traffic lights' top
/// clearance. The open tab runs down into the work area.
const BAND_TOP: f32 = 6.;
const BAND_H: f32 = TITLEBAR_H - BAND_TOP;

pub(super) struct TabStrip {
    scroll: ScrollHandle,
    target: Option<(u64, usize)>,
    pub(super) menu: PopoverState,
    menu_scroll: ScrollHandle,
}

impl TabStrip {
    pub(super) fn new(cx: &mut gpui::App) -> Self {
        Self {
            scroll: ScrollHandle::new(),
            target: None,
            menu: PopoverState::new(cx),
            menu_scroll: ScrollHandle::new(),
        }
    }

    /// Follow a switch or keyboard focus. Keep a visible tab in view as
    /// the window or its neighbours change size, but let a wheel scroll
    /// it away. The handle already has the wheel's new offset here.
    fn follow(&mut self, id: u64, index: usize) {
        let view = self.scroll.bounds();
        let offset = self.scroll.offset().x;
        let visible = self.scroll.bounds_for_item(index).is_some_and(|tab| {
            tab.left() + offset >= view.left() && tab.right() + offset <= view.right()
        });
        if self.target != Some((id, index)) || visible {
            self.scroll.scroll_to_item(index);
        }
        self.target = Some((id, index));
    }
}

fn setting_label(glyph: IconName, title: &'static str, cx: &gpui::App) -> Div {
    let t = theme(cx);
    h_flex()
        .px(px(8.))
        .h(px(30.))
        .gap(px(7.))
        .text_size(px(TEXT_S))
        .font_weight(FontWeight::SEMIBOLD)
        .child(icon(glyph, 14., t.text3))
        .child(title)
}

impl Shell {
    pub(super) fn render_topbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let width: f32 = window.viewport_size().width.into();
        // Native fullscreen hides the traffic lights, so the bar gives
        // their clearance back.
        let lights = if !cfg!(target_os = "macos") || window.is_fullscreen() {
            12.
        } else {
            78.
        };
        let model = self.app.read(cx);
        let has_repo = model.snapshot().is_some();
        let workbench = has_repo && model.section() == Section::Workbench;
        let graph_collapsed = model.graph_collapsed;
        let registered = model.license.registered;
        // Keep the shortcut when the tab strip needs the extra room.
        let show_prompt = width >= 730. + 150. * model.tabs.len() as f32;
        // The hairline that closes the frame runs over the work area only:
        // the rail and the title bar are one surface.
        let rail = if has_repo && !model.sidebar_collapsed {
            crate::theme::RAIL_W - 1.
        } else {
            0.
        };
        let t = theme(cx);

        let mut controls = h_flex().flex_shrink_0().gap(px(2.));
        if let Some(sync) = self.render_sync(width >= 1180., cx) {
            controls = controls.child(sync).child(div().w(px(6.)));
        }
        if workbench {
            // The graph pane's toggle lives up here so it stays reachable
            // while the pane itself is off screen.
            let app = self.app.clone();
            controls = controls.child(
                icon_btn(
                    "toggle-graph",
                    if graph_collapsed {
                        IconName::PanelOpen
                    } else {
                        IconName::PanelClose
                    },
                )
                .size(26., 15.)
                .tooltip(format!(
                    "{} graph and files ({})",
                    if graph_collapsed { "Show" } else { "Hide" },
                    crate::shortcuts::display(cx, "⌘⇧B")
                ))
                .expanded(!graph_collapsed)
                .on_click(move |_, _, cx| app.update(cx, |m, cx| m.toggle_graph_panel(cx))),
            );
        }
        if !registered {
            controls = controls.child(self.render_license(window, cx));
        }
        controls = controls.child(self.render_settings(window, cx));

        h_flex()
            .id("titlebar")
            .relative()
            .w_full()
            .h(px(TITLEBAR_H))
            .flex_shrink_0()
            .pt(px(BAND_TOP))
            .pr(px(8.))
            .on_mouse_down(MouseButton::Left, |event, window, _| {
                // Tabbable controls claim their presses, including a
                // second quick press on New Tab or a tab's close button.
                if event.click_count == 2 && !window.default_prevented() {
                    window.titlebar_double_click();
                }
            })
            // First, so the open tab paints over it.
            .child(
                div()
                    .absolute()
                    .left(px(rail))
                    .right_0()
                    .bottom_0()
                    .h(px(1.))
                    .bg(t.border2),
            )
            .child(div().w(px(lights)).flex_shrink_0())
            .child(self.render_tabs(window, cx))
            .child(self.render_palette_button(has_repo, show_prompt, cx))
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(1.))
                    .h(px(14.))
                    .mx(px(6.))
                    .bg(t.border2),
            )
            .child(controls)
    }

    /// The one way into everything the app can do or find: it opens the
    /// command palette, and wears its shortcut.
    fn render_palette_button(
        &self,
        has_repo: bool,
        show_prompt: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let open = self.app.read(cx).overlay == Some(crate::app::Overlay::Palette);
        let app = self.app.clone();
        let label = if has_repo {
            "Search or run a command"
        } else {
            "Run a command"
        };
        h_flex()
            .id("palette-button")
            .debug_selector(|| "palette-button".into())
            .role(Role::Button)
            .aria_label("Command palette")
            .aria_description(label)
            .aria_keyshortcuts(crate::shortcuts::display(cx, "⌘K"))
            .aria_expanded(open)
            .tabbable(cx)
            .flex_shrink_0()
            .h(px(26.))
            .gap(px(6.))
            .px(px(6.))
            .rounded(px(RADIUS_M))
            .when(show_prompt, |el| {
                el.border_1()
                    .border_color(if open { t.accent } else { t.border1 })
                    .bg(t.bg1)
                    .gap(px(8.))
                    .text_size(px(TEXT_S))
                    .text_color(t.text3)
            })
            .when(open, |el| el.bg(t.accent_dim))
            .cursor_pointer()
            .hover(|style| style.bg(t.bg2).text_color(t.text1))
            .tooltip(tooltip(format!(
                "{label} ({})",
                crate::shortcuts::display(cx, "⌘K")
            )))
            .on_click(move |_, _, cx| app.update(cx, |m, cx| m.toggle_palette(cx)))
            .child(icon(IconName::Search, 14., t.text3))
            .when(show_prompt, |el| el.child(div().pr(px(12.)).child(label)))
            .child(kbd(crate::shortcuts::display(cx, "⌘K"), cx))
    }

    /// The open repos, one tab each. The open one is cut from the work
    /// area's own surface and runs down into it; the rest are names on the
    /// frame.
    fn render_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let model = self.app.read(cx);
        let active_id = model.active_id;
        let entries: Vec<(u64, Option<&str>, Option<&str>)> = model
            .tabs
            .iter()
            .map(|tab| (tab.id, tab.name.as_deref(), tab.path.as_deref()))
            .collect();
        let titles = tab_titles(&entries);
        let mut focused = None;
        let mut active_index = 0;
        let mut list = self.tab_strip.menu.is_open().then(|| v_flex().p(px(4.)));
        let mut strip = h_flex()
            .id("tab-strip")
            .role(Role::TabList)
            .aria_label("Open repositories")
            .h(px(BAND_H))
            .min_w_0()
            .gap(px(2.))
            .overflow_x_scroll()
            .track_scroll(&self.tab_strip.scroll);
        for (index, (id, title)) in titles.into_iter().enumerate() {
            let active = id == active_id;
            if active {
                active_index = index;
            }
            let focus = FocusRow::new(("tab-focus", id), window, cx);
            if window.last_input_was_keyboard() && focus.holds_focus(window, cx) {
                focused = Some((id, index));
            }
            let group = SharedString::from(format!("tab-{id}"));
            let app = self.app.clone();
            let close_app = self.app.clone();
            let middle_app = self.app.clone();
            let mut name_text = match &title.hint {
                Some(hint) => format!("{} ({hint})", title.label),
                None => title.label.to_string(),
            };
            let repo = &self.app.read(cx).tabs[index];
            let stale = repo.stale();
            let tile = repo.name.as_deref().filter(|_| !stale).map(|name| {
                let letter = crate::ui::initials(name)
                    .chars()
                    .take(1)
                    .collect::<String>();
                crate::ui::monogram(name, &letter, 16., false, cx)
            });
            let mut hint = repo.path.clone().unwrap_or_else(|| "New tab".into());
            if stale {
                name_text.push_str(", stale workspace");
                hint.push_str("\nStale workspace — open Workspaces to update it");
            }
            list = list.map(|rows| {
                let row = crate::ui::menu_row(("pick-tab", id), None, name_text.clone(), cx)
                    .flex_shrink_0()
                    .tooltip(tooltip(hint.clone()))
                    .when(active, |el| {
                        el.aria_selected(true)
                            .child(icon(IconName::Check, 14., t.accent))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.app.update(cx, |m, cx| m.prepare_tab(id, cx));
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tab_strip.menu.close(window, cx);
                        this.tab_strip.scroll.scroll_to_item(index);
                        this.app.update(cx, |model, cx| model.activate_tab(id, cx));
                        cx.notify();
                    }));
                let kept = FocusRow::new(("pick-tab-focus", id), window, cx);
                rows.child(kept.stop(row, &self.tab_strip.menu_scroll, window, cx))
            });
            // Size every name for its selected weight. Switching tabs
            // should not move the next tab's click target.
            let width = text_width(&title.label, TEXT_M, FontWeight::SEMIBOLD, window);
            let label = h_flex()
                .flex_shrink_0()
                .child(
                    div()
                        .w(px(width.ceil().min(260.)))
                        .child(truncated(title.label)),
                )
                .when_some(title.hint, |el, hint| {
                    el.child(
                        div()
                            .ml(px(5.))
                            .max_w(px(124.))
                            .text_size(px(TEXT_S))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(t.text3)
                            .child(truncated(hint)),
                    )
                });
            let mut tab = h_flex()
                .id(("tab", id))
                .debug_selector(move || format!("repo-tab-{id}"))
                .role(Role::Tab)
                .aria_label(name_text.clone())
                .aria_selected(active)
                .tabbable(cx)
                .group(group.clone())
                .relative()
                .flex_shrink_0()
                .h(px(BAND_H))
                .gap(px(5.))
                .pl(px(10.))
                .pr(px(5.))
                .rounded_t(px(8.))
                .border_t_1()
                .border_l_1()
                .border_r_1()
                .border_color(gpui::transparent_black())
                .text_size(px(TEXT_M))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .whitespace_nowrap()
                .cursor_pointer()
                .aria_description(hint.clone())
                .tooltip(tooltip(hint))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.app.update(cx, |m, cx| m.prepare_tab(id, cx));
                    }),
                )
                .on_click(move |_, _, cx| app.update(cx, |m, cx| m.activate_tab(id, cx)))
                .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                    middle_app.update(cx, |m, cx| m.close_tab(id, cx));
                })
                .when(stale, |tab| {
                    tab.child(icon(IconName::Conflicts, 13., t.warn))
                })
                .children(tile)
                .child(label);
            tab = if active {
                tab.text_color(t.text1).bg(t.bg1).border_color(t.border2)
            } else {
                tab.text_color(t.text2)
                    .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
            };
            // The close affordance keeps its footprint (no layout shift)
            // and only surfaces under the pointer, or with the keys on it.
            let accent = t.accent;
            let close = div()
                .id(("tab-close", id))
                .role(Role::Button)
                .aria_label(format!("Close {name_text}"))
                .tabbable_styled(move |style| style.opacity(1.).shadow(ring(accent)))
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(18.))
                .rounded(px(RADIUS_S))
                .opacity(0.)
                .group_hover(group, |style| style.opacity(1.))
                .hover(|style| style.bg(t.bg_hover))
                .debug_selector(move || format!("tab-close-{id}"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .tooltip(tooltip(format!(
                    "Close tab ({})",
                    crate::shortcuts::display(cx, "⌘W")
                )))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    close_app.update(cx, |m, cx| m.close_tab(id, cx));
                })
                .child(icon(IconName::Close, 10., t.text3));
            strip = strip.child(focus.stop(tab.child(close), &self.tab_strip.scroll, window, cx));
        }
        let (id, index) = focused.unwrap_or((active_id, active_index));
        self.tab_strip.follow(id, index);

        let app = self.app.clone();
        let scroll = self.tab_strip.scroll.clone();
        let overflow = scroll.max_offset().x > px(0.);
        h_flex()
            .flex_1()
            .min_w_0()
            .h(px(BAND_H))
            .child(strip)
            .child(
                div()
                    .ml(px(4.))
                    .flex_shrink_0()
                    .debug_selector(|| "new-tab-button".into())
                    .child(
                        icon_btn("new-tab", IconName::Plus)
                            .size(24., 14.)
                            .tooltip(format!("New tab ({})", crate::shortcuts::display(cx, "⌘T")))
                            .on_click(move |_, _, cx| app.update(cx, |m, cx| m.new_tab(cx))),
                    ),
            )
            // The menu lives in the drag gap, so showing it never changes
            // whether the strip fits. Layout knows that after measuring.
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(40.))
                    .when(overflow || list.is_some(), |gap| {
                        gap.child(self.tab_menu_button(active_index, list, cx))
                    }),
            )
            .on_children_prepainted(move |_, window, _| {
                if overflow != (scroll.max_offset().x > px(0.)) {
                    window.request_animation_frame();
                }
            })
    }

    fn tab_menu_button(&self, active: usize, list: Option<Div>, cx: &mut Context<Self>) -> Div {
        let anchor = div().relative().debug_selector(|| "all-tabs".into()).child(
            icon_btn("all-tabs", IconName::ChevronDown)
                .size(24., 14.)
                .on(list.is_some())
                .expanded(list.is_some())
                .tooltip("Show all tabs")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.tab_strip.menu_scroll.scroll_to_item(active);
                    this.tab_strip.menu.open(window, cx);
                    cx.notify();
                })),
        );
        let Some(list) = list else { return anchor };
        let panel = popover(cx)
            .relative()
            .w(px(340.))
            .child(
                list.id("tab-menu-scroll")
                    .max_h(px(360.))
                    .scroll_y()
                    .track_scroll(&self.tab_strip.menu_scroll),
            )
            .child(scrollbar("tab-menu-scrollbar", &self.tab_strip.menu_scroll));
        anchor.child(popover_layer(
            Anchor::TopRight,
            28.,
            self.tab_strip
                .menu
                .panel("tab-menu", Role::Menu, "All tabs", panel),
            cx.listener(|this, _, window, cx| {
                this.tab_strip.menu.close(window, cx);
                cx.notify();
            }),
        ))
    }

    /// Where trunk stands and when the remote was last checked: two quiet
    /// readouts, the full story on hover, a fetch one click away.
    fn render_sync(&self, show_trunk: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = theme(cx);
        let model = self.app.read(cx);
        let snapshot = model.snapshot()?;
        let trunk = snapshot.bookmarks.iter().find(|b| b.is_trunk);
        let remotes: Vec<&str> = snapshot
            .git_remotes
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        let chip = upstream_chip(
            model.upstream.checking,
            model.upstream.last_checked,
            model.upstream.error.as_deref(),
            &remotes,
            model.upstream.now,
        );
        if trunk.is_none() && chip.is_none() {
            return None;
        }
        let mut row = h_flex()
            .flex_shrink_0()
            .gap(px(2.))
            .text_size(px(TEXT_S))
            .text_color(t.text3);
        if let Some(trunk) = trunk.filter(|_| show_trunk) {
            let name = match &trunk.remote {
                Some(remote) => format!("{}@{remote}", trunk.name),
                None => trunk.name.clone(),
            };
            let state = sync_text(trunk.sync);
            let synced = trunk.sync == SyncState::Synced;
            row = row.child(
                h_flex()
                    .id("trunk")
                    .role(Role::Label)
                    .aria_value(format!("Trunk: {name} — {state}"))
                    .gap(px(6.))
                    .h(px(24.))
                    .px(px(6.))
                    .tooltip(tooltip(format!("Trunk: {name} — {state}")))
                    .child(icon(IconName::Branch, 13., t.text3))
                    .child(
                        div()
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_XS))
                            .text_color(t.text2)
                            .max_w(px(120.))
                            .child(truncated(trunk.name.clone())),
                    )
                    .child(if synced {
                        icon(IconName::Check, 12., t.ok).into_any_element()
                    } else {
                        div().text_color(t.warn).child(state).into_any_element()
                    }),
            );
        }
        if let Some((mut label, tone, mut title)) = chip {
            if tone == UpstreamTone::Quiet {
                if let Some(report) = &model.upstream.report {
                    if report.count > 0 {
                        label = format!("{} changed", report.count);
                    }
                    title = format!(
                        "{}\n{}\nOnly branch tips were checked. Click to fetch.",
                        label, report.detail
                    );
                }
            } else if tone == UpstreamTone::Error {
                label = "Remote error".into();
                title = format!(
                    "{}\nClick to fetch.",
                    model
                        .upstream
                        .error
                        .as_deref()
                        .unwrap_or("Remote check failed")
                );
            }
            let busy = tone == UpstreamTone::Busy;
            let app = self.app.clone();
            let color = if tone == UpstreamTone::Error {
                t.warn
            } else {
                t.text3
            };
            // The checked age stands alone: the icon says what was checked.
            let label = label
                .strip_prefix("Checked ")
                .map(str::to_owned)
                .unwrap_or(label);
            let mut el = h_flex()
                .id("upstream-chip")
                .aria_description(title.clone())
                .gap(px(5.))
                .h(px(24.))
                .px(px(6.))
                .rounded(px(RADIUS_M))
                .text_color(color)
                .tabular()
                .tooltip(tooltip(title))
                .child({
                    let glyph = icon(IconName::Refresh, 12., color);
                    // A fetch under way turns its icon.
                    if busy {
                        crate::ui::motion::spinning(glyph)
                    } else {
                        glyph
                    }
                })
                .child(label.clone());
            el = if busy {
                el.role(Role::Label).aria_value(label)
            } else {
                el.role(Role::Button).aria_label(label).tabbable(cx)
            };
            if !busy {
                el = el
                    .cursor_pointer()
                    .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
                    .on_click(move |_, _, cx| app.update(cx, |m, cx| m.check_upstream(true, cx)));
            }
            row = row.child(el);
        }
        Some(row.into_any_element())
    }

    // ── Registration ──

    /// The unregistered copy's standing offer: a quiet Register control
    /// with its panel. A registered copy keeps its licence in Settings.
    fn render_license(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.app.read(cx).registration_open;
        let app = self.app.clone();
        let anchor = div().relative().child(
            btn("register", "Register")
                .ghost()
                .icon(IconName::Key)
                .on(open)
                .expanded(open)
                .tooltip("Register Jiji")
                .on_click(move |_, _, cx| {
                    app.update(cx, |m, cx| {
                        if m.registration_open {
                            m.close_registration(cx)
                        } else {
                            m.open_registration(cx)
                        }
                    });
                }),
        );
        if !open {
            return anchor;
        }
        let panel = self.license_panel(window, cx);
        anchor.child(self.license_layer(panel, cx))
    }

    fn license_layer(&self, panel: Div, cx: &mut Context<Self>) -> impl IntoElement {
        let app = self.app.clone();
        let registered = self.app.read(cx).license.registered;
        let name = if registered {
            "Replace your key"
        } else {
            "Register Jiji"
        };
        popover_layer(
            Anchor::TopRight,
            30.,
            self.register_trap.hold(
                panel
                    .id("register-panel")
                    .role(Role::Dialog)
                    .aria_label(name),
            ),
            cx.listener(move |this, _, _, cx| {
                this.license_error = None;
                app.update(cx, |m, cx| m.close_registration(cx));
            }),
        )
    }

    /// The registration panel: the key field and where to buy one, or —
    /// for a registered copy replacing its key — the field alone.
    fn license_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = theme(cx);
        let registered = self.app.read(cx).license.registered;
        let mut panel = popover(cx)
            .w(px(320.))
            .p(px(14.))
            .flex()
            .flex_col()
            .gap(px(10.));
        let title = |text: &'static str| {
            div()
                .text_size(px(TEXT_M))
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
        };
        let busy = self.license_busy;
        let empty = self.license_input.read(cx).text().trim().is_empty();
        panel = panel
            .child(title(if registered {
                "Replace your key"
            } else {
                "Support Jiji"
            }))
            .child(
                div()
                    .text_size(px(TEXT_S))
                    .line_height(gpui::relative(1.5))
                    .text_color(t.text2)
                    .child(
                        "Jiji and every jj feature are free. A one-time license unlocks \
                         all ten themes and funds development.",
                    ),
            )
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(
                        field(&self.license_input, window, cx)
                            .flex_1()
                            .font_family(t.mono.clone()),
                    )
                    .child(
                        btn(
                            "license-submit",
                            if busy { "Checking…" } else { "Register" },
                        )
                        .primary()
                        .disabled(busy || empty)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.activate_license(window, cx)),
                        ),
                    ),
            );
        if let Some(error) = &self.license_error {
            panel = panel.child(
                div()
                    .id("license-error")
                    .alert(error.clone())
                    .text_size(px(TEXT_S))
                    .text_color(t.danger)
                    .child(error.clone()),
            );
        }
        if registered {
            let app = self.app.clone();
            return panel.child(
                div()
                    .id("license-cancel")
                    .role(Role::Button)
                    .aria_label("Cancel")
                    .tabbable(cx)
                    .text_size(px(TEXT_S))
                    .text_color(t.accent_strong)
                    .cursor_pointer()
                    .hover(|style| style.text_color(t.text1))
                    .child("Cancel")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.license_error = None;
                        app.update(cx, |m, cx| m.close_registration(cx));
                    })),
            );
        }
        let buy = |id: &'static str, name: &'static str, price: String, url: &'static str| {
            v_flex()
                .id(id)
                .role(Role::Link)
                .aria_label(format!("Buy {name}, {price}"))
                .tabbable(cx)
                .flex_1()
                .gap(px(1.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(RADIUS_M))
                .border_1()
                .border_color(t.border1)
                .bg(t.btn_bg)
                .cursor_pointer()
                .hover(|style| style.bg(t.btn_hover))
                .on_click(move |_, _, cx| crate::open_url(cx, url))
                .child(
                    div()
                        .text_size(px(TEXT_S))
                        .font_weight(FontWeight::MEDIUM)
                        .child(name),
                )
                .child(
                    div()
                        .text_size(px(TEXT_XS))
                        .text_color(t.text3)
                        .child(price),
                )
        };
        panel
            .child(
                h_flex()
                    .gap(px(8.))
                    .text_size(px(TEXT_XS))
                    .text_color(t.text3)
                    .child(div().flex_1().h(px(1.)).bg(t.border2))
                    .child("No key yet?")
                    .child(div().flex_1().h(px(1.)).bg(t.border2)),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(buy(
                        "buy-solo",
                        "Solo",
                        format!("{SOLO_PRICE} · 1 device"),
                        SOLO_CHECKOUT_URL,
                    ))
                    .child(buy(
                        "buy-personal",
                        "Personal",
                        format!("{PERSONAL_PRICE} · 5 devices"),
                        PERSONAL_CHECKOUT_URL,
                    )),
            )
            .child(
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(t.text3)
                    .child("Secure checkout via Polar. Your key arrives by email."),
            )
    }

    // ── Settings ──

    /// Everything the app remembers per device, in one panel: how it looks,
    /// what its menus launch, how often it checks upstream, whether a
    /// publish links new stacks as GitHub stacks, the `jiji` command, which
    /// builds it updates to, and the licence.
    fn render_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let open = self.settings_menu.is_open();
        let model = self.app.read(cx);
        // A registered copy replacing its key does so from here.
        let replacing = model.license.registered && model.registration_open;
        let anchor = div()
            .relative()
            .debug_selector(|| "settings-button".into())
            .child(
                icon_btn("settings", IconName::Settings)
                    .size(26., 15.)
                    .on(open || replacing)
                    .expanded(open || replacing)
                    .tooltip("Settings")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.settings_menu.toggle(window, cx);
                        if this.settings_menu.is_open() {
                            this.settings_scroll.set_offset(Default::default());
                        }
                        this.cli_error = None;
                        this.copied_config = None;
                        this.copied_tool = None;
                        cx.notify();
                    })),
            );
        if replacing {
            let panel = self.license_panel(window, cx);
            return anchor.child(self.license_layer(panel, cx));
        }
        if !open {
            return anchor;
        }
        let model = self.app.read(cx);
        let preferred_editor = model.preferred_editor();
        let last_used = model.editor_choices().first().cloned();
        let preferred_terminal = model.preferred_terminal();
        let active_terminal = model
            .terminals
            .iter()
            .find(|terminal| Some(terminal.id) == preferred_terminal.as_deref())
            .or(model.terminals.first())
            .map(|terminal| terminal.id);
        let editors = model.editors.clone();
        let terminals = model.terminals.clone();
        let interval = model.upstream.interval_minutes;
        let check_only = model.upstream.check_only;
        let auto_prs = model.auto_prs();
        let link_new_stacks = model.link_new_stacks();
        let allow_navigation = crate::app::AppModel::navigation_enabled(cx);
        let config_path = model.repo_path().filter(|path| {
            !model.is_demo(path) && model.snapshot().is_some_and(|s| s.backend == "jj-lib")
        });
        let cli = model.cli.status.clone();
        let installing = model.cli.installing;
        let update_alpha = model.update.read(cx).alpha;
        let (registered, plan, display_key) = (
            model.license.registered,
            model.license.plan.clone(),
            model.license.display_key.clone(),
        );

        // A choice among several: a radio button, ticked when it is the one.
        let row =
            |id: gpui::ElementId, label: SharedString, hint: Option<SharedString>, on: bool| {
                let mut el = h_flex()
                    .id(id)
                    .role(Role::RadioButton)
                    .aria_label(match &hint {
                        Some(hint) => SharedString::from(format!("{label}, {hint}")),
                        None => label.clone(),
                    })
                    .aria_toggled(if on {
                        gpui::Toggled::True
                    } else {
                        gpui::Toggled::False
                    })
                    .tabbable_in(t.accent)
                    .gap(px(8.))
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(RADIUS_S))
                    .text_size(px(TEXT_S))
                    .cursor_pointer()
                    .when(on, |el| el.bg(t.bg_well).font_weight(FontWeight::MEDIUM))
                    .hover(|style| style.bg(t.bg_hover))
                    .child(div().flex_1().truncate().child(label));
                if let Some(hint) = hint {
                    el = el.child(div().text_size(px(TEXT_XS)).text_color(t.text3).child(hint));
                }
                el.child(div().w(px(14.)).when(on, |el| {
                    el.child(icon(IconName::Check, 13., t.accent_strong))
                }))
            };
        let note = |text: String| {
            div()
                .px(px(8.))
                .pb(px(4.))
                .text_size(px(TEXT_XS))
                .line_height(gpui::relative(1.5))
                .text_color(t.text3)
                .child(text)
        };
        let section = || {
            v_flex()
                .px(px(8.))
                .pt(px(4.))
                .pb(px(8.))
                .border_t_1()
                .border_color(t.border2)
        };

        let mut sections = vec![("appearance", self.render_appearance(cx))];
        sections.push((
            "shortcuts",
            section().child(
                btn("settings-shortcuts", "Keyboard shortcuts…")
                    .small()
                    .tooltip("View or change shortcuts (⌘/)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.settings_menu.close(window, cx);
                        this.app.update(cx, |m, cx| m.show_shortcuts(cx));
                    })),
            ),
        ));
        let mut launch = section().child(setting_label(IconName::Code, "Preferred editor", cx));
        let choices = |id: &'static str, name: &'static str| {
            v_flex().id(id).role(Role::RadioGroup).aria_label(name)
        };
        if editors.is_empty() {
            launch = launch.child(note(
                "No editor command-line tools found on this machine.".into(),
            ));
        } else {
            let app = self.app.clone();
            let mut group = choices("editor-choices", "Preferred editor").child(
                row(
                    "editor-last".into(),
                    "Last used".into(),
                    last_used.map(|editor| editor.label.into()),
                    preferred_editor.is_none(),
                )
                .on_click(move |_, _, cx| app.update(cx, |m, cx| m.set_preferred_editor(None, cx))),
            );
            for (ix, editor) in editors.iter().enumerate() {
                let app = self.app.clone();
                let id = editor.id;
                group = group.child(
                    row(
                        ("editor", ix).into(),
                        editor.label.into(),
                        None,
                        preferred_editor.as_deref() == Some(id),
                    )
                    .on_click(move |_, _, cx| {
                        app.update(cx, |m, cx| m.set_preferred_editor(Some(id), cx))
                    }),
                );
            }
            launch = launch.child(group);
        }
        sections.push(("editors", launch));
        if !terminals.is_empty() {
            let terminal = section().child(setting_label(IconName::Terminal, "Terminal", cx));
            let mut group = choices("terminal-choices", "Terminal");
            for (ix, terminal) in terminals.iter().enumerate() {
                let app = self.app.clone();
                let id = terminal.id;
                group = group.child(
                    row(
                        ("terminal", ix).into(),
                        terminal.label.into(),
                        None,
                        active_terminal == Some(id),
                    )
                    .on_click(move |_, _, cx| {
                        app.update(cx, |m, cx| m.set_preferred_terminal(Some(id), cx))
                    }),
                );
            }
            sections.push(("terminals", terminal.child(group)));
        }

        let app = self.app.clone();
        let mut machine = section()
            .child(setting_label(IconName::Refresh, "Automatic Git checks", cx))
            .child(
                div().px(px(8.)).pb(px(6.)).child(segmented(
                    "upstream-interval",
                    "Check upstream",
                    UPSTREAM_INTERVALS
                        .iter()
                        .map(|&(minutes, label)| Segment::text(minutes, label))
                        .collect(),
                    &interval,
                    cx,
                    move |minutes, _, cx| {
                        let minutes = *minutes;
                        app.update(cx, |m, cx| m.set_upstream_interval(minutes, cx));
                    },
                )),
            );
        let app = self.app.clone();
        machine = machine
            .child(
                checkbox(
                    "upstream-check-only",
                    "Check branch tips without fetching",
                    Some(check_only),
                    cx,
                    move |_, _, cx| app.update(cx, |m, cx| m.set_check_only(!check_only, cx)),
                )
                .mx(px(8.))
                .h(px(26.))
                .text_size(px(TEXT_S))
                .child("Check branch tips without fetching"),
            )
            .child(note(if interval == 0 {
                "Automatic Git checks are off. Fetch is manual.".into()
            } else if check_only {
                "Read branch tips on open and at this interval. Leave local refs unchanged.".into()
            } else {
                "Fetch on open and at this interval. Tracked bookmarks can move.".into()
            }));
        let app = self.app.clone();
        machine = machine
            .child(
                checkbox(
                    "pr-auto",
                    "Load GitHub PRs on open",
                    Some(auto_prs),
                    cx,
                    move |_, _, cx| app.update(cx, |m, cx| m.set_auto_prs(!auto_prs, cx)),
                )
                .mx(px(8.))
                .h(px(26.))
                .text_size(px(TEXT_S))
                .child("Load GitHub PRs on open"),
            )
            .child(note(
                "Use saved credentials to check PRs when opening or switching repositories.".into(),
            ));
        // What a publish does about GitHub's own stacks when it is not
        // told. The `jiji` command reads the same preference.
        let app = self.app.clone();
        machine = machine
            .child(setting_label(IconName::Stack, "GitHub stacks", cx))
            .child(
                checkbox(
                    "link-new-stacks",
                    "Link new stacks as GitHub stacks",
                    Some(link_new_stacks),
                    cx,
                    move |_, _, cx| {
                        app.update(cx, |m, cx| m.set_link_new_stacks(!link_new_stacks, cx))
                    },
                )
                .mx(px(8.))
                .h(px(26.))
                .text_size(px(TEXT_S))
                .child("Link new stacks as GitHub stacks"),
            )
            .child(note(
                "Change this per publish with --stack or --no-stack.".into(),
            ));
        let app = self.app.clone();
        let hint="Local programs can read the selection, open workspaces and change views. MCP needs --desktop.";
        machine = machine
            .child(setting_label(IconName::Terminal, "Local control", cx))
            .child(
                checkbox(
                    "desktop-navigation",
                    "Allow desktop navigation",
                    Some(allow_navigation),
                    cx,
                    move |_, _, cx| {
                        app.update(cx, |m, cx| m.toggle_navigation(cx));
                    },
                )
                .mx(px(8.))
                .h(px(26.))
                .text_size(px(TEXT_S))
                .child("Allow desktop navigation"),
            )
            .child(note(hint.into()));
        if let Some(path) = config_path {
            let copied = self
                .copied_config
                .as_ref()
                .is_some_and(|(p, allowed)| p == &path && *allowed == allow_navigation);
            let hint="Copy a Jiji server entry for this workspace. It can read code and write agent review notes.";
            machine = machine.child(
                div().px(px(8.)).pb(px(4.)).child(
                    btn(
                        "mcp-copy",
                        if copied {
                            "MCP configuration copied"
                        } else {
                            "Copy MCP configuration"
                        },
                    )
                    .small()
                    .tooltip(hint)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let exe = std::env::current_exe()
                            .ok()
                            .and_then(|p| p.into_os_string().into_string().ok())
                            .unwrap_or_else(|| "jiji".into());
                        let config = jiji_cli::mcp_configuration(&exe, &path, allow_navigation);
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(config));
                        this.copied_tool = None;
                        this.copied_config = Some((path.clone(), allow_navigation));
                        cx.notify();
                    })),
                ),
            );
        }
        sections.push(("repository", machine));
        let mut machine = section().child(setting_label(IconName::Command, "Command line", cx));
        if let Some(cli) = cli {
            if cli.installed {
                let notice = cli_notice(&cli);
                let path = cli.path.unwrap_or_default();
                machine = machine.child(
                    h_flex()
                        .gap(px(8.))
                        .px(px(8.))
                        .pb(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(TEXT_XS))
                                .text_color(t.text3)
                                .child(format!("Installed at {path}")),
                        )
                        .child(btn("cli-uninstall", "Uninstall").small().danger().on_click(
                            cx.listener(|this, _, _, cx| {
                                let task = this.app.update(cx, |m, cx| m.uninstall_cli(cx));
                                this.run_cli(task, cx);
                            }),
                        )),
                );
                if let Some(notice) = notice {
                    machine = machine.child(note(notice));
                }
            } else if let Some(conflict) = cli.conflict {
                machine = machine.child(note(format!("Another jiji occupies {conflict}.")));
            } else {
                machine = machine.child(
                    div().px(px(8.)).pb(px(6.)).flex().flex_col().child(
                        btn(
                            "cli-install",
                            if installing {
                                "Installing…"
                            } else {
                                "Install jiji command"
                            },
                        )
                        .disabled(installing)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let task = this.app.update(cx, |m, cx| m.install_cli(false, cx));
                            this.run_cli(task, cx);
                        })),
                    ),
                );
            }
            if let Some(error) = &self.cli_error {
                machine = machine.child(
                    div()
                        .id("cli-error")
                        .alert(error.clone())
                        .px(px(8.))
                        .pb(px(6.))
                        .text_size(px(TEXT_XS))
                        .text_color(t.danger)
                        .child(error.clone()),
                );
            }
        }
        let mut configs = h_flex().px(px(8.)).gap(px(6.)).pb(px(4.));
        for (target, name) in [
            (jiji_cli::ToolConfig::Jj, "jj"),
            (jiji_cli::ToolConfig::Git, "Git"),
        ] {
            let label = if self.copied_tool == Some(target) {
                format!("{name} config copied")
            } else {
                format!("Copy {name} config")
            };
            configs = configs.child(
                btn(
                    SharedString::from(format!("copy-{}-config", target.name())),
                    label,
                )
                .small()
                .tooltip(format!(
                    "Copy a tool definition for {name} using this executable"
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let program = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.into_os_string().into_string().ok())
                        .unwrap_or_else(|| "jiji".into());
                    let config = target
                        .snippet(&program)
                        .unwrap_or_else(|_| target.snippet("jiji").unwrap());
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(config));
                    this.copied_config = None;
                    this.copied_tool = Some(target);
                    cx.notify();
                })),
            );
        }
        machine = machine.child(configs)
            .child(note("Paste into your user configuration to use Jiji as a diff or merge tool. Your defaults stay the same.".into()));
        sections.push(("command-line", machine));
        // Which builds this copy takes. Back on Stable, a copy on an alpha
        // keeps it until the next release: nothing goes back a version.
        let app = self.app.clone();
        let running_alpha =
            crate::host::update::is_prerelease(crate::host::update::CURRENT_VERSION);
        let channel_note = if running_alpha && !update_alpha {
            "You’ll stay on this alpha build until the next stable release."
        } else {
            "Alpha builds include the latest changes and may have bugs."
        };
        let updates = section()
            .child(setting_label(IconName::Publish, "App updates", cx))
            .child(div().px(px(8.)).pb(px(6.)).child(segmented(
                "update-channel",
                "App updates",
                vec![Segment::text(false, "Stable"), Segment::text(true, "Alpha")],
                &update_alpha,
                cx,
                move |alpha, _, cx| {
                    let alpha = *alpha;
                    app.update(cx, |m, cx| m.set_update_alpha(alpha, cx));
                },
            )))
            .child(note(channel_note.into()));
        sections.push(("updates", updates));

        // The footer: who this copy belongs to, and which build it is. An
        // alpha's longer version takes a line of its own when the licence
        // leaves it no room.
        let mut footer = h_flex()
            .flex_wrap()
            .gap(px(6.))
            .min_h(px(34.))
            .py(px(8.))
            .px(px(12.))
            .border_t_1()
            .border_color(t.border2)
            .text_size(px(TEXT_XS))
            .text_color(t.text3);
        if registered {
            let plan = match plan.as_str() {
                "solo" => "Solo license",
                "personal" => "Personal license",
                _ => "Licensed",
            };
            let app = self.app.clone();
            footer = footer
                .child(icon(IconName::BadgeCheck, 13., t.ok))
                .child(div().text_color(t.text2).child(plan))
                .child(
                    div()
                        .id("license-replace")
                        .role(Role::Button)
                        .aria_label("Replace key")
                        .tabbable(cx)
                        .text_color(t.accent_strong)
                        .cursor_pointer()
                        .hover(|style| style.text_color(t.text1))
                        // A licence file that cannot be read right now
                        // keeps the registration but not the key.
                        .when(!display_key.is_empty(), |el| {
                            el.tooltip(tooltip(format!("Key {display_key}")))
                        })
                        .child("Replace key…")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.settings_menu.close(window, cx);
                            app.update(cx, |m, cx| m.open_registration(cx));
                        })),
                );
        }
        footer = footer.child(
            h_flex().ml_auto().gap(px(4.)).child("Jiji").child(
                div()
                    .font_family(t.mono.clone())
                    .child(crate::host::update::CURRENT_VERSION),
            ),
        );
        sections.push(("build", footer));

        // Reveal a whole set of related controls as Tab reaches it. The
        // choices stay in the same order at every window height.
        let scroll = &self.settings_scroll;
        let mut list = v_flex()
            .id("settings-scroll")
            .max_h(window.viewport_size().height - px(TITLEBAR_H + 18.))
            .scroll_y()
            .track_scroll(scroll);
        for (id, section) in sections {
            let focus = FocusRow::new(id, window, cx);
            list = list.child(focus.row(
                v_flex().id(id).flex_shrink_0().relative().child(section),
                scroll,
                window,
                cx,
            ));
        }
        let panel = popover(cx)
            .w(px(372.))
            .relative()
            .child(list)
            .child(scrollbar("settings-scrollbar", scroll));
        anchor.child(popover_layer(
            Anchor::TopRight,
            30.,
            self.settings_menu
                .panel("settings-panel", Role::Dialog, "Settings", panel),
            cx.listener(|this, _, window, cx| {
                this.settings_menu.close(window, cx);
                cx.notify();
            }),
        ))
    }

    /// Settings' first section: the mode, and a swatch per palette — or,
    /// before registration, what unlocks them.
    fn render_appearance(&mut self, cx: &mut Context<Self>) -> Div {
        let t = theme(cx);
        let model = self.app.read(cx);
        let mode = model.theme_mode();
        let registered = model.license.registered;
        let pref = model.theme_pref();
        let mut section =
            v_flex()
                .p(px(8.))
                .child(setting_label(IconName::SunMoon, "Appearance", cx));
        if !registered {
            let app = self.app.clone();
            return section.child(
                h_flex()
                    .gap(px(10.))
                    .px(px(8.))
                    .pb(px(8.))
                    .child(icon(IconName::Lock, 14., t.text3))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(TEXT_S))
                            .line_height(gpui::relative(1.4))
                            .text_color(t.text2)
                            .child("Ten palettes come with a license."),
                    )
                    .child(btn("unlock-themes", "Unlock").small().on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.settings_menu.close(window, cx);
                            app.update(cx, |m, cx| m.open_registration(cx));
                            cx.notify();
                        },
                    ))),
            );
        }
        let app = self.app.clone();
        section = section.child(div().px(px(8.)).pb(px(4.)).child(segmented(
            "theme-mode",
            "Appearance",
            vec![
                Segment::text(ThemeMode::System, "System").with_icon(IconName::SunMoon),
                Segment::text(ThemeMode::Light, "Light").with_icon(IconName::Sun),
                Segment::text(ThemeMode::Dark, "Dark").with_icon(IconName::Moon),
            ],
            &mode,
            cx,
            move |mode, _, cx| {
                let mode = *mode;
                app.update(cx, |m, cx| m.set_theme_mode(mode, cx));
            },
        )));
        let defs = theme_defs();
        for (label, scheme, current) in [
            ("Dark", Scheme::Dark, pref.dark.as_str()),
            ("Light", Scheme::Light, pref.light.as_str()),
        ] {
            let mut swatches = h_flex()
                .id(SharedString::from(format!("swatches-{label}")))
                .role(Role::RadioGroup)
                .aria_label(format!("{label} palette"))
                .px(px(8.))
                .py(px(3.))
                .gap(px(6.));
            for def in defs.iter().filter(|def| def.scheme == scheme) {
                let selected = def.id == current;
                let app = self.app.clone();
                let id = def.id;
                swatches = swatches.child(
                    v_flex()
                        .id(SharedString::from(format!("swatch-{id}")))
                        .role(Role::RadioButton)
                        .aria_label(def.label)
                        .aria_toggled(if selected {
                            gpui::Toggled::True
                        } else {
                            gpui::Toggled::False
                        })
                        .tabbable(cx)
                        .flex_1()
                        .min_w_0()
                        .h(px(44.))
                        .px(px(6.))
                        .justify_center()
                        .gap(px(3.))
                        .rounded(px(RADIUS_M))
                        .bg(def.bg)
                        .border_1()
                        .border_color(if selected { t.accent } else { t.border1 })
                        .when(selected, |el| el.shadow(ring(t.accent)))
                        .cursor_pointer()
                        .hover(|style| style.border_color(t.accent))
                        .on_click(move |_, _, cx| app.update(cx, |m, cx| m.select_theme(id, cx)))
                        .child(
                            h_flex()
                                .h(px(13.))
                                .gap(px(3.))
                                .child(div().size(px(7.)).rounded_full().bg(def.working_copy))
                                .child(div().w(px(17.)).h(px(3.)).rounded(px(2.)).bg(def.accent))
                                .when(selected, |el| {
                                    el.child(icon(IconName::Check, 13., def.text).ml_auto())
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(TEXT_XS))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(def.text)
                                .child(def.label),
                        ),
                );
            }
            section = section.child(swatches);
        }
        section.child(div().h(px(4.)))
    }

    fn run_cli(&mut self, task: gpui::Task<crate::host::HostResult<()>>, cx: &mut Context<Self>) {
        self.cli_error = None;
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.cli_error = Some(error.message);
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_upstream_chip_tells_each_state_apart() {
        let now = 10 * 60_000;
        assert_eq!(upstream_chip(false, None, None, &[], now), None);
        let (label, tone, title) = upstream_chip(true, None, None, &["origin"], now).unwrap();
        assert_eq!((label.as_str(), tone), ("Checking…", UpstreamTone::Busy));
        assert!(title.contains("origin"));
        let (label, tone, _) =
            upstream_chip(false, None, Some("offline"), &["a", "b"], now).unwrap();
        assert_eq!(
            (label.as_str(), tone),
            ("Fetch failed", UpstreamTone::Error)
        );
        let (label, _, title) =
            upstream_chip(false, Some(7 * 60_000), None, &["a", "b"], now).unwrap();
        assert_eq!(label, "Checked 3m ago");
        assert!(title.contains("2 remotes"));
        assert_eq!(
            upstream_chip(false, None, None, &["origin"], now)
                .unwrap()
                .0,
            "Fetch"
        );
    }

    /// A change of the user's own that someone else's branch holds reads
    /// "immutable" like trunk's history does. Its tag says why, and that
    /// the stack still publishes and lands.
    #[gpui::test]
    fn a_held_change_says_why_it_is_immutable(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, VisualTestContext};
        use jiji_core::snapshot::NodeKind;

        let dir = crate::testing::scratch("held-tip");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let mut snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        let held = snapshot
            .nodes
            .iter_mut()
            .find(|node| node.kind == NodeKind::Mutable)
            .expect("the mock has a mutable change");
        held.kind = NodeKind::Immutable;
        held.held = true;
        let id = held.id.clone();
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        model.update(cx, |model, cx| model.select_node(Some(id), cx));
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let tag = cx
            .debug_bounds("change-held")
            .expect("the tag is on screen");
        cx.simulate_mouse_move(tag.center(), None, Modifiers::none());
        cx.executor()
            .advance_clock(crate::ui::tooltip::SHOW_DELAY * 2);
        cx.run_until_parked();
        let shown = cx.update(|_, cx| crate::ui::tooltip::showing(cx));
        assert_eq!(
            shown.as_deref(),
            Some(
                "Immutable to jj while a branch that is not a bookmark here builds on it. It is \
                 still part of your stack: Publish and Land work as usual. Taking that branch's \
                 pull request over (Take over, on its row in Publish) makes this change editable \
                 again: the branch is then a bookmark of yours, and its pull request a part of \
                 this stack to publish and land"
            )
        );
    }

    #[gpui::test]
    fn a_tab_s_close_button_names_its_shortcut_on_hover(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, VisualTestContext};

        let dir = crate::testing::scratch("tab-close-tip");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let id = model.read_with(cx, |model, _| model.active_id);
        let selector: &'static str = format!("tab-close-{id}").leak();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let close = cx
            .debug_bounds(selector)
            .expect("the tab's close is laid out");
        cx.simulate_mouse_move(close.center(), None, Modifiers::none());
        cx.executor()
            .advance_clock(crate::ui::tooltip::SHOW_DELAY * 2);
        cx.run_until_parked();
        let shown = cx.update(|_, cx| crate::ui::tooltip::showing(cx));
        assert_eq!(
            shown,
            Some(crate::shortcuts::native_label("Close tab (⌘W)").into())
        );
    }

    #[test]
    fn the_chip_reads_each_state_as_the_old_one_did() {
        const MIN: u64 = 60_000;
        // Never checked: a first fetch, naming the remote.
        let (label, tone, title) = upstream_chip(false, None, None, &["origin"], 0).unwrap();
        assert_eq!((label.as_str(), tone), ("Fetch", UpstreamTone::Quiet));
        assert!(title.contains("origin"));
        // Checked: its age, and the way to fetch again.
        let (label, tone, title) =
            upstream_chip(false, Some(0), None, &["origin"], 5 * MIN).unwrap();
        assert_eq!(
            (label.as_str(), tone),
            ("Checked 5m ago", UpstreamTone::Quiet)
        );
        assert!(title.contains("fetch from origin now"));
        // Checking: busy, whatever the last check said.
        let (label, tone, _) =
            upstream_chip(true, Some(0), Some("old failure"), &["origin"], MIN).unwrap();
        assert_eq!((label.as_str(), tone), ("Checking…", UpstreamTone::Busy));
        // Failed: quiet about it, with the story and the retry in the tip.
        let (label, tone, title) = upstream_chip(
            false,
            Some(0),
            Some("could not reach origin"),
            &["origin"],
            MIN,
        )
        .unwrap();
        assert_eq!(
            (label.as_str(), tone),
            ("Fetch failed", UpstreamTone::Error)
        );
        assert!(title.contains("could not reach origin") && title.contains("retry"));
    }

    #[test]
    fn ages_read_in_minutes_then_hours() {
        const MIN: u64 = 60_000;
        assert_eq!(checked_age_label(0, 3 * MIN), "3m ago");
        assert_eq!(checked_age_label(0, 59 * MIN), "59m ago");
        assert_eq!(checked_age_label(0, 60 * MIN), "1h ago");
        assert_eq!(checked_age_label(0, 26 * 60 * MIN), "26h ago");
        // A check finished "after" the heartbeat's clock is just now.
        assert_eq!(checked_age_label(90_000, 30_000), "just now");
    }

    #[test]
    fn ages_are_minute_granular_and_never_negative() {
        assert_eq!(checked_age_label(1000, 500), "just now");
        assert_eq!(checked_age_label(0, 59_999), "just now");
        assert_eq!(checked_age_label(0, 61 * 60_000), "1h ago");
    }

    #[gpui::test]
    fn four_repos_keep_their_names_at_the_minimum_width(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, VisualTestContext};

        let dir = crate::testing::scratch("tab-names");
        let (model, _) = crate::testing::install_mock(&dir, cx);
        let names = ["jiji", "mobile-client", "transit-api", "services-platform"];
        let paths = names.map(|name| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.join(".jj")).unwrap();
            path
        });
        model.update(cx, |m, cx| m.open_paths(paths.into(), cx));
        cx.run_until_parked();
        let window = cx.add_window(Shell::new);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(crate::shell::placement::MIN_SIZE);
        cx.run_until_parked();
        window
            .update(&mut cx, |shell, window, cx| {
                let strip = &shell.tab_strip.scroll;
                assert_eq!(strip.max_offset().x, px(0.));
                for (index, name) in names.iter().enumerate() {
                    assert_eq!(shell.app.read(cx).tabs[index].name.as_deref(), Some(*name));
                    let tab = strip.bounds_for_item(index).unwrap();
                    let text = text_width(name, TEXT_M, FontWeight::SEMIBOLD, window);
                    // The name fits alongside the monogram and the close button.
                    assert!(tab.size.width >= px(text + 16. + 18.), "{name}: {tab:?}");
                }
            })
            .unwrap();
        assert!(cx.debug_bounds("all-tabs").is_none());
        let plus = cx.debug_bounds("new-tab-button").unwrap();
        let palette = cx.debug_bounds("palette-button").unwrap();
        assert!(plus.right() < palette.left());
        cx.simulate_click(palette.center(), Modifiers::none());
        cx.run_until_parked();
        model.read_with(&cx, |m, _| {
            assert_eq!(m.overlay, Some(crate::app::Overlay::Palette))
        });
    }

    #[gpui::test]
    fn overflowing_tabs_follow_switches_and_leave_the_buttons_in_reach(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::testing::press;
        use gpui::{Modifiers, VisualTestContext};

        let dir = crate::testing::scratch("tab-overflow");
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |m, cx| {
            for _ in 0..20 {
                m.new_tab(cx);
            }
        });
        let window = cx.add_window(Shell::new);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let strip = window
            .update(&mut cx, |s, _, _| s.tab_strip.scroll.clone())
            .unwrap();
        cx.simulate_resize(crate::shell::placement::MIN_SIZE);
        cx.run_until_parked();
        assert!(strip.max_offset().x > px(0.));
        assert_eq!(strip.offset().x, -strip.max_offset().x);

        let plus = cx.debug_bounds("new-tab-button").unwrap();
        let menu = cx.debug_bounds("all-tabs").unwrap();
        assert!(strip.bounds().right() <= plus.left() && plus.right() <= menu.left());
        // The menu can switch to a tab even at the far end of the strip.
        cx.simulate_click(menu.center(), Modifiers::none());
        press(window.into(), "down enter", &mut cx);
        model.read_with(&cx, |m, _| assert_eq!(m.active_id, m.tabs[0].id));
        assert_eq!(strip.offset().x, px(0.));

        // The window's tab shortcuts also dismiss the menu.
        cx.simulate_click(menu.center(), Modifiers::none());
        press(window.into(), "ctrl-shift-tab", &mut cx);
        window
            .update(&mut cx, |s, _, _| assert!(!s.tab_strip.menu.is_open()))
            .unwrap();
        assert_eq!(strip.offset().x, -strip.max_offset().x);
        assert_eq!(cx.debug_bounds("new-tab-button"), Some(plus));
        cx.simulate_click(plus.center(), Modifiers::none());
        cx.run_until_parked();
        model.read_with(&cx, |m, _| assert_eq!(m.tabs.len(), 22));
        assert_eq!(strip.offset().x, -strip.max_offset().x);
    }
}
