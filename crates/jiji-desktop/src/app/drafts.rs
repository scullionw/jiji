//! File drafts stay in memory. Ask before losing them and bind a discard
//! to the actual edits shown in the prompt, even across several windows.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{AnyWindowHandle, App, Global, PromptButton, PromptLevel, Window};

use super::{windows, AppGlobal};

pub(super) type Files = HashMap<(String, String), (jiji_core::inspect::FileKey, Arc<str>)>;

#[derive(Clone, Copy)]
enum Scope {
    Tab(AnyWindowHandle, u64),
    Window(AnyWindowHandle),
    All,
}

#[derive(PartialEq)]
struct Tab {
    window: AnyWindowHandle,
    id: u64,
    files: Files,
}

#[derive(PartialEq)]
pub(super) struct Edits(Vec<Tab>);

#[derive(Default)]
struct Prompting(bool);

impl Global for Prompting {}

impl Scope {
    fn capture(self, cx: &App) -> Edits {
        let mut edits = Vec::new();
        if cx.has_global::<AppGlobal>() {
            for model in windows::all(cx) {
                let model = model.read(cx);
                let Some(window) = model.window else { continue };
                for tab in &model.tabs {
                    let included = match self {
                        Self::Tab(handle, id) => handle == window && id == tab.id,
                        Self::Window(handle) => handle == window,
                        Self::All => true,
                    };
                    if included && !tab.ui.file_drafts.is_empty() {
                        edits.push(Tab {
                            window,
                            id: tab.id,
                            files: tab.ui.file_drafts.clone(),
                        });
                    }
                }
            }
        }
        Edits(edits)
    }

    fn confirm(
        self,
        label: &'static str,
        cx: &mut App,
        proceed: impl FnOnce(Edits, &mut App) + 'static,
    ) {
        // Close can originate inside the very window or model we need.
        // Finish dispatch before borrowing either again.
        cx.defer(move |cx| {
            let edits = self.capture(cx);
            let Some(first) = edits.0.first() else {
                proceed(edits, cx);
                return;
            };
            if cx.default_global::<Prompting>().0 {
                return;
            }
            let (title, message) = edits.prompt_text();
            let host = match self {
                Self::All => cx.active_window().unwrap_or(first.window),
                _ => first.window,
            };
            let Ok(answer) = host.update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Warning,
                    &title,
                    Some(&message),
                    &[
                        PromptButton::cancel("Cancel"),
                        PromptButton::new("Show Draft"),
                        PromptButton::new(label),
                    ],
                    cx,
                )
            }) else {
                return;
            };
            cx.global_mut::<Prompting>().0 = true;
            cx.spawn(async move |cx| {
                let answer = answer.await;
                cx.update(|cx| {
                    cx.global_mut::<Prompting>().0 = false;
                    match answer {
                        Ok(1) => self.capture(cx).show_first(cx),
                        Ok(2) if self.capture(cx) == edits => proceed(edits, cx),
                        // Another window edited a draft while this sheet
                        // was open. No previous answer can discard it.
                        Ok(2) => self.confirm(label, cx, proceed),
                        _ => {}
                    }
                });
            })
            .detach();
        });
    }
}

impl Edits {
    fn prompt_text(&self) -> (String, String) {
        let count = self.0.iter().map(|t| t.files.len()).sum::<usize>();
        let title = if count == 1 {
            "Discard an unsaved file edit?".to_owned()
        } else {
            format!("Discard {count} unsaved file edits?")
        };
        let mut paths = self
            .0
            .iter()
            .flat_map(|t| t.files.values())
            .map(|(key, _)| key.path.as_str())
            .collect::<Vec<_>>();
        paths.sort_unstable();
        let mut message =
            "These edits exist only in Jiji. Changes already saved to disk are unaffected."
                .to_owned();
        for path in paths.iter().take(4) {
            message.push('\n');
            message.extend(path.chars().filter(|c| !c.is_control()).take(160));
        }
        if count > 4 {
            message.push_str(&format!("\n… and {} more", count - 4));
        }
        (title, message)
    }

    fn show_first(&self, cx: &mut App) {
        let Some(tab) = self.0.first() else { return };
        let Some((change, path)) = tab.files.keys().min_by_key(|(change, path)| (path, change))
        else {
            return;
        };
        let Some(model) = windows::for_handle(tab.window, cx) else {
            return;
        };
        model.update(cx, |model, cx| {
            model.activate_tab(tab.id, cx);
            model.close_overlay(cx);
            if model
                .snapshot()
                .is_some_and(|s| s.nodes.iter().any(|n| n.id == *change))
            {
                model.select_node(Some(change.clone()), cx);
            }
            model.inspect_file(change.clone(), path.clone(), cx);
        });
        let _ = tab
            .window
            .update(cx, |_, window, _| window.activate_window());
    }

    fn quit(self, cx: &mut App) {
        #[cfg(target_os = "macos")]
        {
            // AppKit will check again on the next turn of the event loop.
            cx.default_global::<ApprovedQuit>().0 = Some(self);
        }
        cx.quit();
    }

    /// An update can take long enough for the user to edit another file.
    pub(super) fn quit_after_install(self, cx: &mut App) {
        if Scope::All.capture(cx) == self {
            self.quit(cx);
        } else {
            request_quit(cx);
        }
    }
}

pub(super) fn close_tab(window: AnyWindowHandle, id: u64, cx: &mut App) {
    Scope::Tab(window, id).confirm("Discard and Close", cx, move |_, cx| {
        if let Some(model) = windows::for_handle(window, cx) {
            model.update(cx, |m, cx| m.close_tab_now(id, cx));
        }
    });
}

pub(crate) fn should_close(window: &mut Window, cx: &mut App) -> bool {
    let handle = window.window_handle();
    let scope = Scope::Window(handle);
    if scope.capture(cx).0.is_empty() {
        return true;
    }
    scope.confirm("Discard and Close", cx, move |_, cx| {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    });
    false
}

pub(crate) fn request_quit(cx: &mut App) {
    Scope::All.confirm("Discard and Quit", cx, Edits::quit);
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct ApprovedQuit(Option<Edits>);
#[cfg(target_os = "macos")]
impl Global for ApprovedQuit {}

/// AppKit can request termination directly from the Dock or during logout.
/// Never hold a GPUI borrow across the nested modal event loop.
#[cfg(target_os = "macos")]
pub(crate) fn system_quit(cx: &gpui::AsyncApp, ask: impl FnOnce(&str, &str) -> bool) -> bool {
    use std::ops::ControlFlow::{Break, Continue};
    let edits = match cx.update(|cx| {
        let edits = Scope::All.capture(cx);
        let approved = cx.default_global::<ApprovedQuit>().0.take();
        if edits.0.is_empty() || approved.as_ref() == Some(&edits) {
            return Break(true);
        }
        if cx.default_global::<Prompting>().0 {
            return Break(false);
        }
        cx.global_mut::<Prompting>().0 = true;
        Continue(edits)
    }) {
        Break(allow) => return allow,
        Continue(edits) => edits,
    };
    let (title, message) = edits.prompt_text();
    let discard = ask(&title, &message);
    cx.update(|cx| {
        cx.global_mut::<Prompting>().0 = false;
        discard && edits == Scope::All.capture(cx)
    })
}

pub(super) fn before_restart(cx: &mut App, proceed: impl FnOnce(Edits, &mut App) + 'static) {
    Scope::All.confirm("Discard and Restart", cx, proceed);
}

impl super::AppModel {
    pub(crate) fn finish_file_save(&mut self, tab: u64, id: &(String, String), saved: &Arc<str>) {
        // Another view may already have a newer draft, even after
        // closing and reopening the same checkout.
        if let Some(tab) = self.tab_by_id(tab) {
            if tab
                .ui
                .file_drafts
                .get(id)
                .is_some_and(|(_, current)| Arc::ptr_eq(saved, current))
            {
                tab.ui.file_drafts.remove(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppModel;
    use crate::shell::Shell;
    use crate::testing::{install_mock, press, scratch};
    use gpui::TestAppContext;

    fn edit(model: &mut AppModel, text: &str) -> (String, String) {
        let key: (String, String) = (
            model.ui().selected_node.clone().unwrap(),
            "notes.txt".into(),
        );
        let file = jiji_core::inspect::FileKey {
            commit_id: "123abc".into(),
            path: key.1.clone(),
        };
        model
            .tab_mut()
            .ui
            .file_drafts
            .insert(key.clone(), (file, Arc::from(text)));
        key
    }

    #[gpui::test]
    fn closing_a_tab_rechecks_its_drafts_and_can_show_them_from_another_tab(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("draft-confirm-tab");
        let (model, repo) = install_mock(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let (tab, key) = model.update(cx, |m, _| (m.tab().id, edit(m, "first")));
        press(window.into(), "cmd-w", cx);
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(model.read_with(cx, |m, _| m.tab().id), tab);
        model.update(cx, |m, cx| {
            m.new_tab(cx);
            m.close_tab(tab, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Show Draft");
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert_eq!(m.tab().id, tab);
            assert_eq!(m.ui().file_panel.as_ref(), Some(&key));
        });
        model.update(cx, |m, cx| m.close_tab(tab, cx));
        cx.run_until_parked();
        model.update(cx, |m, _| {
            let old = m.ui().file_drafts[&key].1.clone();
            edit(m, "newer");
            m.finish_file_save(tab, &key, &old);
            assert_eq!(&*m.ui().file_drafts[&key].1, "newer");
        });
        cx.simulate_prompt_answer("Discard and Close");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(model.read_with(cx, |m, _| m.tabs.len()), 2);
        cx.simulate_prompt_answer("Discard and Close");
        cx.run_until_parked();
        assert_eq!(model.read_with(cx, |m, _| m.tabs.len()), 1);
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn system_quit_honours_only_the_edits_that_were_confirmed(cx: &mut TestAppContext) {
        let dir = scratch("system-quit");
        let (model, repo) = install_mock(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        let _one = cx.add_window(Shell::new);
        cx.run_until_parked();
        let app = cx.to_async();
        assert!(system_quit(&app, |_, _| panic!("no edits")));
        model.update(cx, |m, _| edit(m, "mine"));
        assert!(!system_quit(&app, |_, message| {
            assert!(message.contains("notes.txt"));
            assert!(!system_quit(&app, |_, _| panic!("already asking")));
            false
        }));
        assert!(!system_quit(&app, |_, _| {
            model.update(cx, |m, _| edit(m, "new"));
            true
        }));
        assert!(system_quit(&app, |_, _| true));
        let approve = |cx: &mut App| {
            let edits = Scope::All.capture(cx);
            cx.default_global::<ApprovedQuit>().0 = Some(edits);
        };
        cx.update(approve);
        assert!(system_quit(&app, |_, _| panic!("already confirmed")));
        cx.update(approve);
        model.update(cx, |m, _| edit(m, "newer"));
        assert!(!system_quit(&app, |_, _| false));
    }

    #[gpui::test]
    fn closing_a_window_checks_only_that_window_but_quitting_checks_all(cx: &mut TestAppContext) {
        let dir = scratch("draft-confirm-windows");
        let (model, repo) = install_mock(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        let one = cx.add_window(Shell::new);
        let two = cx.add_window(|window, cx| {
            let store = model.read(cx).store.new_window();
            let host = crate::host::Host::with_backend(
                Box::new(jiji_core::MockBackend::default()),
                Box::new(crate::host::forge::Offline),
                store.dir().into(),
            );
            let other = AppModel::build_over(host, store, "Menlo".into(), false, cx);
            Shell::for_model(other, window, cx)
        });
        cx.run_until_parked();
        model.update(cx, |m, _| edit(m, "mine"));
        assert!(two.update(cx, |_, w, cx| should_close(w, cx)).unwrap());
        assert!(!one.update(cx, |_, w, cx| should_close(w, cx)).unwrap());
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        cx.update(request_quit);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(model.read_with(cx, |m, _| m.ui().file_drafts.len()), 1);
        press(one.into(), "cmd-shift-w", cx);
        cx.simulate_prompt_answer("Discard and Close");
        cx.run_until_parked();
        assert!(one.update(cx, |_, _, _| ()).is_err());
        assert!(two.update(cx, |_, _, _| ()).is_ok());
    }
}
