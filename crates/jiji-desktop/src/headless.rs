//! Scripted runs with nothing on screen.
//!
//! `JIJI_HEADLESS=1` runs the real app — the real platform, executors,
//! watchers and text system — with a window that is never shown: no Dock
//! icon, no focus taken, nothing over the user's work, and nothing of the
//! user's pointer or keyboard reaching it. Two things a visible window gets
//! from the display have to come from here instead:
//!
//! - **Frames.** macOS only asks a window for frames while it is visible,
//!   so [`pump_frames`] stands in for the display link.
//! - **Pixels.** [`screenshot`] renders the last frame's scene into a
//!   texture and writes it out. It is the GPUI scene only: the traffic
//!   lights and the window's rounded corners are AppKit's and are not in
//!   it.
//!
//! Both need GPUI's `test-support` (offscreen rendering, frame stepping),
//! which a shipping build must not carry: they are compiled only with this
//! crate's `headless` feature.
//!
//! A third is for reading what a screen reader would: [`accessibility`]
//! turns the window's accessibility on, as VoiceOver's first question does,
//! and writes the tree GPUI hands AccessKit.

use std::path::Path;

use gpui::{AnyWindowHandle, App, Window};

#[cfg(feature = "headless")]
mod clock;

/// Whether this build can run headless and take screenshots.
pub const SUPPORTED: bool = cfg!(feature = "headless");

/// How to get a build that can.
pub const HOW: &str = "build with `--features headless`";

/// The platform still handles links and launches in a hidden window.
pub fn allow_launch() -> Result<(), String> {
    if SUPPORTED && std::env::var("JIJI_HEADLESS").as_deref() == Ok("1") {
        let message = "External windows are disabled during headless runs";
        log::info!("{message}");
        return Err(message.to_owned());
    }
    Ok(())
}

/// Write the window's current frame to `path` as a PNG, at the display's
/// scale.
#[cfg(feature = "headless")]
pub fn screenshot(window: &Window, path: &Path) -> Result<(), String> {
    let image = window.render_to_image().map_err(|err| err.to_string())?;
    image.save(path).map_err(|err| err.to_string())
}

#[cfg(not(feature = "headless"))]
pub fn screenshot(_window: &Window, _path: &Path) -> Result<(), String> {
    Err(format!("this build cannot take screenshots: {HOW}"))
}

/// Turn on the window's accessibility, if nothing has yet, by asking its
/// content view for its children — what an assistive app asks first, and
/// what makes AccessKit's adapter start GPUI building the tree. In process:
/// nothing reaches the system's accessibility clients that they did not
/// ask for. Returns the tree the last frame built, as GPUI's own debug
/// dump; `None` until a frame has drawn with accessibility on.
#[cfg(feature = "headless")]
pub fn accessibility(window: &Window) -> Option<String> {
    #[cfg(target_os = "macos")]
    if !window.is_a11y_active() {
        wake_accessibility();
    }
    window.debug_a11y_tree_json()
}

#[cfg(not(feature = "headless"))]
pub fn accessibility(_window: &Window) -> Option<String> {
    None
}

/// `[[window contentView] accessibilityChildren]` for each of the app's
/// windows.
#[cfg(all(feature = "headless", target_os = "macos"))]
fn wake_accessibility() {
    use crate::appkit::objc::{class, sel, send, Id, Sel};

    // SAFETY: AppKit messages sent on the main thread, where the script runs,
    // to the shared application and the windows it owns, each at its own
    // signature: an object or a count back, a count in.
    unsafe {
        let get: unsafe extern "C" fn(Id, Sel) -> Id = send();
        let at: unsafe extern "C" fn(Id, Sel, usize) -> Id = send();
        let count: unsafe extern "C" fn(Id, Sel) -> usize = send();
        let app = get(class(c"NSApplication"), sel(c"sharedApplication"));
        let windows = get(app, sel(c"windows"));
        for index in 0..count(windows, sel(c"count")) {
            let window = at(windows, sel(c"objectAtIndex:"), index);
            let view = get(window, sel(c"contentView"));
            get(view, sel(c"accessibilityChildren"));
        }
    }
}

/// Deliver frames to a window the display never asks for any, the way
/// GPUI's own frame handler does: next-frame callbacks first, then a draw
/// if — and only if — something asked for one. A view that changes state
/// without notifying stays as stale here as it would on screen.
#[cfg(feature = "headless")]
pub fn pump_frames(window: AnyWindowHandle, cx: &mut App) {
    use gpui::AppContext as _;
    use std::time::Duration;

    // Placement fits the native window to the display, which can be just
    // 1024 points wide on CI. Give every hidden window the same content
    // size before the script starts. Later `resize` steps still take effect.
    let _ = cx.update_window(window, |_, window, _| {
        let size = crate::shell::placement::DEFAULT_SIZE;
        if window.viewport_size() != size {
            window.resize(size);
        }
    });

    let clock = clock::Clock::configured();
    cx.spawn(async move |cx| {
        while let Some(demand) = cx.update(|cx| FrameDemand::of(window, cx)) {
            let tick = std::time::Instant::now();
            if demand.callbacks {
                let ran = cx.update_window(window, |_, window, cx| {
                    window.simulate_next_frame(cx);
                });
                if ran.is_err() {
                    break;
                }
            }
            // A callback may be what dirtied the window: ask again.
            let dirty = if demand.callbacks {
                cx.update(|cx| FrameDemand::of(window, cx))
                    .is_some_and(|demand| demand.dirty)
            } else {
                demand.dirty
            };
            if dirty {
                timing("draw-start", "-", 0);
                let time = std::time::Instant::now();
                let drawn = cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx));
                timing("draw", "-", time.elapsed().as_micros() as usize);
                if drawn.is_err() {
                    break;
                }
            }
            if let Some(clock) = &clock {
                clock.next(tick, cx).await;
            } else {
                // Ordinary scripted runs retain their historical fixed wait.
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
            }
        }
    })
    .detach();
}

#[cfg(not(feature = "headless"))]
pub fn pump_frames(_window: AnyWindowHandle, _cx: &mut App) {}

/// What a window is waiting on a frame for.
#[cfg(feature = "headless")]
struct FrameDemand {
    /// `on_next_frame` callbacks are queued.
    callbacks: bool,
    /// Something invalidated the window since its last draw.
    dirty: bool,
}

#[cfg(feature = "headless")]
impl FrameDemand {
    /// `None` once the window is gone.
    ///
    /// GPUI keeps a window's dirty flag to itself; the one place it shows is
    /// the diagnostic snapshot, whose layout is not promised. If the flag is
    /// not where it was, every frame is treated as wanted: the run still
    /// works, it only stops telling a missed notify from a made one.
    fn of(window: AnyWindowHandle, cx: &App) -> Option<Self> {
        if !cx.windows().contains(&window) {
            return None;
        }
        let id = window.window_id().as_u64();
        let state = cx.debug_state();
        let frame = state
            .get("windows")
            .and_then(|windows| windows.as_array())
            .and_then(|windows| {
                windows
                    .iter()
                    .find(|entry| entry.get("id").and_then(|value| value.as_u64()) == Some(id))
            })
            .and_then(|entry| entry.get("frame"));
        let read = |key: &str| frame.and_then(|frame| frame.get(key));
        Some(Self {
            callbacks: read("next_frame_callbacks")
                .and_then(|count| count.as_u64())
                .is_none_or(|count| count > 0),
            dirty: read("dirty")
                .and_then(|dirty| dirty.as_bool())
                .unwrap_or(true),
        })
    }
}

/// Opt-in trace for the scripted benchmark. Never records paths, queries,
/// content, key values or author data. No instrumentation in shipping builds.
#[cfg(feature = "headless")]
pub fn timing(event: &'static str, revision: &str, value: usize) {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    if let Some(start) = START.get_or_init(|| {
        (std::env::var("JIJI_HEADLESS").as_deref() == Ok("1")
            && std::env::var("JIJI_TIMINGS").as_deref() == Ok("1"))
        .then(Instant::now)
    }) {
        let us = start.elapsed().as_micros();
        eprintln!("JIJI_BENCH,{us},{event},{revision},{value}");
    }
}

#[cfg(not(feature = "headless"))]
#[inline(always)]
pub fn timing(_: &'static str, _: &str, _: usize) {}
