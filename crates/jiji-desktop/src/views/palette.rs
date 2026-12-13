//! The command palette (⌘K): the keyboard route to every action. Opens
//! and closes instantly — whatever a command opens (a panel, a jumped
//! selection) appears without a lag.

use gpui::{
    div, prelude::*, px, AnyView, App, Context, Entity, FontWeight, ScrollHandle, Subscription,
    Window,
};

use crate::app::{app, tab_label, tab_titles, AppModel};
use crate::logic::autoland::visible_jobs;
use crate::logic::inspect::find_node;
use crate::logic::menu::MenuAction;
use crate::logic::palette::{
    change_context, palette_results, CliState, GlyphTone, OpenTab, PaletteAction, PaletteContext,
    PaletteItem, ThemeChoice,
};
use crate::theme::{theme, theme_defs, RADIUS_M, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::a11y::spoken;
use crate::ui::ScrollY as _;
use crate::ui::{
    h_flex, icon, kbd, mark_for, node_mark, truncated, IconName, InputEvent, Tabular as _,
    TextInput,
};
use crate::views::workbench::VIEW_PRESETS;

struct Palette {
    app: Entity<AppModel>,
    input: Entity<TextInput>,
    items: Vec<PaletteItem>,
    active: usize,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl Palette {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app = app(window, cx);
        let placeholder = if app.read(cx).snapshot().is_some() {
            "Type a command, jj log, change ID or bookmark…"
        } else {
            "Type a command…"
        };
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .placeholder(placeholder)
                .label("Search commands")
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => {
                        this.active = 0;
                        this.refresh(cx);
                        this.scroll.set_offset(gpui::Point::default());
                    }
                    InputEvent::Submit => this.run(this.active, cx),
                    _ => {}
                },
            ),
            cx.observe(&app, |this, _, cx| this.refresh(cx)),
        ];
        let mut this = Self {
            app,
            input,
            items: Vec::new(),
            active: 0,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.refresh(cx);
        this
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().to_owned()
    }

    /// Rebuild the list for the model as it stands.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        let model = self.app.read(cx);
        let snapshot = model.snapshot().cloned();
        let selected = snapshot
            .as_deref()
            .and_then(|snapshot| find_node(snapshot, model.ui().selected_node.as_deref()?));
        let themes: Vec<ThemeChoice> = theme_defs()
            .into_iter()
            .map(|def| ThemeChoice {
                id: def.id,
                label: def.label,
                scheme: def.scheme,
            })
            .collect();
        let (landable, shippable) = (model.landable_stacks(), model.shippable_stacks());
        let (takeable, taken_over) = (model.takeable_prs(), model.taken_over_prs());
        let repo_path = model.repo_path();
        let jobs = visible_jobs(&model.autoland.jobs, repo_path.as_deref());
        let entries: Vec<_> = model
            .tabs
            .iter()
            .map(|tab| (tab.id, tab.name.as_deref(), tab.path.as_deref()))
            .collect();
        let open_tabs: Vec<OpenTab> = tab_titles(&entries)
            .into_iter()
            .zip(&model.tabs)
            .map(|((id, title), tab)| OpenTab {
                id,
                label: match title.hint {
                    Some(hint) => format!("{} — {hint}", title.label),
                    None => tab_label(tab.name.as_deref(), tab.path.as_deref()),
                },
                active: id == model.active_id,
            })
            .collect();
        let reopenable = model.reopenable_tab();
        self.items = palette_results(
            &PaletteContext {
                snapshot: snapshot.as_deref(),
                selected,
                recent_repos: &model.recent_repos,
                can_undo: model.can_undo(),
                can_reopen: model
                    .repo_path()
                    .is_some_and(|p| !model.on_remote() && !model.is_demo(&p)),
                registered: model.license.registered,
                themes: &themes,
                lenses: &VIEW_PRESETS,
                landable: &landable,
                shippable: &shippable,
                takeable: &takeable,
                taken_over: &taken_over,
                autoland_jobs: &jobs,
                cli: model.cli.status.as_ref().map(|status| CliState {
                    installed: status.installed,
                    upgrade_available: status.upgrade_available,
                    path: status.path.as_deref(),
                    conflict: status.conflict.is_some(),
                }),
                open_tabs: &open_tabs,
                reopenable_tab: reopenable.as_deref(),
            },
            &query,
        );
        if let Some(connection) = model
            .repo_path()
            .and_then(|key| model.host.remote.get(&key))
        {
            let disconnected = connection.error().is_some();
            self.items.retain(|item| !matches!(item.action, PaletteAction::Connection(reconnect) if reconnect != disconnected));
        }
        for item in &mut self.items {
            if let Some(shortcut) = &mut item.shortcut {
                *shortcut = crate::shortcuts::display(cx, shortcut);
            }
        }
        self.active = self.active.min(self.items.len().saturating_sub(1));
        cx.notify();
    }

    /// Group headers only make sense for the browsable default list; query
    /// results are one flat ranked list.
    fn grouped(&self, cx: &App) -> bool {
        self.query(cx).trim().is_empty()
    }

    fn travel(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        let last = self.items.len() as isize - 1;
        self.active = (self.active as isize + delta).clamp(0, last) as usize;
        // Keep the active row in view: its place among the list's
        // children counts the group labels above it.
        let labels = if self.grouped(cx) {
            (0..=self.active)
                .filter(|&ix| ix == 0 || self.items[ix - 1].group != self.items[ix].group)
                .count()
        } else {
            0
        };
        if self.active == 0 {
            self.scroll.set_offset(gpui::Point::default());
        } else {
            self.scroll.scroll_to_item(self.active + labels);
        }
        cx.notify();
    }

    fn run(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(action) = self.items.get(index).map(|item| item.action.clone()) else {
            return;
        };
        self.app.update(cx, |model, cx| {
            model.close_overlay(cx);
            match action {
                PaletteAction::Command(seed) => {
                    model.command_seed = seed;
                    model.overlay = Some(crate::app::Overlay::Command);
                    cx.notify();
                }
                PaletteAction::Shortcuts => model.show_shortcuts(cx),
                PaletteAction::Tags => model.show_tags(None, String::new(), cx),
                PaletteAction::Overview => model.show_overview(cx),
                PaletteAction::ChooseRepo => model.choose_repo(cx),
                PaletteAction::Request => model.show_request(String::new(), cx),
                PaletteAction::Clone => model.show_clone(cx),
                PaletteAction::Remote => model.show_remote(cx),
                PaletteAction::Connection(reconnect) => model.change_connection(reconnect, cx),
                PaletteAction::TryDemo => model.try_demo(cx),
                PaletteAction::Walkthrough => model.show_walkthrough(cx),
                PaletteAction::Pin(path) => model.toggle_pin(&path, cx),
                PaletteAction::OpenRecent(path) => model.open_repo_at(path, cx),
                PaletteAction::OpenWorkspace(path) => model.open_workspace(&path, cx),
                PaletteAction::NewWindow(path) => {
                    cx.defer(move |cx| crate::windows::open(path, cx))
                }
                PaletteAction::NewTab => model.new_tab(cx),
                PaletteAction::CloseTab => model.close_active_tab(cx),
                PaletteAction::ReopenTab => model.reopen_closed_tab(cx),
                PaletteAction::SwitchTab(id) => model.activate_tab(id, cx),
                PaletteAction::Refresh => model.refresh_snapshot(cx),
                PaletteAction::ConnectForge => model.connect_forge(cx),
                PaletteAction::CheckBranches => model.check_branches(cx),
                PaletteAction::FetchUpstream => model.check_upstream(true, cx),
                PaletteAction::Undo => model.undo_last_mutation(cx),
                PaletteAction::NewChild(id) => model.run_action(MenuAction::NewChild(id), cx),
                PaletteAction::Edit(id) => model.run_action(MenuAction::Edit(id), cx),
                PaletteAction::Revert(id) => model.run_action(MenuAction::Revert(id), cx),
                PaletteAction::Intent(intent) => model.send_intent(intent, cx),
                PaletteAction::Section(section) => model.go_to_section(section, cx),
                PaletteAction::Goto(id) => model.jump_to_change(&id, cx),
                PaletteAction::SearchHistory(query) => {
                    model.open_search(query.unwrap_or_default(), cx)
                }
                PaletteAction::Mode(mode) => model.set_theme_mode(mode, cx),
                PaletteAction::Theme(id) => model.select_theme(id, cx),
                PaletteAction::SnapshotView(view) => {
                    let path = model.repo_path();
                    let task = model.set_snapshot_view(view, true, cx);
                    model.report(path, task, cx);
                }
                PaletteAction::ToggleSidebar => model.toggle_sidebar(cx),
                PaletteAction::ToggleGraphPanel => model.toggle_graph_panel(cx),
                PaletteAction::AutolandStop => model.stop_autoland(cx),
                PaletteAction::AutolandResume(saved) => {
                    let path = model.repo_path();
                    let task =
                        model.start_autoland(crate::host::autoland::Watch::Resume(saved), cx);
                    model.report(path, task, cx);
                }
                PaletteAction::InstallCli => {
                    let path = model.repo_path();
                    let task = model.install_cli(true, cx);
                    model.report(path, task, cx);
                }
                PaletteAction::UninstallCli => {
                    let path = model.repo_path();
                    let task = model.uninstall_cli(cx);
                    model.report(path, task, cx);
                }
            }
        });
    }

    fn render_row(
        &self,
        item: &PaletteItem,
        index: usize,
        shared_hint: Option<&str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let active = index == self.active;
        let lead = match (&item.glyph, item.icon) {
            (Some((glyph, tone)), _) => div()
                .w(px(18.))
                .flex_shrink_0()
                .flex()
                .justify_center()
                .font_family(t.mono.clone())
                .text_size(px(TEXT_S))
                .text_color(match tone {
                    GlyphTone::WorkingCopy => t.working_copy,
                    GlyphTone::Mutable => t.accent,
                    GlyphTone::Immutable => t.text3,
                })
                .child(*glyph),
            (None, glyph) => div()
                .w(px(18.))
                .flex_shrink_0()
                .flex()
                .justify_center()
                .children(glyph.map(|glyph| {
                    let color = match (item.danger, active) {
                        (true, _) => t.danger,
                        (false, true) => t.accent_strong,
                        (false, false) => t.text3,
                    };
                    icon(glyph, 15., color)
                })),
        };
        let mut title = div()
            .flex_shrink_0()
            .max_w(gpui::relative(0.7))
            .when(active, |el| el.font_weight(FontWeight::MEDIUM));
        if item.glyph.is_some() {
            title = title.font_family(t.mono.clone()).text_size(px(TEXT_S));
        }
        if item.danger {
            title = title.text_color(t.danger);
        }
        let mut row = div()
            .id(("palette-row", index))
            .role(gpui::Role::ListBoxOption)
            .aria_label(spoken_item(item))
            .aria_selected(active)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .h(px(34.))
            .cursor_pointer()
            .flex_shrink_0()
            .px(px(8.))
            .rounded(px(RADIUS_M))
            .text_size(px(TEXT_M))
            .text_color(t.text1)
            .child(lead)
            .child(title.child(truncated(item.title.clone())));
        if active {
            row = row.bg(if item.danger {
                t.danger_dim
            } else {
                t.accent_dim
            });
        }
        let hint = item.hint.as_deref().filter(|hint| {
            !shared_hint.is_some_and(|at| *hint == at || hint.strip_prefix("on ") == Some(at))
        });
        row = match hint {
            Some(hint) => row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TEXT_S))
                    .text_color(t.text3)
                    .child(truncated(hint.to_owned())),
            ),
            None => row.child(div().flex_1()),
        };
        if let Some(keys) = &item.shortcut {
            row = row.child(kbd(keys.clone(), cx).flex_shrink_0());
        }
        // Pointer travel moves the highlight; a list scrolling under a
        // resting pointer does not.
        row.on_mouse_move(cx.listener(move |this, _, _, cx| {
            if this.active != index {
                this.active = index;
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, _, _, cx| this.run(index, cx)))
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let grouped = self.grouped(cx);
        let model = self.app.read(cx);
        let context = model.snapshot().and_then(|snapshot| {
            let node = find_node(snapshot, model.ui().selected_node.as_deref()?)?;
            Some((mark_for(snapshot, &node.id, &t), change_context(node)))
        });

        let mut list = div()
            .id("palette-list")
            .role(gpui::Role::ListBox)
            .aria_label("Commands")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .scroll_y()
            .track_scroll(&self.scroll)
            .pt(px(4.))
            .px(px(8.))
            .pb(px(8.));
        if self.items.is_empty() {
            list = list.child(
                div()
                    .p(px(20.))
                    .flex()
                    .justify_center()
                    .text_size(px(TEXT_S))
                    .text_color(t.text3)
                    .child("No matching command"),
            );
        }
        for index in 0..self.items.len() {
            let item = &self.items[index];
            let shared = context
                .as_ref()
                .filter(|_| grouped && item.group == "Change");
            if grouped && (index == 0 || self.items[index - 1].group != item.group) {
                let mut head = h_flex()
                    .flex_shrink_0()
                    .gap(px(7.))
                    .pt(px(if index == 0 { 7. } else { 14. }))
                    .px(px(10.))
                    .pb(px(6.))
                    .text_size(px(TEXT_XS))
                    .text_color(t.text3)
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text2)
                            .child(item.group),
                    );
                if let Some((mark, at)) = shared {
                    head = head
                        .children(mark.map(|(kind, hue)| node_mark(kind, hue, 10.)))
                        .child(div().min_w_0().child(truncated(at.clone())));
                }
                list = list.child(head);
            }
            list = list.child(self.render_row(item, index, shared.map(|(_, at)| at.as_str()), cx));
        }

        // Focus stays in the field while the arrows move the highlight, so
        // where it went is read out.
        let highlighted = match self.items.get(self.active) {
            Some(item) => format!(
                "{}, {} of {}",
                spoken_item(item),
                self.active + 1,
                self.items.len()
            ),
            None => "No matching command".to_owned(),
        };
        let panel = super::dialog::picker(
            ("palette", IconName::Command, 620., 540.),
            &self.input,
            list,
            &self.scroll,
            Self::travel,
            window,
            cx,
        )
        .aria_label("Command palette")
        .when_some(self.items.get(self.active), |panel, item| {
            let position = format!(
                "{} of {}  ·  {}",
                self.active + 1,
                self.items.len(),
                item.group
            );
            panel.child(super::dialog::picker_footer(
                div().tabular().child(position),
                Some("Select"),
                cx,
            ))
        })
        .child(spoken("palette-highlight", highlighted));

        super::dialog::show_picker(panel, window, cx)
    }
}

/// What a command says to assistive technology: its title, then the hint
/// beside it and its shortcut.
fn spoken_item(item: &PaletteItem) -> String {
    let mut text = item.title.to_string();
    if let Some(hint) = &item.hint {
        text.push_str(", ");
        text.push_str(hint);
    }
    if let Some(keys) = &item.shortcut {
        text.push_str(", ");
        text.push_str(keys);
    }
    text
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| Palette::new(window, cx)).into()
}
