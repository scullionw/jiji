//! Routing is by window handle, including inactive windows rendering
//! behind the key window. Only app-level commands use the focused window.
use super::AppModel;
use gpui::{AnyWindowHandle, App, Context, Entity, Global, Task, Window, WindowId};

pub(super) struct AppGlobal {
    // Also the model during startup before GPUI installs the first Shell.
    primary: Entity<AppModel>,
    windows: Vec<(AnyWindowHandle, Entity<AppModel>)>,
    last: Option<AnyWindowHandle>,
    pub(super) navigation: Option<Task<()>>,
}

impl Global for AppGlobal {}

impl AppGlobal {
    pub fn new(primary: Entity<AppModel>) -> Self {
        Self {
            primary,
            windows: Vec::new(),
            last: None,
            navigation: None,
        }
    }

    fn model(&self, handle: AnyWindowHandle) -> Option<Entity<AppModel>> {
        self.windows
            .iter()
            .find(|(w, _)| *w == handle)
            .map(|(_, m)| m.clone())
    }
}

pub fn for_handle(handle: AnyWindowHandle, cx: &App) -> Option<Entity<AppModel>> {
    cx.try_global::<AppGlobal>()?.model(handle)
}

/// A standalone Git tool has no AppGlobal. A host can also construct
/// one view at a time without a Shell (as the view tests do).
pub fn try_app(window: &Window, cx: &App) -> Option<Entity<AppModel>> {
    let global = cx.try_global::<AppGlobal>()?;
    if global.windows.is_empty() {
        return Some(global.primary.clone());
    }
    global.model(window.window_handle())
}

pub fn app(window: &Window, cx: &App) -> Entity<AppModel> {
    try_app(window, cx).expect("a workbench view belongs to a registered window")
}

pub fn all(cx: &App) -> Vec<Entity<AppModel>> {
    cx.global::<AppGlobal>()
        .windows
        .iter()
        .map(|(_, m)| m.clone())
        .collect()
}

/// Apply a user-wide setting to each other live window. Defer until
/// this update ends, so an observer cannot re-enter a borrowed model.
pub(super) fn others(
    cx: &mut Context<AppModel>,
    apply: impl Fn(&mut AppModel, &mut Context<AppModel>) + 'static,
) {
    let Some(global) = cx.try_global::<AppGlobal>() else {
        return;
    };
    if global.windows.len() < 2 {
        return;
    }
    let me = cx.entity();
    cx.defer(move |cx| {
        for other in all(cx) {
            if other != me {
                other.update(cx, |m, cx| apply(m, cx));
            }
        }
    });
}

pub fn focused(cx: &App) -> Entity<AppModel> {
    let global = cx.global::<AppGlobal>();
    cx.active_window()
        .and_then(|w| global.model(w))
        .or_else(|| global.last.and_then(|w| global.model(w)))
        .unwrap_or_else(|| global.primary.clone())
}

pub fn attach(handle: AnyWindowHandle, model: &Entity<AppModel>, cx: &mut App) {
    let global = cx.global_mut::<AppGlobal>();
    global.windows.push((handle, model.clone()));
    global.last = Some(handle);
    model.update(cx, |m, _| m.window = Some(handle));
}

pub fn activated(handle: AnyWindowHandle, cx: &mut App) {
    cx.global_mut::<AppGlobal>().last = Some(handle);
}

pub fn closed(id: WindowId, cx: &mut App) {
    let global = cx.global_mut::<AppGlobal>();
    let Some(index) = global.windows.iter().position(|(w, _)| w.window_id() == id) else {
        return;
    };
    let (handle, closed) = global.windows.remove(index);
    let survivor = global.windows.last().cloned();
    if global.last == Some(handle) {
        global.last = survivor.as_ref().map(|(w, _)| *w);
    }
    let promote = global.primary == closed;
    if let Some((_, other)) = &survivor {
        if promote {
            global.primary = other.clone();
        }
    }
    closed.update(cx, |m, cx| {
        if let Some((_, other)) = survivor {
            other.update(cx, |other, _| m.store.close_window(&mut other.store));
        }
        m.shutdown();
    });
}

impl AppModel {
    fn shutdown(&mut self) {
        self.window = None;
        self.host.autoland.detach_window();
        for tab in &mut self.tabs {
            tab.ui.bisect = None;
        }
        drop(self.demo.take());
    }
}

pub fn quit(cx: &mut App) {
    let global = cx.global_mut::<AppGlobal>();
    global.navigation = None;
    let primary = global.primary.clone();
    let entries = std::mem::take(&mut global.windows);
    crate::diagnostics::take_crash_mark(primary.read(cx).store.dir());
    for (_, model) in entries {
        model.update(cx, |m, _| m.shutdown());
    }
}
