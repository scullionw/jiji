//! The frame: a title bar across the top, the section rail down the left,
//! a status line along the bottom — one L of bg0, a clear step darker —
//! around one full-bleed working area on bg1. The open tab is cut from the
//! working area's surface and runs down into it. Hairlines are the joinery.

pub mod placement;
mod statusbar;
pub mod topbar;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    actions, div, prelude::*, px, AnyView, App, Context, Entity, ExternalPaths, FocusHandle,
    Focusable, FontWeight, KeyBinding, MouseButton, MouseDownEvent, Orientation, Role,
    Subscription, Task, Window,
};

use crate::app::{AppEvent, AppModel, Overlay, Section, UiIntent, SECTIONS};
use crate::views::workbench::{LargerDiffText, ResetDiffText, SmallerDiffText};
use crate::theme::{theme, FONT_UI, RADIUS_M, RAIL_W, TEXT_M};
use crate::ui::focus::{FocusNext, FocusPrev, Return, Trap};
use crate::ui::{
    icon, input, popover_surface, tooltip, v_flex, IconName, PopoverState, Tabbable as _,
};

actions!(
    jiji,
    [
        TogglePalette,
        ShowShortcuts,
        ShowOverview,
        OpenRepo,
        OpenRemote,
        Reconnect,
        FindInDiff,
        SearchHistory,
        Refresh,
        ToggleSidebar,
        ToggleGraph,
        NewWindow,
        CloseWindow,
        NewTab,
        ReopenTab,
        CloseTab,
        NextTab,
        PrevTab,
        Section1,
        Section2,
        Section3,
        Section4,
        Section5,
        Section6,
        CheckUpdates,
        About,
        Help,
        Quit,
        Hide,
        HideOthers,
        ShowAll,
        Minimize,
        Zoom,
        ToggleFullScreen,
        /// Escape: close whatever floats on top.
        Dismiss,
    ]
);

const REPO_URL: &str = "https://github.com/scullionw/jiji";
/// The mutation breadcrumb takes over the status line briefly, then the
/// bar falls back to the snapshot's latest operation.
const BREADCRUMB_LIFE: Duration = Duration::from_secs(8);

/// Shortcuts that work from anywhere in the window.
pub fn bind_keys(cx: &mut App) {
    crate::ui::focus::bind_keys(cx);
    use crate::shortcuts::NativeBindings as _;
    cx.bind_shortcuts([
        KeyBinding::new("cmd-/", ShowShortcuts, None),
        crate::shortcuts::binding(cx, "cmd-k", TogglePalette, None),
        crate::shortcuts::binding(cx, "cmd-shift-o", ShowOverview, None),
        crate::shortcuts::binding(cx, "cmd-o", OpenRepo, None),
        // ⌘F finds within the diff on screen; ⌘⇧F searches all of history.
        // Typed while writing text (a describe editor) it is left alone —
        // except in the find bar's own input, which re-selects its query.
        crate::shortcuts::binding(cx, "cmd-f", FindInDiff, Some("!TextInput")),
        crate::shortcuts::binding(cx, "cmd-f", FindInDiff, Some("FindBar")),
        crate::shortcuts::binding(cx, "cmd-shift-f", SearchHistory, None),
        // ⌘Z and ⇧⌘Z are a text field's own undo and redo while one has
        // the keys; anywhere else the shell takes them as `jj undo` and
        // `jj redo`.
        KeyBinding::new("cmd-z", input::Undo, None),
        KeyBinding::new("cmd-shift-z", input::Redo, None),
        crate::shortcuts::binding(cx, "cmd-r", Refresh, None),
        crate::shortcuts::binding(cx, "cmd-b", ToggleSidebar, None),
        // ⌘⇧B pairs with ⌘B: the graph pane joins the rail out of the
        // way, leaving the diff the whole window.
        crate::shortcuts::binding(cx, "cmd-shift-b", ToggleGraph, None),
        crate::shortcuts::binding(cx, "cmd-n", NewWindow, None),
        crate::shortcuts::binding(cx, "cmd-shift-w", CloseWindow, None),
        // Tabs, like every browser.
        crate::shortcuts::binding(cx, "cmd-t", NewTab, None),
        crate::shortcuts::binding(cx, "cmd-shift-t", ReopenTab, None),
        crate::shortcuts::binding(cx, "cmd-w", CloseTab, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        KeyBinding::new("cmd-shift-]", NextTab, None),
        KeyBinding::new("cmd-shift-[", PrevTab, None),
        KeyBinding::new("cmd-}", NextTab, None),
        KeyBinding::new("cmd-{", PrevTab, None),
        KeyBinding::new("cmd-1", Section1, None),
        KeyBinding::new("cmd-2", Section2, None),
        KeyBinding::new("cmd-3", Section3, None),
        KeyBinding::new("cmd-4", Section4, None),
        KeyBinding::new("cmd-5", Section5, None),
        KeyBinding::new("cmd-6", Section6, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("escape", Dismiss, None),
    ]);
}

/// App-level actions: they act with or without a window in front.
pub fn register_app_actions(cx: &mut App) {
    crate::windows::register(cx);
    cx.on_action(|_: &NewWindow, cx| crate::windows::open(None, cx));
    cx.on_action(|_: &Quit, cx| crate::app::drafts::request_quit(cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Help, cx| crate::open_url(cx, REPO_URL));
    cx.on_action(|_: &About, _| crate::appkit::about_panel(crate::host::update::CURRENT_VERSION));
    cx.on_action(|_: &CheckUpdates, cx| {
        crate::app::focused(cx).update(cx, |model, cx| model.check_for_update_now(cx));
    });
    cx.on_action(|_: &OpenRemote, cx| {
        crate::app::focused(cx).update(cx, |model, cx| model.show_remote(cx));
    });
    cx.on_action(|_: &Reconnect, cx| {
        crate::app::focused(cx).update(cx, |model, cx| model.change_connection(true, cx));
    });
    cx.on_action(|_: &OpenRepo, cx| {
        crate::app::focused(cx).update(cx, |model, cx| model.choose_repo(cx));
    });
}

/// The menu bar is shared. A resize in a background window must not
/// replace the active window's label, including at the end of a transition.
#[derive(Default)]
struct MenuFullScreen(bool);
impl gpui::Global for MenuFullScreen {}

pub fn install_menus(cx: &mut App) {
    let full_screen = cx.default_global::<MenuFullScreen>().0;
    cx.set_menus(menus(full_screen));
}

fn sync_full_screen(window: &Window, cx: &mut App) {
    if window.is_window_active() {
        let current = &mut cx.default_global::<MenuFullScreen>().0;
        let full = window.is_fullscreen();
        if *current != full {
            *current = full;
            install_menus(cx);
        }
    }
}

/// The native menu bar. Items mirror the shell's actions and show the same
/// shortcuts; the full-screen item names what it will do, as AppKit's own
/// does.
fn menus(full_screen: bool) -> Vec<gpui::Menu> {
    use gpui::{Menu, MenuItem, OsAction, SystemMenuType};
    vec![
        Menu {
            name: "Jiji".into(),
            disabled: false,
            items: vec![
                MenuItem::action("About Jiji", About),
                MenuItem::action("Check for Updates…", CheckUpdates),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Hide Jiji", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::action("Show All", ShowAll),
                MenuItem::separator(),
                MenuItem::action("Quit Jiji", Quit),
            ],
        },
        Menu {
            name: "File".into(),
            disabled: false,
            items: vec![
                MenuItem::action("New Window", NewWindow),
                MenuItem::action("New Tab", NewTab),
                MenuItem::action("Open Repository…", OpenRepo),
                MenuItem::action("Open Remote Repository…", OpenRemote),
                MenuItem::action("Reconnect", Reconnect),
                MenuItem::separator(),
                MenuItem::action("Close Tab", CloseTab),
                MenuItem::action("Close Window", CloseWindow),
                MenuItem::action("Reopen Closed Tab", ReopenTab),
            ],
        },
        Menu {
            name: "Edit".into(),
            disabled: false,
            items: vec![
                MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
                MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
                MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
                MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
                MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
                MenuItem::separator(),
                MenuItem::action("Find in Diff", FindInDiff),
                MenuItem::action("Search History…", SearchHistory),
            ],
        },
        Menu {
            name: "View".into(),
            disabled: false,
            items: vec![
                MenuItem::action("Repository Overview", ShowOverview),
                MenuItem::action("Command Palette…", TogglePalette),
                MenuItem::separator(),
                MenuItem::action("Workbench", Section1),
                MenuItem::action("Conflicts", Section2),
                MenuItem::action("Publish", Section3),
                MenuItem::action("Bookmarks", Section4),
                MenuItem::action("Operations", Section5),
                MenuItem::action("Workspaces", Section6),
                MenuItem::separator(),
                MenuItem::action("Toggle Sidebar", ToggleSidebar),
                MenuItem::action("Toggle Graph and Files", ToggleGraph),
                MenuItem::separator(),
                MenuItem::action("Increase Diff Font Size", LargerDiffText),
                MenuItem::action("Decrease Diff Font Size", SmallerDiffText),
                MenuItem::action("Reset Diff Font Size", ResetDiffText),
                MenuItem::separator(),
                MenuItem::action("Refresh", Refresh),
                MenuItem::separator(),
                MenuItem::action(
                    if full_screen {
                        "Exit Full Screen"
                    } else {
                        "Enter Full Screen"
                    },
                    ToggleFullScreen,
                ),
            ],
        },
        Menu {
            name: "Window".into(),
            disabled: false,
            items: vec![
                MenuItem::action("Minimize", Minimize),
                MenuItem::action("Zoom", Zoom),
                MenuItem::separator(),
                MenuItem::action("Show Previous Tab", PrevTab),
                MenuItem::action("Show Next Tab", NextTab),
            ],
        },
        Menu {
            name: "Help".into(),
            disabled: false,
            items: vec![
                MenuItem::action("Keyboard Shortcuts…", ShowShortcuts),
                MenuItem::action("Jiji Help", Help),
            ],
        },
    ]
}

pub struct Shell {
    title: crate::ui::Pane<Self>,
    window_title: String,
    sidebar: crate::ui::Pane<Self>,
    status: crate::ui::Pane<Self>,
    app: Entity<AppModel>,
    focus: FocusHandle,
    /// The section view on screen and what it was built for.
    content: Option<((u64, Option<Section>), AnyView)>,
    /// Where keyboard focus rests while no overlay or field has it: the
    /// section view, so its bare-key shortcuts work without a click.
    content_focus: Option<FocusHandle>,
    /// Folders a Finder drag hovering the window would open.
    drop_paths: Rc<RefCell<Vec<PathBuf>>>,
    undoing: bool,
    breadcrumb_at: Option<Instant>,
    breadcrumb_timer: Option<Task<()>>,
    tab_strip: topbar::TabStrip,
    settings_menu: PopoverState,
    settings_scroll: gpui::ScrollHandle,
    license_error: Option<String>,
    license_busy: bool,
    cli_error: Option<String>,
    copied_config: Option<(String, bool)>,
    copied_tool: Option<jiji_cli::ToolConfig>,
    license_input: Entity<crate::ui::TextInput>,
    overlay: Option<(Overlay, AnyView)>,
    overlay_back: Return,
    register_back: Return,
    /// The registration panel was open at the last sync.
    registering: bool,
    register_trap: Trap,
    /// The context menu on screen, by the opening it was built for.
    menu: Option<(u64, Entity<crate::views::menu::ContextMenu>)>,
    /// Waiting for the window to hold still before keeping where it is.
    window_settle: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Shell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::for_model(crate::app::focused(cx), window, cx)
    }

    pub fn for_model(model: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        crate::app::attach(window.window_handle(), &model, cx);
        window.on_window_should_close(cx, crate::app::drafts::should_close);
        sync_full_screen(window, cx);
        let license_input = cx
            .new(|cx| crate::ui::TextInput::new(window, cx).placeholder("Paste your license key"));
        let subscriptions = vec![
            cx.observe_in(&model, window, |this, _, window, cx| {
                this.sync(window, cx);
                cx.notify();
            }),
            cx.subscribe_in(&model, window, |this, _, event: &AppEvent, window, cx| {
                if *event == AppEvent::Navigation {
                    // A notification can arrive before this event (e.g.
                    // dismissing a picker while switching tabs). sync
                    // already compares the tab and section. Rebuilding
                    // twice would lose the first view's pending intent.
                    this.sync(window, cx);
                }
            }),
            // Following the OS switches between the user's dark and light
            // palettes.
            cx.observe_window_appearance(window, |this, _, cx| {
                this.app.update(cx, |model, cx| model.apply_theme(cx));
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    crate::app::activated(window.window_handle(), cx);
                    sync_full_screen(window, cx);
                    this.app.update(cx, |model, cx| model.window_activated(cx));
                    // Reduce Motion is changed in System Settings, away
                    // from here.
                    crate::ui::motion::follow_system(cx);
                }
            }),
            // Where the window was left survives restarts, once it holds
            // still: every change starts the wait again.
            cx.observe_window_bounds(window, |this, window, cx| {
                sync_full_screen(window, cx);
                this.window_settle = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(placement::SETTLE).await;
                    let _ = this.update_in(cx, |this, window, cx| this.keep_window(window, cx));
                }));
            }),
            cx.subscribe_in(
                &license_input,
                window,
                |this, _, event: &crate::ui::InputEvent, window, cx| {
                    if *event == crate::ui::InputEvent::Submit {
                        this.activate_license(window, cx);
                    }
                },
            ),
            // The focused control went away (its row was deleted, the panel
            // it sat in closed): the keys go to the nearest thing still on
            // screen that takes them, the section rather than the window.
            cx.on_focus_lost(window, |this, window, cx| {
                match window
                    .focus_lost_restore_target(cx)
                    .filter(|target| *target != this.focus)
                {
                    Some(target) => window.focus(&target, cx),
                    None => this.rest_focus(window, cx),
                }
            }),
        ];
        let mut this = Self {
            title: crate::ui::Pane::new(cx, |s, w, cx| s.render_topbar(w, cx).into_any_element()),
            window_title: String::new(),
            sidebar: crate::ui::Pane::new(cx, |s, _, cx| {
                s.render_rail(cx)
                    .map(IntoElement::into_any_element)
                    .unwrap_or_else(|| div().into_any_element())
            }),
            status: crate::ui::Pane::new(cx, |s, _, cx| s.render_statusbar(cx).into_any_element()),
            app: model,
            focus: cx.focus_handle(),
            content: None,
            content_focus: None,
            drop_paths: Rc::default(),
            undoing: false,
            breadcrumb_at: None,
            breadcrumb_timer: None,
            tab_strip: topbar::TabStrip::new(cx),
            settings_menu: PopoverState::new(cx),
            settings_scroll: gpui::ScrollHandle::new(),
            license_error: None,
            license_busy: false,
            cli_error: None,
            copied_config: None,
            copied_tool: None,
            license_input,
            overlay: None,
            overlay_back: Return::default(),
            register_back: Return::default(),
            registering: false,
            register_trap: Trap::new(cx),
            menu: None,
            window_settle: None,
            _subscriptions: subscriptions,
        };
        this.sync(window, cx);
        this.rest_focus(window, cx);
        this
    }

    fn keep_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The last resize of a transition can land before AppKit settles
        // the window's style; by now it has.
        sync_full_screen(window, cx);
        let seen = placement::seen(window, cx);
        self.app.update(cx, |model, _| {
            let state = placement::settle(model.store.window().as_ref(), seen);
            model.store.set_window(&state);
        });
    }

    /// Keep what the shell derives from the model in step: the section
    /// view, the window's name, the breadcrumb's lifetime, the overlays.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.app.read(cx);
        let key = model.view_key();
        // The window's name in Mission Control, the Dock and ⌘-Tab follows
        // the repo on screen (the title bar itself never shows it).
        let title = match model.snapshot() {
            Some(snapshot) => format!("{} — Jiji", snapshot.repo_name),
            None => "Jiji".to_owned(),
        };
        let breadcrumb = model.ui().last_mutation.as_ref().map(|crumb| crumb.at);
        let overlay = model.overlay;
        let registering = model.registration_open;
        let menu_seq = model.menu.as_ref().map(|menu| menu.seq);
        if self.window_title != title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        let changing_view = self.content.as_ref().map(|(built, _)| *built) != Some(key);
        if changing_view || overlay.is_some() {
            self.tab_strip.menu.close(window, cx);
        }
        if changing_view {
            let (view, focus) = crate::views::build(key.1, window, cx);
            self.content = Some((key, view));
            self.content_focus = focus;
            if overlay.is_none() {
                self.rest_focus(window, cx);
            }
        }

        if breadcrumb != self.breadcrumb_at {
            self.breadcrumb_at = breadcrumb;
            self.breadcrumb_timer = breadcrumb.map(|at| {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(BREADCRUMB_LIFE).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.undoing {
                            return;
                        }
                        this.app.update(cx, |model, cx| {
                            let current = model.ui().last_mutation.as_ref().map(|c| c.at);
                            if current == Some(at) {
                                model.dismiss_breadcrumb(cx);
                            }
                        });
                    });
                })
            });
        }

        if self.overlay.as_ref().map(|(kind, _)| *kind) != overlay {
            if let Some(kind) = overlay {
                if self.overlay.is_none() {
                    self.overlay_back.take(window, cx);
                }
                let view = match kind {
                    Overlay::Walkthrough => crate::views::walkthrough::build(window, cx),
                    Overlay::Bisect => crate::views::bisect::build(window, cx),
                    Overlay::Description => crate::views::description::build(window, cx),
                    Overlay::Gerrit { update } => crate::views::gerrit::build(update, window, cx),
                    Overlay::Formatters => crate::views::formatters::build(window, cx),
                    Overlay::Tags => crate::views::tags::build(window, cx),
                    Overlay::Request => crate::views::request::build(window, cx),
                    Overlay::Overview => crate::views::overview::build(window, cx),
                    Overlay::Remote => crate::views::remote::build(window, cx),
                    Overlay::Clone => crate::views::checkout::build(window, cx),
                    Overlay::Command => crate::views::command::build(window, cx),
                    Overlay::Shortcuts => crate::views::shortcuts::build(window, cx),
                    Overlay::Palette => crate::views::palette::build(window, cx),
                    Overlay::Search => crate::views::search::build(window, cx),
                    Overlay::Hide | Overlay::Hidden => crate::views::archive::build(kind, window, cx),
                    Overlay::Feedback(number) => crate::views::feedback::build(number, window, cx),
                };
                self.overlay = Some((kind, view));
            } else {
                self.overlay = None;
                self.rest_focus(window, cx);
                self.overlay_back.give_back(window, cx);
            }
        }
        if self.menu.as_ref().map(|(seq, _)| *seq) != menu_seq {
            self.menu = crate::views::menu::build(&self.app, window, cx);
        }
        // The registration panel opens with its key field ready to paste
        // into, and gives focus back when it closes.
        if registering != std::mem::replace(&mut self.registering, registering) {
            if registering {
                self.register_back.take(window, cx);
                self.license_input
                    .update(cx, |input, cx| input.focus(window, cx));
            } else {
                self.register_back.give_back(window, cx);
            }
        }
    }

    /// The section view on screen, when it is a `V`.
    pub fn section<V: 'static>(&self) -> Option<Entity<V>> {
        let (_, view) = self.content.as_ref()?;
        view.clone().downcast().ok()
    }

    #[cfg(test)]
    pub fn overlay<V: 'static>(&self) -> Option<Entity<V>> {
        self.overlay.as_ref()?.1.clone().downcast().ok()
    }

    fn rest_focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(self.content_focus.as_ref().unwrap_or(&self.focus), cx);
    }

    fn go_to(&mut self, index: usize, cx: &mut Context<Self>) {
        self.app
            .update(cx, |model, cx| model.go_to_section(SECTIONS[index], cx));
    }

    fn activate_license(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.license_busy {
            return;
        }
        let key = self.license_input.read(cx).text().to_owned();
        self.license_busy = true;
        self.license_error = None;
        cx.notify();
        let task = self
            .app
            .update(cx, |model, cx| model.activate_license(key, cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.license_busy = false;
                match result {
                    Ok(()) => {
                        this.license_input
                            .update(cx, |input, cx| input.set_text("", cx));
                        // The key took: Settings opens in the panel's
                        // place, its footer naming the licence and its
                        // palettes now unlocked.
                        this.app.update(cx, |m, cx| m.close_registration(cx));
                        this.settings_menu.open(window, cx);
                    }
                    Err(message) => this.license_error = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if self.undoing {
            return;
        }
        self.undoing = true;
        self.app
            .update(cx, |model, cx| model.undo_last_mutation(cx));
        // The undo's own breadcrumb replaces this one when it lands.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.undoing = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_strip.menu.is_open() {
            self.tab_strip.menu.close(window, cx);
            cx.notify();
            return;
        }
        if self.settings_menu.is_open() {
            self.settings_menu.close(window, cx);
            cx.notify();
            return;
        }
        let handled = self.app.update(cx, |model, cx| {
            if model.registration_open {
                model.close_registration(cx);
                true
            } else if model.overlay.is_some() {
                model.close_overlay(cx);
                true
            } else {
                false
            }
        });
        if !handled {
            cx.propagate();
        }
    }

    fn render_rail(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let t = theme(cx);
        let model = self.app.read(cx);
        // No repo, no sections: the welcome screen gets the whole window.
        let snapshot = model.snapshot()?;
        if model.sidebar_collapsed {
            return None;
        }
        let active = model.section();
        // The inbox count rides the rail so conflict state is never
        // hidden behind a section switch.
        let conflicts = snapshot.conflicts.len();
        let items = SECTIONS.map(|section| (section, section.glyph()));
        // To assistive technology the rail is what it does: a vertical tab
        // list whose tabs switch the section filling the window.
        let mut rail = v_flex()
            .id("rail")
            .role(Role::TabList)
            .aria_label("Sections")
            .aria_orientation(Orientation::Vertical)
            .w(px(RAIL_W))
            .h_full()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.))
            .pt(px(5.))
            .border_r_1()
            .border_color(t.border2);
        for (ix, (section, glyph)) in items.into_iter().enumerate() {
            if model.on_remote() && matches!(section, Section::Publish | Section::Workspaces) {
                continue;
            }
            let is_active = section == active;
            let group = format!("rail-{ix}");
            let shortcut = crate::shortcuts::native_label(&format!("⌘{}", ix + 1));
            let mut item = div()
                .id(("rail", ix))
                .role(Role::Tab)
                .aria_label(section.label())
                .aria_selected(is_active)
                .aria_keyshortcuts(shortcut.clone())
                .tabbable(cx)
                .group(group.clone())
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded(px(RADIUS_M))
                .cursor_pointer()
                .tooltip(tooltip(format!("{} ({shortcut})", section.label())))
                .on_click(cx.listener(move |this, _, _, cx| this.go_to(ix, cx)));
            item = if is_active {
                // The current section: its glyph in its own hue on a tint
                // of it, the one colored tile on the rail.
                let hue = section.hue(&t);
                item.bg(crate::theme::Theme::fade(
                    hue,
                    if t.is_dark() { 0.16 } else { 0.12 },
                ))
                .child(
                    div()
                        .absolute()
                        .left(px(-5.))
                        .w(px(3.))
                        .h(px(20.))
                        .rounded_r(px(2.))
                        .bg(hue),
                )
                .child(icon(glyph, 18., hue))
            } else {
                item.hover(|style| style.bg(t.bg_hover)).child(
                    icon(glyph, 18., t.text3).group_hover(group, |style| style.text_color(t.text1)),
                )
            };
            if section == Section::Conflicts && conflicts > 0 {
                item = item.aria_description(crate::logic::text::counted(conflicts, "conflict"));
                item = item.child(
                    div()
                        .absolute()
                        .top(px(-1.))
                        .right(px(-2.))
                        .min_w(px(16.))
                        .h(px(16.))
                        .px(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.))
                        .bg(t.danger_fill())
                        .border_2()
                        .border_color(t.bg0)
                        .text_color(gpui::white())
                        .text_size(px(10.))
                        .font_weight(FontWeight::BOLD)
                        .child(if conflicts > 9 {
                            "9+".to_owned()
                        } else {
                            conflicts.to_string()
                        }),
                );
            }
            rail = rail.child(item);
        }
        Some(rail)
    }

    fn render_drop_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let paths = self.drop_paths.borrow();
        let label = match paths.as_slice() {
            [] => "Open in Jiji".to_owned(),
            [only] => format!(
                "Open \u{201c}{}\u{201d}",
                only.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
            many => format!("Open {} folders", many.len()),
        };
        let recorded = self.drop_paths.clone();
        let (scrim, accent) = (t.scrim, t.accent);
        // Finder drags open repos on drop, like the Dock icon does. The
        // overlay only answers the drag; it never takes pointer events.
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .invisible()
            .drag_over::<ExternalPaths>(move |style, paths, _, _| {
                *recorded.borrow_mut() = paths.paths().to_vec();
                style.visible().bg(scrim).border_2().border_color(accent)
            })
            .child(
                // GPUI hit-tests even invisible children. Leave the center clickable.
                popover_surface(cx)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .max_w(px(420.))
                    .px(px(16.))
                    .py(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(icon(IconName::Folder, 16., t.text3))
                    .child(div().truncate().child(label)),
            )
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "headless")]
        crate::headless::timing(
            "render",
            "-",
            f32::from(window.viewport_size().width).round() as usize,
        );
        // A second input (notably key-up) can force GPUI to draw before
        // it delivers Navigation. Never render the outgoing view with
        // the incoming tab's selection, or replay the old tab strip.
        let key = self.app.read(cx).view_key();
        let current = self
            .content
            .as_ref()
            .is_some_and(|(built, _)| *built == key);
        if !current {
            self.sync(window, cx);
        }
        let t = theme(cx);
        let content = self.content.as_ref().map(|(_, view)| view.clone());
        let repo_open = self.app.read(cx).repo_path().is_some();
        let model = self.app.read(cx);
        let rail = model.snapshot().is_some() && !model.sidebar_collapsed;
        div()
            .id("shell")
            .key_context("Shell")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg0)
            .text_color(t.text1)
            .text_size(px(TEXT_M))
            .line_height(gpui::relative(1.45))
            .font_family(FONT_UI)
            .on_action(cx.listener(|this, _: &ShowOverview, _, cx| {
                this.app.update(cx, |m, cx| m.show_overview(cx));
            }))
            .on_action(cx.listener(|this, _: &ShowShortcuts, window, cx| {
                if this.settings_menu.is_open() {
                    this.settings_menu.close(window, cx);
                }
                this.app.update(cx, |m, cx| m.show_shortcuts(cx));
            }))
            .on_action(cx.listener(|this, _: &TogglePalette, _, cx| {
                this.app.update(cx, |model, cx| model.toggle_palette(cx));
            }))
            .on_action(cx.listener(|this, _: &FindInDiff, _, cx| {
                this.app
                    .update(cx, |model, cx| model.send_intent(UiIntent::Find, cx));
            }))
            .on_action(cx.listener(|this, _: &SearchHistory, _, cx| {
                this.app.update(cx, |model, cx| model.open_search("", cx));
            }))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.app.update(cx, |model, cx| model.refresh_snapshot(cx));
            }))
            // Undo and Redo that no text field took, from the keys or the
            // Edit menu: `jj undo` and `jj redo` on the repo on screen. Only
            // with a repo open, so the menu greys them without one, and only
            // while this window has the keys: the menu sends them here even
            // from a panel or sheet in front of it, such as the Open panel.
            .when(repo_open, |shell| {
                shell
                    .on_action(cx.listener(|this, _: &input::Undo, window, cx| {
                        if window.is_window_active() {
                            this.app.update(cx, |model, cx| {
                                model.mutate_quiet(cx, |backend, path| backend.undo(path))
                            });
                        }
                    }))
                    .on_action(cx.listener(|this, _: &input::Redo, window, cx| {
                        if window.is_window_active() {
                            this.app.update(cx, |model, cx| {
                                model.mutate_quiet(cx, |backend, path| backend.redo(path))
                            });
                        }
                    }))
            })
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.app.update(cx, |model, cx| model.toggle_sidebar(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleGraph, _, cx| {
                this.app
                    .update(cx, |model, cx| model.toggle_graph_panel(cx));
            }))
            .on_action(cx.listener(|this, _: &NewTab, _, cx| {
                this.app.update(cx, |model, cx| model.new_tab(cx));
            }))
            .on_action(cx.listener(|this, _: &ReopenTab, _, cx| {
                this.app.update(cx, |model, cx| model.reopen_closed_tab(cx));
            }))
            .on_action(cx.listener(|this, _: &CloseTab, _, cx| {
                this.app.update(cx, |model, cx| model.close_active_tab(cx));
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                this.app.update(cx, |model, cx| model.cycle_tab(1, cx));
            }))
            .on_action(cx.listener(|this, _: &PrevTab, _, cx| {
                this.app.update(cx, |model, cx| model.cycle_tab(-1, cx));
            }))
            .on_action(cx.listener(|this, _: &Section1, _, cx| this.go_to(0, cx)))
            .on_action(cx.listener(|this, _: &Section2, _, cx| this.go_to(1, cx)))
            .on_action(cx.listener(|this, _: &Section3, _, cx| this.go_to(2, cx)))
            .on_action(cx.listener(|this, _: &Section4, _, cx| this.go_to(3, cx)))
            .on_action(cx.listener(|this, _: &Section5, _, cx| this.go_to(4, cx)))
            .on_action(cx.listener(|this, _: &Section6, _, cx| this.go_to(5, cx)))
            .on_action(|_: &CloseWindow, window, cx| {
                if crate::app::drafts::should_close(window, cx) {
                    window.remove_window();
                }
            })
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrev, window, cx| window.focus_prev(cx))
            // A right-click nothing more specific answered.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.app.update(cx, |model, cx| {
                        model.open_surface_menu(event.position, "", cx)
                    });
                }),
            )
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.drop_paths.borrow_mut().clear();
                let paths = paths.paths().to_vec();
                this.app.update(cx, |model, cx| model.open_paths(paths, cx));
            }))
            .child(crate::ui::tooltip_guard())
            .child(
                self.title.element(
                    gpui::StyleRefinement::default()
                        .w_full()
                        .h(px(crate::theme::TITLEBAR_H)),
                    window,
                    current,
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .children(rail.then(|| {
                        self.sidebar.element(
                            gpui::StyleRefinement::default().w(px(RAIL_W)).h_full(),
                            window,
                            current,
                        )
                    }))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .bg(t.bg1)
                            .overflow_hidden()
                            .children(content),
                    ),
            )
            .child(
                self.status.element(
                    gpui::StyleRefinement::default()
                        .w_full()
                        .h(px(crate::theme::STATUSBAR_H)),
                    window,
                    current,
                ),
            )
            .children(self.overlay.as_ref().map(|(_, view)| view.clone()))
            .children(self.menu.as_ref().map(|(_, menu)| menu.clone()))
            .child(self.render_drop_overlay(cx))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::{TestAppContext, WindowHandle};

    use super::Shell;
    use crate::app::{AppModel, ThemeMode};
    use crate::testing::press;

    fn mock_shell(
        name: &str,
        cx: &mut TestAppContext,
    ) -> (
        crate::testing::Scratch,
        gpui::Entity<AppModel>,
        WindowHandle<Shell>,
    ) {
        let dir = crate::testing::scratch(name);
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        (dir, model, window)
    }

    fn second_window(
        first: &gpui::Entity<AppModel>,
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<AppModel>, WindowHandle<Shell>) {
        let second = cx.update(|cx| {
            let store = first.read(cx).store.new_window();
            let host = crate::host::Host::with_backend(
                Box::new(jiji_core::MockBackend::default()),
                Box::new(crate::host::forge::Offline),
                store.dir().into(),
            );
            AppModel::build_over(host, store, "Menlo".into(), false, cx)
        });
        let other = second.clone();
        let two = cx.add_window(move |w, cx| Shell::for_model(other, w, cx));
        cx.run_until_parked();
        (second, two)
    }

    #[gpui::test]
    fn tab_shortcuts_show_the_destination_diff_on_the_first_draw(cx: &mut TestAppContext) {
        use crate::views::workbench::WorkbenchView;
        use gpui::{AppContext as _, InputEvent as _, KeyUpEvent, Keystroke};

        let dir = crate::testing::scratch("tab-first-draw");
        let model = crate::testing::install(&dir, cx);
        let window = cx.add_window(Shell::new);
        for name in ["alpha", "beta"] {
            let repo = crate::testing::jj_repo(&dir, name);
            std::fs::write(Path::new(&repo).join(name), "hello\n").unwrap();
            model.update(cx, |m, cx| m.open_repo_at(repo, cx));
            cx.run_until_parked();
        }

        for (key, name) in [("ctrl-tab", "alpha"), ("ctrl-shift-tab", "beta")] {
            cx.update_window(window.into(), |root, window, cx| {
                // GPUI can draw for key-up before it delivers the model's
                // navigation event. Check that frame, before running tasks.
                let keystroke = Keystroke::parse(key).unwrap();
                window.dispatch_keystroke(keystroke.clone(), cx);
                window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
                let shell = root.downcast::<Shell>().unwrap();
                let view = shell.read(cx).section::<WorkbenchView>().unwrap();
                let snapshot = model.read(cx).snapshot().unwrap();
                assert_eq!(snapshot.repo_name, name);
                assert_eq!(
                    view.read(cx)
                        .visible_path(&snapshot.repo_path, &snapshot.working_copy, cx)
                        .as_deref(),
                    Some(name),
                );
            })
            .unwrap();
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn two_windows_route_keys_and_overlays_to_their_own_models(cx: &mut TestAppContext) {
        use crate::app::{self, Overlay};
        let (dir, first, one) = mock_shell("two-windows", cx);
        let (second, two) = second_window(&first, cx);
        let overlay =
            |m: &gpui::Entity<AppModel>, cx: &mut TestAppContext| m.read_with(cx, |m, _| m.overlay);
        let first_path = first
            .read_with(cx, |m, _| m.repo_path())
            .expect("workbench");
        assert!(second.read_with(cx, |m, _| m.repo_path()).is_none());
        // Keyboard focus in the platform test double need not follow
        // either of the windows to which we deliver commands.
        press(one.into(), "cmd-k", cx);
        press(two.into(), "cmd-/", cx);
        assert_eq!(overlay(&first, cx), Some(Overlay::Palette));
        assert_eq!(overlay(&second, cx), Some(Overlay::Shortcuts));
        press(one.into(), "escape", cx);
        assert_eq!(overlay(&first, cx), None);
        assert_eq!(overlay(&second, cx), Some(Overlay::Shortcuts));
        press(two.into(), "escape cmd-t", cx);
        assert_eq!(second.read_with(cx, |m, _| m.tabs.len()), 2);
        assert_eq!(first.read_with(cx, |m, _| m.tabs.len()), 1);
        assert_eq!(first.read_with(cx, |m, _| m.repo_path()), Some(first_path));
        let path = dir.join("other");
        std::fs::create_dir_all(path.join(".jj")).unwrap();
        second.update(cx, |m, cx| {
            m.open_repo_at(path.to_string_lossy().into_owned(), cx)
        });
        cx.run_until_parked();
        assert!(first.read_with(cx, |m, _| m
            .recent_repos
            .iter()
            .any(|r| Path::new(&r.path) == path)));
        second.update(cx, |m, cx| m.set_check_only(false, cx));
        cx.run_until_parked();
        assert!(!first.read_with(cx, |m, _| m.upstream.check_only));
        cx.update(|cx| app::closed(gpui::AnyWindowHandle::from(one).window_id(), cx));
        assert!(first.read_with(cx, |m, _| m.window.is_none()));
        assert_eq!(cx.update(|cx| app::focused(cx)), second);
        assert_eq!(
            crate::store::Store::at(dir.join("data")).tabs().repos[0].path,
            path.to_string_lossy()
        );
        press(two.into(), "cmd-k", cx);
        assert_eq!(overlay(&second, cx), Some(Overlay::Palette));
    }

    #[gpui::test]
    fn settings_open_change_and_close_from_the_keyboard(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_shell("keyboard-settings", cx);
        let keys = window.into();
        let focused = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| window.focused(cx))
                .unwrap()
        };

        // From the section, back through the rail's six tabs to the title
        // bar's last control: Settings, ringed, since the keyboard took it.
        press(
            keys,
            "shift-tab shift-tab shift-tab shift-tab shift-tab shift-tab",
            cx,
        );
        let rail_first = focused(cx);
        press(keys, "shift-tab", cx);
        let settings = focused(cx).expect("Settings has the keys");
        assert_ne!(Some(&settings), rail_first.as_ref());
        window
            .update(cx, |_, window, _| assert!(window.last_input_was_keyboard()))
            .unwrap();

        // Space opens it, and the panel takes the keys.
        press(keys, "space", cx);
        let open = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, window, cx| {
                    let menu = &shell.settings_menu;
                    (menu.is_open(), menu.holds_focus(window, cx))
                })
                .unwrap()
        };
        assert_eq!(open(cx), (true, true));

        // Tab enters at Appearance's first choice; the second is Light.
        press(keys, "tab tab space", cx);
        model.read_with(cx, |model, _| {
            assert_eq!(model.theme_mode(), ThemeMode::Light)
        });

        // Tab and Shift-Tab come round inside the open panel, never past it.
        for key in ["tab", "shift-tab"] {
            for _ in 0..24 {
                press(keys, key, cx);
                assert_eq!(open(cx), (true, true), "after {key}");
            }
        }

        // Escape closes it, and the keys go back to Settings.
        press(keys, "escape", cx);
        assert!(!open(cx).0);
        assert_eq!(focused(cx), Some(settings));
    }

    #[gpui::test]
    fn settings_scrolls_to_the_focused_group_in_a_short_window(cx: &mut TestAppContext) {
        let (_dir, _model, window) = mock_shell("settings-scroll", cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(super::placement::MIN_SIZE);
        cx.run_until_parked();
        let at = cx.debug_bounds("settings-button").unwrap().center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        let offset = |cx: &mut gpui::VisualTestContext| {
            window
                .update(cx, |shell, _, _| shell.settings_scroll.offset().y)
                .unwrap()
        };
        assert_eq!(offset(&mut cx), gpui::px(0.));
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert!(offset(&mut cx) < gpui::px(0.));
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(offset(&mut cx), gpui::px(0.));
    }

    #[gpui::test]
    fn about_is_the_system_panel_with_or_without_a_window(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("about-panel");
        crate::testing::install(&dir, cx);
        // The standard panel belongs to the app, not to a window.
        cx.update(|cx| assert!(cx.is_action_available(&super::About)));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        cx.update(|cx| cx.dispatch_action(&super::About));
        cx.run_until_parked();
        // No alert of the app's own in its place.
        let cx = gpui::VisualTestContext::from_window(window.into(), cx);
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn the_view_menu_offers_the_way_out_of_full_screen(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_shell("full-screen-menu", cx);
        window.update(cx, |_, w, _| w.activate_window()).unwrap();
        cx.run_until_parked();
        let item = |cx: &mut TestAppContext| {
            let menus = cx.update(|cx| cx.get_menus()).unwrap_or_default();
            menus
                .iter()
                .find(|menu| menu.name == "View")
                .and_then(|view| {
                    view.items.iter().find_map(|item| match item {
                        gpui::OwnedMenuItem::Action { name, .. }
                            if name.contains("Full Screen") =>
                        {
                            Some(name.clone())
                        }
                        _ => None,
                    })
                })
        };
        cx.simulate_keystrokes(window.into(), "ctrl-cmd-f");
        cx.run_until_parked();
        assert_eq!(item(cx).as_deref(), Some("Exit Full Screen"));
        let (_, other) = second_window(&model, cx);
        other.update(cx, |_, w, _| w.activate_window()).unwrap();
        cx.run_until_parked();
        assert_eq!(item(cx).as_deref(), Some("Enter Full Screen"));
        window
            .update(cx, |shell, w, cx| shell.keep_window(w, cx))
            .unwrap();
        assert_eq!(item(cx).as_deref(), Some("Enter Full Screen"));
        window.update(cx, |_, w, _| w.activate_window()).unwrap();
        cx.run_until_parked();
        assert_eq!(item(cx).as_deref(), Some("Exit Full Screen"));
        cx.simulate_keystrokes(window.into(), "ctrl-cmd-f");
        cx.run_until_parked();
        assert_eq!(item(cx).as_deref(), Some("Enter Full Screen"));
    }

    #[gpui::test]
    fn a_click_presses_a_control_without_taking_the_keys(cx: &mut TestAppContext) {
        use gpui::{Modifiers, VisualTestContext};

        let (_dir, _model, window) = mock_shell("click-keeps-focus", cx);
        let before = window
            .update(cx, |_, window, cx| window.focused(cx))
            .unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let settings = cx
            .debug_bounds("settings-button")
            .expect("Settings is on screen");
        cx.simulate_click(settings.center(), Modifiers::none());
        let (open, after, keyboard) = window
            .update(&mut cx, |shell, window, cx| {
                (
                    shell.settings_menu.is_open(),
                    window.focused(cx),
                    window.last_input_was_keyboard(),
                )
            })
            .unwrap();
        // It opened; the panel has the keys (so Tab enters it), and with
        // the mouse in hand nothing wears the ring.
        assert!(open);
        assert_ne!(after, before);
        assert!(!keyboard);

        // Escape gives the keys back to the section, not to the button.
        cx.simulate_keystrokes("escape");
        let back = window
            .update(&mut cx, |_, window, cx| window.focused(cx))
            .unwrap();
        assert_eq!(back, before);
    }
}
