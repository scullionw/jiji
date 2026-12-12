//! What the tests of the header's trays share: the mock repository in a
//! window, and the few things every one of them reads back.

use std::path::Path;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use jiji_core::snapshot::RepoSnapshot;

use super::Tray;
use crate::app::{AppModel, UiIntent};
use crate::shell::Shell;
use crate::testing::Scratch;
use crate::views::workbench::WorkbenchView;

pub(in crate::views::workbench) type Planted = (Scratch, Entity<AppModel>, WindowHandle<Shell>);

/// The mock repository in a window, as `edit` leaves its snapshot, with
/// `selected` selected.
pub(in crate::views::workbench) fn planted(
    name: &str,
    selected: &str,
    edit: impl FnOnce(&mut RepoSnapshot),
    cx: &mut TestAppContext,
) -> Planted {
    let dir = crate::testing::scratch(name);
    let (model, repo) = crate::testing::install_mock(&dir, cx);
    let mut snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
    edit(&mut snapshot);
    show(dir, model, snapshot, selected, cx)
}

/// The mock repository as a fetch left it, in a window: trunk has moved
/// on past every stack (`MOCK_TRUNK_AHEAD`), the local `main` is still on
/// `uvkmrtpz`, and a teammate's commit is on `diff-model@origin`.
///
/// Opened through the host, as the app opens a repository, and not
/// planted: the backend serves the same repository the window shows, and
/// a mutation's snapshot is on its tab before the selection follows it.
pub(in crate::views::workbench) fn planted_behind(
    name: &str,
    selected: &str,
    cx: &mut TestAppContext,
) -> Planted {
    let dir = crate::testing::scratch(name);
    let (model, repo) = crate::testing::install_mock_behind(&dir, cx);
    model.update(cx, |model, cx| model.open_repo_at(repo, cx));
    cx.run_until_parked();
    select(dir, model, selected, cx)
}

fn show(
    dir: Scratch,
    model: Entity<AppModel>,
    snapshot: RepoSnapshot,
    selected: &str,
    cx: &mut TestAppContext,
) -> Planted {
    model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
    select(dir, model, selected, cx)
}

fn select(
    dir: Scratch,
    model: Entity<AppModel>,
    selected: &str,
    cx: &mut TestAppContext,
) -> Planted {
    let window = cx.add_window(Shell::new);
    cx.run_until_parked();
    model.update(cx, |model, cx| {
        model.select_node(Some(selected.into()), cx)
    });
    cx.run_until_parked();
    (dir, model, window)
}

pub(in crate::views::workbench) fn workbench(
    window: WindowHandle<Shell>,
    cx: &mut TestAppContext,
) -> Entity<WorkbenchView> {
    window
        .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
        .unwrap()
        .expect("the workbench is on screen")
}

pub(in crate::views::workbench) fn send(
    model: &Entity<AppModel>,
    intent: UiIntent,
    cx: &mut TestAppContext,
) {
    model.update(cx, |model, cx| model.send_intent(intent, cx));
    cx.run_until_parked();
}

/// The current row, the marks, and which tray is open.
pub(in crate::views::workbench) fn picks(
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) -> (Option<String>, Vec<String>, Tray) {
    view.read_with(cx, |view, _| {
        let header = &view.header;
        (
            header.dest.clone(),
            header.parents.clone(),
            header.tray.clone(),
        )
    })
}

pub(in crate::views::workbench) fn current(
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) -> Option<String> {
    picks(view, cx).0
}

/// What the last mutation said it did, if one ran.
pub(in crate::views::workbench) fn done(
    model: &Entity<AppModel>,
    cx: &mut TestAppContext,
) -> Option<String> {
    model.read_with(cx, |model, _| {
        model
            .ui()
            .last_mutation
            .as_ref()
            .map(|crumb| crumb.outcome.summary.clone())
    })
}

/// Replace what the focused field holds with `text`, as typing does.
pub(in crate::views::workbench) fn retype(
    window: WindowHandle<Shell>,
    text: &str,
    cx: &mut TestAppContext,
) {
    cx.simulate_keystrokes(window.into(), "cmd-a backspace");
    cx.simulate_input(window.into(), text);
    cx.run_until_parked();
}

/// Scroll the open tray's list to its last rows, as a wheel would.
pub(in crate::views::workbench) fn scroll_list_to_end(
    view: &Entity<WorkbenchView>,
    cx: &mut VisualTestContext,
) {
    view.update(cx, |view, cx| {
        let last = view.visible_dests(cx).len().saturating_sub(1);
        view.header
            .dest_scroll
            .scroll_to_item(last, gpui::ScrollStrategy::Bottom);
        cx.notify();
    });
    cx.run_until_parked();
}

/// Click the list's row for `id`, with ⌘ held when `command`.
pub(in crate::views::workbench) fn click_row(id: &str, command: bool, cx: &mut VisualTestContext) {
    let selector: &'static str = Box::leak(format!("dest-row-{id}").into_boxed_str());
    let at = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("row {id} is on screen"))
        .center();
    let modifiers = Modifiers {
        platform: command,
        ..Modifiers::default()
    };
    cx.simulate_click(at, modifiers);
    cx.run_until_parked();
}
