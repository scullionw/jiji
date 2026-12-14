//! Workspaces: each working copy of the repository, in a folder of its
//! own. Open one in a tab, add one, forget one, and update the open one
//! when another moved the repository under it.

use std::path::{Path, PathBuf};

use gpui::{
    div, prelude::*, px, AnyElement, Context, Div, Entity, FocusHandle, Focusable, FontWeight,
    Role, ScrollHandle, SharedString, Window,
};
use jiji_core::snapshot::{MutationOutcome, RepoSnapshot, WorkspaceSummary};
use jiji_core::{BackendError, RepoBackend};

use super::welcome::short_path;
use super::ConfirmPlan;
use crate::app::{app, AppEvent, AppModel, Section, UiIntent};
use crate::logic::inspect::{find_node, summary_of};
use crate::logic::text::short_id;
use crate::shell::Dismiss;
use crate::theme::{theme, ROW_H, TEXT_S, TEXT_XS};
use crate::ui::focus::FocusRow;
use crate::ui::input::field;
use crate::ui::ScrollY as _;
use crate::ui::{
    btn, consequences, h_flex, icon, line_of, mark_for, node_mark, page_bar_marked, plan_actions,
    plan_panel, plan_title, rich, scrollbar, tag, tooltip, tray, truncated, v_flex, IconName,
    InputEvent, Tabbable as _, TextInput, PAGE_PAD,
};

const NAME_W: f32 = 220.;

// Both the header and the rows reserve the same columns. Give long paths
// some of the extra room on wide windows and leave the rest to the title.
fn name_cell() -> Div {
    h_flex()
        .w(gpui::relative(0.2))
        .max_w(px(NAME_W))
        .flex_shrink_0()
}

fn folder_cell() -> Div {
    h_flex()
        .w(gpui::relative(0.34))
        .max_w(px(440.))
        .flex_shrink_0()
}

fn columns() -> Div {
    h_flex().gap(px(12.)).px(px(PAGE_PAD))
}

pub struct WorkspacesView {
    app: Entity<AppModel>,
    focus: FocusHandle,
    /// The New Workspace tray, while open, with the change it starts on
    /// when one was named.
    adding: Option<Option<String>>,
    name: Entity<TextInput>,
    folder: Entity<TextInput>,
    /// Typed into, so it no longer follows the name.
    folder_edited: bool,
    /// The workspace whose Forget waits for its confirm.
    forgetting: Option<String>,
    busy: bool,
    /// The tray's or the confirm's refusal.
    error: Option<String>,
    scroll: ScrollHandle,
}

impl Focusable for WorkspacesView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The repository's own folder, which new workspaces sit beside: the
/// default workspace's, or the open one's when jj has no record of it.
fn repo_folder(snapshot: &RepoSnapshot) -> &str {
    let default = snapshot.workspaces.iter().find(|w| w.is_default);
    default
        .and_then(|w| w.path.as_deref())
        .unwrap_or(&snapshot.repo_path)
}

/// What the folder field names: `~` is the home folder, and a relative
/// path sits beside the repository's folder.
fn folder_path(text: &str, repo_folder: &str) -> PathBuf {
    // Match short_path's home component with either Windows separator.
    if let (Ok(rest), Some(home)) = (Path::new(text).strip_prefix("~"), std::env::home_dir()) {
        return home.join(rest);
    }
    let beside = Path::new(repo_folder).parent();
    beside.unwrap_or(Path::new("/")).join(text)
}

impl WorkspacesView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app = app(window, cx);
        cx.observe(&app, |_, _, cx| cx.notify()).detach();
        cx.subscribe_in(&app, window, |this, _, event: &AppEvent, window, cx| {
            if *event == AppEvent::Intent {
                this.take_intent(window, cx);
            }
        })
        .detach();
        let name = cx.new(|cx| TextInput::new(window, cx).label("Workspace name"));
        let folder = cx.new(|cx| TextInput::new(window, cx).label("Folder"));
        for (input, is_folder) in [(&name, false), (&folder, true)] {
            cx.subscribe(input, move |this, _, event: &InputEvent, cx| match event {
                InputEvent::Change if is_folder => this.folder_edited = true,
                InputEvent::Change => this.follow_name(cx),
                InputEvent::Submit => this.create(cx),
                _ => {}
            })
            .detach();
        }
        let mut view = Self {
            app,
            focus: cx.focus_handle(),
            adding: None,
            name,
            folder,
            folder_edited: false,
            forgetting: None,
            busy: false,
            error: None,
            scroll: ScrollHandle::new(),
        };
        view.take_intent(window, cx);
        view
    }

    /// The palette's "New workspace…" and a change's "New Workspace Here…".
    /// A menu or the palette closing builds the page once before the
    /// navigation builds it again, so every page built for the intent opens
    /// the tray, and the intent is let go once the effects settle.
    fn take_intent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.app.read(cx).intent.clone();
        if let Some(UiIntent::NewWorkspace { revision }) = pending {
            self.open_tray(revision, window, cx);
            cx.defer_in(window, |this, _, cx| {
                let ours = |intent: &UiIntent| matches!(intent, UiIntent::NewWorkspace { .. });
                this.app.update(cx, |model, _| model.take_intent(ours));
            });
        }
    }

    fn open_tray(&mut self, revision: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        (self.adding, self.forgetting, self.error) = (Some(revision), None, None);
        self.folder_edited = false;
        self.folder.update(cx, |input, cx| input.set_text("", cx));
        self.name.update(cx, |input, cx| input.set_text("", cx));
        // After the shell has settled focus on a page it just built.
        cx.defer_in(window, |this, window, cx| {
            this.name.update(cx, |input, cx| input.focus(window, cx))
        });
        cx.notify();
    }

    /// The folder follows the name, beside the repository's, until one is
    /// typed.
    fn follow_name(&mut self, cx: &mut Context<Self>) {
        let name = self.name.read(cx).text().trim().to_owned();
        let snapshot = self.app.read(cx).snapshot().cloned();
        if let (false, Some(snapshot)) = (self.folder_edited, snapshot) {
            let folder = format!("{}-{name}", repo_folder(&snapshot));
            let folder = if name.is_empty() {
                String::new()
            } else {
                short_path(&folder)
            };
            self.folder
                .update(cx, |input, cx| input.set_text(folder, cx));
        }
    }

    /// One mutation at a time; `then` follows a success, and a refusal
    /// stays where it was asked.
    fn run(
        &mut self,
        action: impl FnOnce(&dyn RepoBackend, &Path) -> Result<MutationOutcome, BackendError>
            + Send
            + 'static,
        then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        (self.busy, self.error) = (true, None);
        let task = self.app.update(cx, |model, cx| model.mutate(cx, action));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(_) => then(this, cx),
                    Err(error) => this.error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `jj workspace add`, then the new workspace in a tab of its own, at
    /// the folder jj recorded for it.
    fn create(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.app.read(cx).snapshot().cloned();
        let (Some(revision), Some(snapshot)) = (self.adding.clone(), snapshot) else {
            return;
        };
        let name = self.name.read(cx).text().trim().to_owned();
        let folder = folder_path(self.folder.read(cx).text().trim(), repo_folder(&snapshot));
        let (repo, added) = (snapshot.repo_path.clone(), name.clone());
        self.run(
            move |backend, path| backend.add_workspace(path, &name, &folder, revision.as_deref()),
            move |this, cx| {
                this.adding = None;
                this.app.update(cx, |model, cx| {
                    let snapshot = model.host.snapshot_for(&repo);
                    let workspaces = snapshot.iter().flat_map(|s| s.workspaces.iter());
                    if let Some(folder) = workspaces
                        .filter(|w| w.name == added)
                        .find_map(|w| w.path.as_deref())
                    {
                        model.open_workspace(folder, cx);
                    }
                });
            },
            cx,
        );
    }

    fn forget(&mut self, cx: &mut Context<Self>) {
        if let Some(name) = self.forgetting.clone() {
            self.run(
                move |backend, path| backend.forget_workspace(path, &name),
                |this, _| this.forgetting = None,
                cx,
            );
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.adding.take().is_some() || self.forgetting.take().is_some() {
            self.error = None;
            window.focus(&self.focus, cx);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    /// Cancel, and the button that goes, after the confirm hint and any
    /// refusal: the tray's and the confirm's closing row.
    fn actions(&self, hint: &str, go: &'static str, cx: &mut Context<Self>) -> Div {
        let cancel = btn("workspace-cancel", "Cancel")
            .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx)));
        let go = btn("workspace-go", go).disabled(self.busy);
        let go = match self.adding {
            Some(_) => go
                .primary()
                .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
            None => go
                .danger_solid()
                .on_click(cx.listener(|this, _, _, cx| this.forget(cx))),
        };
        plan_actions(hint.to_owned(), self.error.as_deref(), [cancel, go], cx)
    }

    /// The New Workspace tray: where it starts, its name and its folder.
    fn render_tray(
        &self,
        snapshot: &RepoSnapshot,
        revision: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let start = match revision {
            Some(id) => {
                let title = match find_node(snapshot, id).map(|n| summary_of(&n.description)) {
                    Some("") => " ~~\u{201c}no description\u{201d}~~".to_owned(),
                    Some(title) => format!(" ~~\u{201c}{title}\u{201d}~~"),
                    None => String::new(),
                };
                format!("Its working copy starts on **{}**{title}.", short_id(id, 8))
            }
            None => "Its working copy starts where **revsets.workspace-add** says, as **jj \
                     workspace add** does: by default on the nearest immutable ancestor of **@**."
                .to_owned(),
        };
        let line = |label: &'static str, field: Div| {
            let label = div().w(px(52.)).flex_shrink_0().child(label);
            h_flex()
                .mt(px(8.))
                .gap(px(8.))
                .text_color(t.text3)
                .child(label)
                .child(field)
        };
        let name = field(&self.name, window, cx).w(px(NAME_W));
        let folder = field(&self.folder, window, cx).flex_1().max_w(px(520.));
        tray(cx)
            .id("workspace-tray")
            .role(Role::Dialog)
            .aria_label("New workspace")
            .child(div().text_color(t.text2).child(rich(&start, cx)))
            .child(line("Name", name.font_family(t.mono.clone())))
            .child(line("Folder", folder))
            .child(self.actions("\u{21b5} to create", "Create", cx))
    }

    /// Forget's confirm: what jj does, and what stays.
    fn render_confirm(&self, workspace: &WorkspaceSummary, cx: &mut Context<Self>) -> Div {
        let folder = workspace.path.as_deref();
        let stays = folder.map_or(String::new(), |folder| format!(": {}", short_path(folder)));
        let mut lines = vec![
            "jj stops tracking its working copy.".to_owned(),
            format!("Its folder stays on disk{stays}."),
        ];
        // A Git worktree marks its folder with a `.git` file.
        if folder.is_some_and(|folder| Path::new(folder).join(".git").is_file()) {
            lines.push("Its Git worktree is unlinked, as jj workspace forget does.".to_owned());
        }
        let title = format!("\u{201c}{}\u{201d}", workspace.name);
        let panel = plan_panel(cx)
            .id("workspace-confirm")
            .role(Role::AlertDialog)
            .aria_label("Confirm forget")
            .child(plan_title("Forget this workspace", title, cx))
            .child(consequences(lines, cx))
            .child(self.actions("\u{2318}\u{21b5} to confirm", "Forget", cx));
        div().px(px(PAGE_PAD)).py(px(8.)).child(panel)
    }

    /// The working copy's change, as the graph marks it; a click selects
    /// it in the workbench.
    fn render_change(
        &self,
        workspace: &WorkspaceSummary,
        snapshot: &RepoSnapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let cell = div().flex_1().min_w_0();
        let Some(id) = workspace.working_copy_node.as_deref() else {
            return cell
                .text_color(t.text3)
                .child("Not in this view")
                .into_any_element();
        };
        let short = short_id(id, 8);
        let (head, rest) = short.split_at(2.min(short.len()));
        let ink = line_of(snapshot, id, &t).unwrap_or(t.text2);
        let head = div()
            .font_weight(FontWeight::BOLD)
            .text_color(ink)
            .child(head.to_owned());
        let ids = h_flex().font_family(t.mono.clone()).text_size(px(TEXT_XS));
        let title = find_node(snapshot, id)
            .map(|node| summary_of(&node.description))
            .unwrap_or("Show in workbench")
            .to_owned();
        let (app, target) = (self.app.clone(), id.to_owned());
        h_flex()
            .id(SharedString::from(format!(
                "workspace-change-{}",
                workspace.name
            )))
            .flex_1()
            .min_w_0()
            .h_full()
            .gap(px(8.))
            .role(Role::Button)
            .aria_label(match title.is_empty() {
                true => format!("{short}, no description yet"),
                false => format!("{short} {title}"),
            })
            .aria_description("Show in the workbench")
            .tabbable(cx)
            .cursor_pointer()
            .tooltip(tooltip("Show in the workbench"))
            .on_click(move |_, _, cx| app.update(cx, |model, cx| model.reveal_change(target.clone(), cx)))
            .children(mark_for(snapshot, id, &t).map(|(kind, hue)| node_mark(kind, hue, 9.)))
            .child(ids.text_color(t.text3).child(head).child(rest.to_owned()))
            .child(match title.is_empty() {
                true => cell
                    .text_color(t.text3)
                    .italic()
                    .child(truncated("No description yet")),
                false => cell.text_color(t.text2).child(truncated(title)),
            })
            .into_any_element()
    }

    fn render_row(
        &self,
        workspace: &WorkspaceSummary,
        snapshot: &RepoSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let key = &workspace.name;
        let id = |part: &str| SharedString::from(format!("workspace-{part}-{key}"));
        // The open workspace's folder is its tab's when jj has no record.
        let folder = (workspace.path.clone())
            .or_else(|| workspace.is_current.then(|| snapshot.repo_path.clone()));
        let missing = folder.as_ref().is_some_and(|f| !Path::new(f).exists());
        // The folder's own name stays whole; the path to it gives way.
        let shown = folder
            .as_deref()
            .map_or("No folder on record".into(), short_path);
        let (parent, leaf) = shown.split_at(shown.rfind('/').unwrap_or(0));
        let parent = div()
            .min_w_0()
            .text_color(t.text3)
            .child(truncated(parent.to_owned()));
        let place = folder_cell()
            .id(id("folder"))
            .when_some(folder.clone(), |el, folder| el.tooltip(tooltip(folder)))
            .child(icon(IconName::Folder, 14., t.text3).mr(px(7.)))
            .child(parent)
            .child(
                div()
                    .max_w(gpui::relative(0.65))
                    .flex_shrink_0()
                    .mr(px(8.))
                    .text_color(t.text2)
                    .child(truncated(leaf.to_owned())),
            )
            .when(missing, |el| el.child(tag("missing", t.danger)));
        let name = div()
            .min_w_0()
            .font_family(t.mono.clone())
            .text_color(t.text1);
        let stale = workspace.is_stale
            || folder.as_ref().is_some_and(|path| {
                self.app
                    .read(cx)
                    .tabs
                    .iter()
                    .any(|tab| tab.path.as_ref() == Some(path) && tab.stale())
            });
        let name = name_cell()
            .id(id("name"))
            .gap(px(8.))
            .tooltip(tooltip(key.clone()))
            .child(name.child(truncated(key.clone())))
            .when(workspace.is_current, |el| {
                el.child(tag("current", t.working_copy))
            })
            .when(stale, |el| el.child(tag("stale", t.warn)));

        let focus_row = FocusRow::new(id("row"), window, cx);
        let confirming = self.forgetting.as_ref() == Some(key);
        let mut actions = h_flex().flex_shrink_0().gap(px(4.));
        if workspace.is_current && workspace.is_stale {
            // The open workspace's recovery, as the Conflicts page runs it.
            let update = |this: &mut Self, _: &_, _: &mut Window, cx: &mut Context<Self>| {
                this.app.update(cx, |model, cx| {
                    model.mutate_quiet(cx, |backend, path| backend.update_stale_workspace(path))
                })
            };
            actions = actions.child(
                btn("workspace-update", "Update")
                    .small()
                    .armed(true)
                    .tooltip("Record on-disk edits, then catch up (jj workspace update-stale)")
                    .on_click(cx.listener(update)),
            );
        } else if !workspace.is_current {
            let open = btn(id("open"), "Open")
                .small()
                .tooltip(if missing || folder.is_none() {
                    "The workspace folder is unavailable"
                } else {
                    "Open the workspace in a tab"
                })
                .disabled(missing || folder.is_none());
            let open = open.on_click(cx.listener(move |this, _, _, cx| {
                if let Some(folder) = &folder {
                    this.app
                        .update(cx, |model, cx| model.open_workspace(folder, cx));
                }
            }));
            let forget = key.clone();
            let ask = cx.listener(move |this, _, window, cx| {
                let shut = this.forgetting.as_ref() == Some(&forget);
                (this.forgetting, this.adding, this.error) =
                    ((!shut).then(|| forget.clone()), None, None);
                // ⌘↵ confirms from anywhere on the page.
                window.focus(&this.focus, cx);
                cx.notify();
            });
            let selector = format!("workspace-forget-{key}");
            let forget = btn(id("forget"), "Forget…")
                .small()
                .danger()
                .disabled(self.busy);
            let forget = forget.armed(confirming).expanded(confirming).on_click(ask);
            // Keep Open visible. Reveal Forget on hover, keyboard focus
            // or while confirming, without shifting the other columns.
            let show = confirming || focus_row.holds_focus(window, cx);
            actions = actions
                .child(
                    div()
                        .debug_selector(move || selector)
                        .when(!show, |el| {
                            el.opacity(0.).group_hover(id("group"), |el| el.opacity(1.))
                        })
                        .child(forget),
                )
                .child(open);
        }
        let change = self.render_change(workspace, snapshot, cx);
        let row = columns()
            .id(id("row"))
            .role(Role::Group)
            .aria_label(key.clone())
            .group(id("group"))
            .h(px(ROW_H + 12.))
            .text_size(px(TEXT_S))
            .border_b_1()
            .border_color(t.border2)
            .hover(|el| el.bg(t.bg_hover))
            .child(name)
            .child(place)
            .child(change)
            .child(actions);
        focus_row
            .row(row, &self.scroll, window, cx)
            .into_any_element()
    }
}

impl Render for WorkspacesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let Some(snapshot) = self.app.read(cx).snapshot().cloned() else {
            return div().into_any_element();
        };
        let (adding, count) = (self.adding.is_some(), snapshot.workspaces.len());
        let new = btn("workspace-new", "New workspace…")
            .icon(IconName::Plus)
            .armed(adding)
            .expanded(adding)
            .on_click(cx.listener(move |this, _, window, cx| match adding {
                true => this.dismiss(window, cx),
                false => this.open_tray(None, window, cx),
            }));
        let mark = (Section::Workspaces.glyph(), Section::Workspaces.hue(&t));
        let bar = page_bar_marked(Some(mark), "Workspaces", Some(count.to_string()), cx)
            .child(div().flex_1())
            .child(btn("workspace-overview", "Overview").on_click(
                cx.listener(|this, _, _, cx| this.app.update(cx, |m, cx| m.show_overview(cx))),
            ))
            .when(!snapshot.git_remotes.is_empty(), |bar| {
                bar.child(
                    btn("workspace-request", "From PR or MR…").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.app
                                .update(cx, |m, cx| m.show_request(String::new(), cx))
                        },
                    )),
                )
            })
            .child(div().debug_selector(|| "workspace-new".into()).child(new));
        let mut page = v_flex().size_full().child(bar);
        if let Some(revision) = self.adding.clone() {
            page = page.child(self.render_tray(&snapshot, revision.as_deref(), window, cx));
        }
        page = page.child(
            columns()
                .h(px(ROW_H))
                .flex_shrink_0()
                .text_size(px(TEXT_S))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text2)
                .bg(t.recess)
                .border_b_1()
                .border_color(t.border2)
                .child(name_cell().child("Workspace"))
                .child(folder_cell().child("Folder"))
                .child("Working copy"),
        );
        // Block flow: see the Operations page's column.
        let mut column = div().w_full().pb(px(32.));
        for workspace in &snapshot.workspaces {
            column = column.child(self.render_row(workspace, &snapshot, window, cx));
            if self.forgetting.as_ref() == Some(&workspace.name) {
                column = column.child(self.render_confirm(workspace, cx));
            }
        }
        let scroller = div()
            .id("workspaces-scroll")
            .size_full()
            .scroll_y()
            .track_scroll(&self.scroll)
            .child(column);
        let body = div().relative().flex_1().min_h_0().child(scroller);
        div()
            .id("workspaces")
            .key_context(match self.forgetting {
                Some(_) => "Workspaces PlanPanel",
                None => "Workspaces",
            })
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &ConfirmPlan, _, cx| this.forget(cx)))
            .child(page.child(body.child(scrollbar("workspaces-scrollbar", &self.scroll))))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {

    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

    use crate::app::{AppModel, Section};
    use crate::shell::Shell;

    #[test]
    fn suggested_workspace_round_trips_under_the_home_folder() {
        let Some(home) = std::env::home_dir() else {
            return;
        };
        let repo = home.join("my projects").join("repo");
        let folder = repo.with_file_name("repo-agent");
        let shown = super::short_path(folder.to_str().unwrap());
        assert_eq!(super::folder_path(&shown, repo.to_str().unwrap()), folder);
        assert_eq!(
            super::folder_path("~/my projects/repo-agent", repo.to_str().unwrap()),
            folder
        );
    }

    /// The mock repository in a window, opened through the host so that
    /// the pages show what the backend serves, on `section`.
    fn page(
        name: &str,
        section: Section,
        cx: &mut TestAppContext,
    ) -> (
        crate::testing::Scratch,
        Entity<AppModel>,
        String,
        VisualTestContext,
    ) {
        let dir = crate::testing::scratch(name);
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        model.update(cx, |model, cx| model.open_repo_at(repo.clone(), cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        model.update(cx, |model, cx| model.go_to_section(section, cx));
        let cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        (dir, model, repo, cx)
    }

    /// Typed into the tray: the name, and Return to create.
    fn create(name: &str, cx: &mut VisualTestContext) {
        cx.simulate_input(name);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    }

    /// The new workspace's folder is beside the repository's, recorded
    /// for it, and on screen in a tab of its own.
    fn opened_beside(model: &Entity<AppModel>, repo: &str, cx: &VisualTestContext) {
        let folder = format!("{repo}-agent");
        model.read_with(cx, |model, _| {
            let listed = model.host.snapshot_for(repo).unwrap().workspaces.clone();
            assert!(
                listed
                    .iter()
                    .any(|w| w.name == "agent" && w.path.as_ref() == Some(&folder)),
                "expected {folder}, listed {listed:?}"
            );
            assert_eq!(
                model.repo_path(),
                Some(folder.clone()),
                "its tab is on screen"
            );
            assert_eq!(model.tabs.len(), 2);
        });
    }

    #[gpui::test]
    fn new_workspace_adds_one_beside_the_repo_and_opens_it_in_a_tab(cx: &mut TestAppContext) {
        let (_dir, model, repo, mut cx) = page("workspace-add", Section::Workspaces, cx);
        let at = cx
            .debug_bounds("workspace-new")
            .expect("on screen")
            .center();
        cx.simulate_click(at, Modifiers::none());
        create("agent", &mut cx);
        opened_beside(&model, &repo, &cx);
    }

    /// From another section the palette navigates here, and the tray opens
    /// on the page that stays: closing the palette builds the page once
    /// before the navigation builds it again.
    #[gpui::test]
    fn the_palette_opens_new_workspace_from_another_section(cx: &mut TestAppContext) {
        let (_dir, model, repo, mut cx) = page("workspace-palette", Section::Workbench, cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_input("new workspace");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        create("agent", &mut cx);
        opened_beside(&model, &repo, &cx);
    }

    #[gpui::test]
    fn graph_and_palette_share_a_sibling_tab(cx: &mut TestAppContext) {
        let (_dir, model, repo, mut cx) = page("workspace-switch", Section::Workbench, cx);
        std::fs::create_dir_all(format!("{repo}-review/.jj")).unwrap();
        let badge = cx.debug_bounds("workspace-review").unwrap().center();
        cx.simulate_click(badge, Modifiers::none());
        cx.run_until_parked();
        let review = format!("{repo}-review");
        assert_eq!(
            model.read_with(&cx, |m, _| m.repo_path()),
            Some(review.clone())
        );
        model.update(&mut cx, |m, cx| m.open_repo_at(repo, cx));
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_input("review@");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        model.read_with(&cx, |m, _| {
            assert_eq!(m.repo_path(), Some(review));
            assert_eq!(m.tabs.len(), 2);
        });
    }

    #[gpui::test]
    fn forget_takes_a_workspace_off_the_list(cx: &mut TestAppContext) {
        let (_dir, model, _, mut cx) = page("workspace-forget", Section::Workspaces, cx);
        let at = cx
            .debug_bounds("workspace-forget-review")
            .expect("on screen")
            .center();
        cx.simulate_click(at, Modifiers::none());
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();

        let names: Vec<String> = model.read_with(&cx, |model, _| {
            let snapshot = model.snapshot().unwrap();
            snapshot.workspaces.iter().map(|w| w.name.clone()).collect()
        });
        assert_eq!(names, ["default"]);
    }
}
