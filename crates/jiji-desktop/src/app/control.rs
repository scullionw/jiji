//! Optional local navigation. Consume requests on the application thread
//! and route them through the same model as palette and overview actions.
use super::*;
use crate::{logic::inspect::find_node, shell::Shell, views::workbench::WorkbenchView};
use gpui::{AnyWindowHandle, AsyncApp};
use jiji_core::control::{Action, Call, Listener, Reply};
use serde_json::json;
use std::time::{Duration, Instant};

const ALLOW: &str = "desktop.navigation";

impl AppModel {
    pub fn navigation_enabled(cx: &App) -> bool {
        cx.try_global::<AppGlobal>()
            .is_some_and(|global| global.navigation.is_some())
    }

    pub fn toggle_navigation(&mut self, cx: &mut Context<Self>) {
        let enable = !Self::navigation_enabled(cx);
        self.store.set_pref(ALLOW, &enable);
        if enable {
            self.start_navigation(cx);
        } else {
            cx.global_mut::<AppGlobal>().navigation = None;
        }
        cx.notify();
    }

    pub fn start_navigation(&mut self, cx: &mut Context<Self>) {
        if Self::navigation_enabled(cx)
            || (!self.store.flag(ALLOW) && std::env::var("JIJI_CONTROL").as_deref() != Ok("1"))
        {
            return;
        }
        let dir = self.store.dir().to_owned();
        let (tx, mut requests) = futures::channel::mpsc::unbounded();
        let startup = cx.background_spawn(async move {
            Listener::start(&dir, move |message| {
                let _ = tx.unbounded_send(message);
            })
        });
        let task = cx.spawn(async move |_, cx| {
            let _listener = match startup.await {
                Ok(listener) => listener,
                Err(e) => {
                    cx.update(|cx| {
                        cx.global_mut::<AppGlobal>().navigation = None;
                        focused(cx).update(cx, |m, cx| {
                            m.set_error(format!("Could not enable desktop navigation. {e}"), cx)
                        });
                    });
                    return;
                }
            };
            while let Some(call) = requests.next().await {
                // Choose once per command. Background work must never
                // migrate to the window that happened to gain focus.
                let target = cx.update(|cx| focused(cx).read(cx).window);
                let reply = match target {
                    Some(window) => handle(window, &call, cx).await,
                    None => Err("No workbench window is open.".to_owned()),
                };
                let _ = call.reply.send(reply);
            }
        });
        cx.global_mut::<AppGlobal>().navigation = Some(task);
    }
}

fn selection(window: AnyWindowHandle, path: &str, cx: &mut AsyncApp) -> Reply {
    cx.update_window(window, |root, window, cx| {
        let model = app(window, cx);
        let model = model.read(cx);
        if model.repo_path().as_deref() != Some(path) {
            // Never return a different tab's path, change or selection.
            let open = model
                .tabs
                .iter()
                .any(|tab| tab.path.as_deref() == Some(path));
            return json!({ "active": false, "open": open });
        }
        let Some(snapshot) = model.snapshot() else {
            return json!({ "active": true, "loading": true });
        };
        let node = model
            .ui()
            .selected_node
            .as_deref()
            .and_then(|id| find_node(snapshot, id));
        let file = node.and_then(|node| {
            let shell = root.downcast::<Shell>().ok()?;
            let workbench = shell.read(cx).section::<WorkbenchView>()?;
            workbench.read(cx).visible_path(path, &node.id, cx)
        });
        let selection = node.map(|node| {
            json!({
                "revision": node.id,
                "change": node.change_id,
                "commit_prefix": node.commit_id,
                "file": file,
            })
        });
        json!({
            "active": true, "open": true,
            "workspace": path,
            "view": snapshot.view,
            "selection": selection,
            "range": model.ui().selected_range,
            "overview": model.overlay == Some(Overlay::Overview),
        })
    })
    .map_err(|_| "The window closed.".to_owned())
}

async fn handle(window: AnyWindowHandle, call: &Call, cx: &mut AsyncApp) -> Reply {
    let path = call
        .request
        .root
        .to_str()
        .ok_or("Workspace path must be UTF-8.")?;
    let action = &call.request.action;
    if matches!(action, Action::Selection) {
        return selection(window, path, cx);
    }
    if Instant::now() >= call.deadline {
        return Err("Request expired.".into());
    }
    let model = cx
        .update(|cx| windows::for_handle(window, cx))
        .ok_or("The window closed.")?;
    let owner = model.update(cx, |m, cx| {
        if m.overlay.is_some()
            && !(matches!(action, Action::Overview) && m.overlay == Some(Overlay::Overview))
        {
            return Err("Close the open desktop dialog before navigating.");
        }
        m.open_repo_at(path.to_owned(), cx);
        Ok(m.tab().id)
    })?;
    // Wait only while a request is live. A tab switch, cancellation or
    // close must not let a later task navigate somewhere else.
    let current = |cx: &AsyncApp| {
        model.read_with(cx, |m, cx| {
            m.window == Some(window)
                && m.tab().id == owner
                && AppModel::navigation_enabled(cx)
                && focused(cx) == model
        })
    };
    loop {
        if !current(cx) {
            return Err("The active tab changed.".into());
        }
        let ready = model.read_with(cx, |m, _| m.tab().opening.is_none());
        if ready {
            break;
        }
        if Instant::now() >= call.deadline {
            return Err("Timed out opening the workspace.".into());
        }
        cx.background_executor()
            .timer(Duration::from_millis(20))
            .await;
    }
    if !model.read_with(cx, |m, _| {
        m.repo_path().as_deref() == Some(path) && m.snapshot().is_some()
    }) {
        return Err("Could not open that workspace.".into());
    }
    if !std::env::var_os("JIJI_HEADLESS").is_some_and(|s| s == "1") {
        cx.update(|cx| cx.activate(true));
    }
    match action {
        Action::Open => model.update(cx, |m, cx| m.go_to_section(Section::Workbench, cx)),
        Action::Selection => unreachable!(),
        Action::Overview => model.update(cx, |m, cx| m.show_overview(cx)),
        Action::Revset { expression } => {
            let task = model.update(cx, |m, cx| {
                m.go_to_section(Section::Workbench, cx);
                m.set_snapshot_view(
                    SnapshotView::Custom {
                        revset: expression.clone(),
                    },
                    false,
                    cx,
                )
            });
            task.await.map_err(|e| e.message)?;
        }
        Action::Select { commit, path: file } => {
            model.update(cx, |m, cx| {
                m.open_target(path, commit.clone(), file.clone().map(UiIntent::File), cx);
            });
            loop {
                if !current(cx) {
                    return Err("The active tab changed.".into());
                }
                let selected = model.read_with(cx, |m, _| {
                    m.snapshot()
                        .and_then(|s| {
                            m.ui()
                                .selected_node
                                .as_deref()
                                .and_then(|id| find_node(s, id))
                        })
                        .is_some_and(|n| commit.starts_with(&n.commit_id))
                });
                if selected {
                    break;
                }
                if Instant::now() >= call.deadline {
                    return Err("That commit did not appear in the graph.".into());
                }
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
            }
        }
    }
    if !current(cx) {
        return Err("The active tab changed.".into());
    }
    let mut response = selection(window, path, cx)?;
    if let Action::Select {
        path: Some(file), ..
    } = action
    {
        // The file might still be paging, or share its viewport with
        // other files. Distinguish the jump from the visible reading line.
        response["requested_file"] = json!(file);
    }
    Ok(response)
}
