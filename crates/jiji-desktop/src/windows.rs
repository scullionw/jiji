//! Native windows each own their tabs, history lens, jobs and selection.
//! A single GPUI application handles the Dock, open events and local IPC.
use gpui::{point, prelude::*, px, App, TitlebarOptions, WindowOptions};
use crate::app::{self, AppModel};
use crate::shell::{placement, Shell};
use crate::store::{RecentRepo, Store, WindowState};

pub fn options(saved: Option<WindowState>, focus: bool, headless: bool, cx: &App) -> WindowOptions {
    let placed = placement::restore(
        saved.as_ref().filter(|_| !headless),
        &placement::screens(cx),
    );
    WindowOptions {
        #[cfg(target_os = "linux")]
        app_id: Some(jiji_forge::prefs::APP_ID.to_owned()),
        window_bounds: Some(placed.bounds),
        display_id: placed.display,
        window_min_size: Some(placement::MIN_SIZE),
        titlebar: Some(TitlebarOptions {
            title: Some("Jiji".into()),
            appears_transparent: cfg!(target_os = "macos"),
            // Center the traffic lights on the tab band.
            traffic_light_position: cfg!(target_os = "macos").then(|| point(px(14.), px(14.))),
        }),
        focus: focus && !headless,
        show: !headless,
        ..Default::default()
    }
}

pub fn open(path: Option<String>, cx: &mut App) {
    let origin = app::focused(cx);
    let current = origin.read(cx);
    let store = current.store.new_window();
    let prior = current.store.window();
    let owner = current.window;
    let mut frame = owner
        .and_then(|w| {
            w.update(cx, |_, w, cx| {
                placement::settle(prior.as_ref(), placement::seen(w, cx))
            })
            .ok()
        })
        .or(prior);
    if let Some(frame) = &mut frame {
        frame.x += 24.;
        frame.y += 24.;
        frame.fullscreen = false;
        frame.zoomed = false;
    }
    launch(store, frame, path, true, cx);
}

pub fn restore(store: Store, cx: &mut App) {
    let bounds = store.window();
    launch(store, bounds, None, false, cx);
}

fn launch(
    store: Store,
    frame: Option<WindowState>,
    path: Option<String>,
    focus: bool,
    cx: &mut App,
) {
    let headless = std::env::var("JIJI_HEADLESS").as_deref() == Ok("1");
    let options = options(frame, focus, headless, cx);
    let font = app::focused(cx).read(cx).mono_font.clone();
    let opening = cx.open_window(options, move |window, cx| {
        let host = crate::host::Host::new(store.dir().to_owned());
        let model = AppModel::build_over(host, store, font, false, cx);
        if let Some(path) = path {
            model.update(cx, |m, cx| m.open_repo_at(path, cx));
        }
        cx.new(|cx| Shell::for_model(model, window, cx))
    });
    cx.spawn(async move |cx| match opening.await {
        Ok(window) => cx.update(|cx| {
            if headless {
                crate::headless::pump_frames(window.into(), cx);
            } else if focus {
                cx.activate(true);
            }
        }),
        Err(error) => cx.update(|cx| {
            app::focused(cx).update(cx, |m, cx| {
                m.set_error(format!("Could not open a new window. {error}"), cx)
            });
        }),
    })
    .detach();
}

#[cfg(target_os = "macos")]
mod dock {
    use super::*;
    use gpui::{Action, MenuItem};
    use crate::shell::{NewWindow, OpenRepo};

    #[derive(Clone, PartialEq, Action)]
    #[action(namespace = jiji, no_json)]
    struct Recent(String);

    gpui::actions!(dock, [RepositoryList]);

    pub(super) fn register(cx: &mut App) {
        cx.on_action(|item: &Recent, cx| {
            let path = &item.0;
            let front = app::focused(cx);
            if !front.read(cx).recent_repos.iter().any(|r| r.path == *path) {
                return;
            }
            let chosen = std::iter::once(front.clone())
                .chain(app::all(cx))
                .find(|m| {
                    m.read(cx)
                        .tabs
                        .iter()
                        .any(|t| t.path.as_ref() == Some(path))
                })
                .unwrap_or(front);
            let target = chosen.read(cx).window;
            chosen.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
            if let Some(window) = target {
                let _ = window.update(cx, |_, w, _| w.activate_window());
            }
            cx.activate(true);
        });
        cx.on_action(|_: &RepositoryList, cx| {
            app::focused(cx).update(cx, |m, cx| {
                if m.repo_path().is_some() {
                    m.new_tab(cx);
                }
                m.close_overlay(cx);
            });
            cx.activate(true);
        });
    }

    pub(super) fn items(recent: &[RecentRepo]) -> Vec<MenuItem> {
        let mut entries = vec![
            MenuItem::action("New Window", NewWindow),
            MenuItem::action("Open Repository…", OpenRepo),
            MenuItem::action("Repository List…", RepositoryList),
        ];
        let repos: Vec<_> = recent
            .iter()
            .filter(|r| !jiji_core::remote::is_remote(&r.path))
            .collect();
        let labels = app::tab_titles(
            &repos
                .iter()
                .enumerate()
                .map(|(i, r)| (i as u64, Some(r.name.as_str()), Some(r.path.as_str())))
                .collect::<Vec<_>>(),
        );
        let mut group = None;
        for (repo, (_, tab)) in repos.into_iter().zip(labels) {
            if group != Some(repo.pinned) {
                entries.push(MenuItem::separator());
                group = Some(repo.pinned);
            }
            let star = if repo.pinned { "★  " } else { "" };
            let suffix = tab.hint.map(|h| format!("   ·   {h}")).unwrap_or_default();
            let name = format!("{star}{}{suffix}", tab.label).replace(char::is_control, " ");
            entries.push(MenuItem::action(name, Recent(repo.path.clone())));
        }
        entries
    }

    #[test]
    fn dock_distinguishes_siblings_and_keeps_ssh_endpoints_out() {
        let repo = |path: &str, pinned| RecentRepo {
            path: path.into(),
            name: "repo".into(),
            pinned,
            last_opened_at: 1,
            project: None,
        };
        let entries = items(&[
            repo("/dev/a/repo", true),
            repo("/dev/b/repo", false),
            repo("ssh://demo/repo", false),
        ]);
        let labels = entries
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name.as_ref()),
                _ => None,
            })
            .collect::<Vec<&str>>();
        assert_eq!(
            &labels[..3],
            ["New Window", "Open Repository…", "Repository List…"]
        );
        assert_eq!(&labels[3..], ["★  repo   ·   a", "repo   ·   b"]);
    }
}

pub fn register(_cx: &mut App) {
    #[cfg(target_os = "macos")]
    dock::register(_cx);
}

pub fn sync_dock(_recent: &[RecentRepo], _cx: &App) {
    #[cfg(target_os = "macos")]
    _cx.set_dock_menu(dock::items(_recent));
}
