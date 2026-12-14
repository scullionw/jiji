//! The section views and the overlays above them.

pub mod archive;
pub mod bisect;
mod bookmarks;
pub mod checkout;
pub mod command;
mod conflicts;
pub mod description;
mod dialog;
pub mod feedback;
pub mod formatters;
pub mod gerrit;
pub mod menu;
pub mod operations;
pub mod overview;
pub mod palette;
pub mod publish;
pub mod remote;
pub mod request;
pub mod search;
pub mod shortcuts;
pub mod tags;
pub mod walkthrough;
mod welcome;
pub mod workbench;
mod workspaces;

use gpui::{actions, prelude::*, AnyView, App, FocusHandle, Focusable, KeyBinding, Window};

use crate::app::Section;

actions!(views, [ConfirmPlan]);

/// Keys every section's plan panels share.
pub fn bind_keys(cx: &mut App) {
    dialog::bind_keys(cx);
    use crate::shortcuts::NativeBindings as _;
    cx.bind_shortcuts([KeyBinding::new("cmd-enter", ConfirmPlan, Some("PlanPanel"))]);
}

/// Build the view for a section; `None` is the welcome screen (no repo on
/// this tab yet). Views are rebuilt on every tab or section change, so no
/// view-local state leaks from one repo's view into another's.
pub fn build(
    section: Option<Section>,
    window: &mut Window,
    cx: &mut App,
) -> (AnyView, Option<FocusHandle>) {
    match section {
        None => (
            cx.new(|cx| welcome::WelcomeView::new(window, cx)).into(),
            None,
        ),
        Some(Section::Workbench) => {
            let view = cx.new(|cx| workbench::WorkbenchView::new(window, cx));
            let focus = view.read(cx).initial_focus(cx);
            (view.into(), Some(focus))
        }
        Some(Section::Conflicts) => {
            let view = cx.new(|cx| conflicts::ConflictsView::new(window, cx));
            let focus = view.focus_handle(cx);
            (view.into(), Some(focus))
        }
        Some(Section::Publish) => {
            let view = cx.new(|cx| publish::PublishView::new(window, cx));
            let focus = view.focus_handle(cx);
            (view.into(), Some(focus))
        }
        Some(Section::Bookmarks) => {
            let view = cx.new(|cx| bookmarks::BookmarksView::new(window, cx));
            let focus = view.focus_handle(cx);
            (view.into(), Some(focus))
        }
        Some(Section::Operations) => {
            let view = cx.new(|cx| operations::OperationsView::new(window, cx));
            let focus = view.focus_handle(cx);
            (view.into(), Some(focus))
        }
        Some(Section::Workspaces) => {
            let view = cx.new(|cx| workspaces::WorkspacesView::new(window, cx));
            let focus = view.focus_handle(cx);
            (view.into(), Some(focus))
        }
    }
}
