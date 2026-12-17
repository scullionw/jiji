//! Jiji: a jj-native desktop workbench, on GPUI.
//!
//! With arguments this binary is the `jiji` command line (the installed
//! launcher forwards to it); without, it is the app.

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod app;
mod appkit;
mod diagnostics;
mod diff;
mod headless;
mod host;
mod logic;
mod script;
mod shell;
mod shortcuts;
mod store;
#[cfg(test)]
mod testing;
/// GitHub as a test captured it, for a scripted run to draw Publish over
/// (`JIJI_MOCK_FORGE`). Only the double itself: the rest of the test
/// support stays in test builds.
#[cfg(all(feature = "headless", not(test)))]
#[allow(dead_code)]
mod testing {
    #[path = "forge.rs"]
    pub mod forge;
}
mod theme;
mod tool;
mod ui;
#[cfg(target_os = "macos")]
mod upgrade;
mod views;
mod windows;

use gpui::{prelude::*, App, SharedString};

use crate::app::AppModel;
use crate::store::Store;

/// The system's monospaced face: SF Mono, under the hidden name AppKit's
/// `monospacedSystemFont` and the webview's `ui-monospace` use. It is on
/// every Mac whether or not SF Mono is installed as a named font.
#[cfg(any(test, target_os = "macos"))]
const SYSTEM_MONO: &str = ".AppleSystemUIFontMonospaced";

#[cfg(not(target_os = "macos"))]
fn mono_font(cx: &App) -> SharedString {
    let names = cx.text_system().all_font_names();
    [
        "Cascadia Mono",
        "Consolas",
        "JetBrains Mono",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Noto Sans Mono",
    ]
    .into_iter()
    .find(|&font| names.iter().any(|n| n == font))
    .unwrap_or("monospace")
    .into()
}

/// Code is SF Mono on every Mac, as it was in the webview.
#[cfg(target_os = "macos")]
fn mono_font(cx: &App) -> SharedString {
    let text = cx.text_system();
    // all_font_names walks every installed font descriptor on every
    // launch. Core Text can match a family directly, including fonts
    // installed by the developer, without enumerating unrelated faces.
    pick_mono(
        |name| core_text::font_collection::create_for_family(name).is_some(),
        |family| {
            // A family that fails to load resolves to a fallback, which is
            // known by another name.
            let id = text.resolve_font(&gpui::font(family));
            text.get_font_for_id(id)
                .is_some_and(|font| font.family.as_ref() == family)
        },
    )
}

/// SF Mono by name when it is installed (Xcode and Terminal bring it),
/// else the system's own, else Menlo, which every Mac has.
#[cfg(any(test, target_os = "macos"))]
fn pick_mono(installed: impl Fn(&str) -> bool, loads: impl Fn(&str) -> bool) -> SharedString {
    if let Some(name) = ["SF Mono", "SFMono-Regular"]
        .into_iter()
        .find(|name| installed(name) && loads(name))
    {
        return name.into();
    }
    if loads(SYSTEM_MONO) {
        return SYSTEM_MONO.into();
    }
    "Menlo".into()
}

fn open_url(cx: &gpui::App, url: &str) {
    if (url.starts_with("https://") || url.starts_with("http://"))
        && headless::allow_launch().is_ok()
    {
        cx.open_url(url);
    }
}

fn application() -> gpui::Application {
    #[cfg(windows)]
    let app = {
        let platform = gpui_platform_windows::WindowsPlatform::new(false)
            .expect("failed to initialize Windows platform");
        // Match the installed shortcuts so pinned and running windows group together.
        gpui::Platform::set_app_identity(&platform, store::APP_ID, "Jiji");
        gpui::Application::with_platform(std::rc::Rc::new(platform))
    };
    #[cfg(not(windows))]
    let app = gpui_platform::application();
    app.with_assets(ui::icon::Assets)
}

fn main() {
    headless::timing("start", "-", 0);
    if std::env::args_os().nth(1).is_some() {
        std::process::exit(jiji_cli::run_with_tool(std::env::args_os(), |tool, _| {
            tool::run(tool)
        }));
    }
    // Change the GUI process environment before starting any threads.
    host::integrations::extend_gui_path();
    diagnostics::install();

    // Development switches ride the environment so argv stays the CLI's:
    //   JIJI_OPEN=<path>      open this repository at launch; several,
    //                         separated like PATH, arrive together the
    //                         way folders opened from Finder do
    //   JIJI_SCRIPT=<steps>   drive the window (see script.rs)
    //   JIJI_HEADLESS=1       never show the window (see headless.rs)
    let open_at_launch: Vec<std::path::PathBuf> = std::env::var_os("JIJI_OPEN_PATH")
        .map(|p| vec![p.into()])
        .or_else(|| {
            std::env::var_os("JIJI_OPEN").map(|paths| {
                std::env::split_paths(&paths)
                    .filter(|path| !path.as_os_str().is_empty())
                    .collect()
            })
        })
        .unwrap_or_default();
    std::env::remove_var("JIJI_OPEN_PATH");
    let refuse = |why: String| -> ! {
        eprintln!("jiji: {why}");
        std::process::exit(2);
    };
    let script = match std::env::var("JIJI_SCRIPT").ok().map(|s| script::parse(&s)) {
        Some(Ok(steps)) => steps,
        Some(Err(err)) => refuse(err),
        None => Vec::new(),
    };
    let headless = std::env::var("JIJI_HEADLESS").as_deref() == Ok("1");
    if headless && script.is_empty() {
        refuse("JIJI_HEADLESS needs a JIJI_SCRIPT: nothing else can reach a window that is never shown".into());
    }
    if !headless::SUPPORTED {
        if headless {
            refuse(format!("this build cannot run headless: {}", headless::HOW));
        }
        if script
            .iter()
            .any(|step| matches!(step, script::Step::Shot(_)))
        {
            refuse(format!(
                "this build cannot take screenshots: {}",
                headless::HOW
            ));
        }
    }

    headless::timing("platform", "-", 0);
    let application = application();
    // No Dock icon and no menu bar for a run nobody is meant to see.
    let application = if headless {
        application.with_windowing(gpui::WindowingRequest::Headless)
    } else {
        application
    };
    // Folders arriving through Launch Services — the `jiji` launcher's
    // `open -b`, or a drop on the Dock icon.
    application.on_open_urls(|urls| {
        let paths: Vec<std::path::PathBuf> = urls
            .iter()
            .filter_map(|url| url.strip_prefix("file://"))
            .map(|path| std::path::PathBuf::from(percent_decode(path)))
            .collect();
        if !paths.is_empty() {
            PENDING_OPEN.lock().unwrap().extend(paths);
        }
    });
    headless::timing("run", "-", 0);
    application.run(move |cx: &mut App| {
        headless::timing("setup", "-", 0);
        ui::tooltip::init(cx);
        shortcuts::bind_all(cx);
        shell::register_app_actions(cx);
        #[cfg(target_os = "macos")]
        if !headless && !appkit::guard_quit(cx) {
            log::warn!("Could not register the AppKit quit guard");
        }
        headless::timing("menus", "-", 0);
        shell::install_menus(cx);

        // Screenshots of a scripted run are the same every time: motion
        // holds still there unless a step lets it run.
        if script.is_empty() {
            ui::motion::follow_system(cx);
        } else {
            ui::motion::hold(cx);
        }

        headless::timing("profile", "-", 0);
        let store = Store::open();
        // What the Tauri app left, before anything reads the store: an
        // upstream interval of Off must hold from the first open.
        #[cfg(target_os = "macos")]
        let store = {
            let mut store = store;
            upgrade::carry_over(&mut store, cx);
            store
        };
        // A headless run always starts at the default size: its
        // screenshots should not depend on where a window was last left.
        let options = windows::options(store.window(), !headless, headless, cx);
        let siblings = store.additional_windows();
        headless::timing("font", "-", 0);
        let mono = mono_font(cx);
        headless::timing("model", "-", 0);
        let model = AppModel::install(store, mono, cx);
        if !open_at_launch.is_empty() {
            model.update(cx, |model, cx| model.open_paths(open_at_launch, cx));
        }

        // The window opens on the next turn of the main thread, not here.
        headless::timing("window", "-", 0);
        let opening = cx.open_window(options, |window, cx| {
            headless::timing("shell", "-", 0);
            cx.new(|cx| shell::Shell::new(window, cx))
        });
        cx.spawn(async move |cx| {
            let window = opening.await.expect("the main window opens");
            headless::timing("window-ready", "-", 0);
            cx.update(|cx| {
                model.update(cx, |m, cx| m.start_navigation(cx));
                windows::sync_dock(&model.read(cx).recent_repos, cx);
                for store in siblings {
                    windows::restore(store, cx);
                }
                if headless {
                    headless::pump_frames(window.into(), cx);
                } else {
                    cx.activate(true);
                }
                if !script.is_empty() {
                    script::run(script, window.into(), headless, cx);
                }
            });
        })
        .detach();
        cx.on_window_closed(|cx, id| {
            app::closed(id, cx);
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        // A panic the session lived through is in the log; only one that
        // ended it is news at the next launch.
        cx.on_app_quit(|cx| {
            app::quit(cx);
            async {}
        })
        .detach();

        // Drain folders handed over before (and after) the window existed.
        cx.spawn(async move |cx| loop {
            let pending: Vec<_> = PENDING_OPEN.lock().unwrap().drain(..).collect();
            if !pending.is_empty() {
                cx.update(|cx| {
                    app::focused(cx).update(cx, |model, cx| model.open_paths(pending, cx))
                });
                if !headless {
                    cx.update(|cx| cx.activate(true));
                }
            }
            cx.background_executor()
                .timer(std::time::Duration::from_millis(150))
                .await;
        })
        .detach();
    });
}

/// Paths the OS asked this app to open; drained on the main thread.
static PENDING_OPEN: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        if bytes[ix] == b'%' && ix + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&text[ix + 1..ix + 3], 16) {
                out.push(byte);
                ix += 3;
                continue;
            }
        }
        out.push(bytes[ix]);
        ix += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_sf_mono_on_a_mac_without_it_installed() {
        assert_eq!(pick_mono(|name| name == "SF Mono", |_| true), "SF Mono");
        assert_eq!(
            pick_mono(|name| name == "SFMono-Regular", |_| true),
            "SFMono-Regular"
        );
        assert_eq!(pick_mono(|_| true, |name| name == SYSTEM_MONO), SYSTEM_MONO);
        assert_eq!(pick_mono(|_| false, |_| true), SYSTEM_MONO);
        assert_eq!(pick_mono(|_| false, |_| false), "Menlo");
    }

    #[test]
    fn file_urls_decode_to_paths() {
        assert_eq!(percent_decode("/Users/me/My%20Repo"), "/Users/me/My Repo");
        assert_eq!(percent_decode("/plain/path"), "/plain/path");
        assert_eq!(percent_decode("/odd%"), "/odd%");
        assert_eq!(percent_decode("/caf%C3%A9"), "/café");
    }
}
