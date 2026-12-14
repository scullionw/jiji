//! User-editable shortcuts. One assignment is shared by the GPUI keymap,
//! the graph's context-sensitive actions, menus, tooltips and the picker.
use std::collections::{BTreeMap, HashSet};

use crate::store::Store;
use gpui::{
    Action, App, Global, KeyBinding, KeyBindingContextPredicate, Keystroke, Modifiers,
    OperatingSystem,
};

const PREF: &str = "keyboard.bindings";

// (stable ID, group, name, default GPUI keystroke, default display)
pub type Entry = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);
pub const EDITABLE: &[Entry] = &[
    ("palette", "Window", "Command palette", "cmd-k", "⌘K"),
    (
        "repo.overview",
        "Window",
        "Repository overview",
        "cmd-shift-o",
        "⌘⇧O",
    ),
    ("repo.open", "Window", "Open repository", "cmd-o", "⌘O"),
    ("repo.refresh", "Window", "Refresh", "cmd-r", "⌘R"),
    ("find", "Window", "Find in diff", "cmd-f", "⌘F"),
    ("search", "Window", "Search history", "cmd-shift-f", "⌘⇧F"),
    ("sidebar", "Window", "Show or hide sidebar", "cmd-b", "⌘B"),
    (
        "graph",
        "Window",
        "Show or hide graph",
        "cmd-shift-b",
        "⌘⇧B",
    ),
    ("window.new", "Window", "New window", "cmd-n", "⌘N"),
    (
        "window.close",
        "Window",
        "Close window",
        "cmd-shift-w",
        "⌘⇧W",
    ),
    ("tab.new", "Window", "New tab", "cmd-t", "⌘T"),
    ("tab.reopen", "Window", "Reopen tab", "cmd-shift-t", "⌘⇧T"),
    ("tab.close", "Window", "Close tab", "cmd-w", "⌘W"),
    ("next", "Workbench", "Next change", "j", "J"),
    ("prev", "Workbench", "Previous change", "k", "K"),
    ("working", "Workbench", "Go to working copy", "@", "@"),
    ("mode.graph", "Workbench", "Graph mode", "g", "G"),
    ("mode.focus", "Workbench", "Focus mode", "w", "W"),
    ("inspect", "Workbench", "Inspect file", "cmd-shift-i", "⌘⇧I"),
    (
        "review",
        "Workbench",
        "Toggle local review",
        "cmd-shift-r",
        "⌘⇧R",
    ),
    (
        "unreviewed",
        "Workbench",
        "Next unreviewed file",
        "cmd-shift-u",
        "⌘⇧U",
    ),
    (
        "note",
        "Workbench",
        "Note on a line in local review",
        "cmd-shift-l",
        "⌘⇧L",
    ),
    ("change.describe", "Graph", "Describe change", "d", "D"),
    ("change.new", "Graph", "New child", "n", "N"),
    ("change.merge", "Graph", "Merge", "m", "M"),
    ("change.edit", "Graph", "Edit change", "e", "E"),
    ("change.bookmark", "Graph", "Bookmark", "b", "B"),
    ("change.rebase", "Graph", "Rebase", "r", "R"),
    ("change.split", "Graph", "Split", "x", "X"),
    ("change.squash", "Graph", "Squash", "s", "S"),
    (
        "change.parallelize",
        "Graph",
        "Parallelize selection",
        "p",
        "P",
    ),
    ("change.abandon", "Graph", "Abandon", "a", "A"),
    ("change.evolog", "Graph", "Evolution", "v", "V"),
    ("file.next", "Diff", "Next file", "]", "]"),
    ("file.prev", "Diff", "Previous file", "[", "["),
    ("hunk.next", "Diff", "Next hunk", "alt-]", "⌥]"),
    ("hunk.prev", "Diff", "Previous hunk", "alt-[", "⌥["),
    ("move", "Diff", "Follow moved code", "alt-m", "⌥M"),
];

pub const FIXED: &[(&str, &str)] = &[
    ("Keyboard shortcuts", "⌘/"),
    ("Cycle focus", "Tab / ⇧Tab"),
    ("Switch tabs", "⌃Tab / ⌃⇧Tab"),
    ("Select section", "⌘1 – ⌘6"),
    ("Undo or redo", "⌘Z / ⌘⇧Z"),
    ("Previous or next change", "↑ / ↓"),
    ("Extend graph selection", "⇧↑ / ⇧↓"),
    ("First or last change", "Home / End"),
    ("Scroll diff", "Space / ⇧Space"),
    ("Previous or next version in evolution", "← / →"),
    ("Extend evolution comparison", "⇧← / ⇧→"),
    ("Zoom diff text in, out or reset", "⌘+ / ⌘− / ⌘0"),
    ("Save file", "⌘S"),
    ("Submit editor or confirm", "⌘Enter"),
    ("Dismiss", "Esc"),
];

#[derive(Clone, Default, Debug)]
pub struct Assignments(BTreeMap<String, String>);
impl Global for Assignments {}

impl Assignments {
    fn get(&self, entry: Entry) -> &str {
        self.0.get(entry.0).map(String::as_str).unwrap_or(entry.3)
    }

    pub fn changed(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    pub fn label(&self, entry: Entry) -> String {
        match self.0.get(entry.0) {
            Some(key) => glyphs(key),
            None => native_label(entry.4),
        }
    }

    fn valid(&self) -> bool {
        let mut seen = HashSet::new();
        EDITABLE.iter().all(|&entry| {
            let value = self.get(entry);
            allowed(entry, value).is_ok() && seen.insert(value)
        })
    }

    pub fn assign(&self, entry: Entry, key: &str) -> Result<Self, String> {
        allowed(entry, key)?;
        if let Some(other) = EDITABLE
            .iter()
            .find(|&&e| e.0 != entry.0 && self.get(e) == key)
        {
            return Err(format!("{} already uses {}.", other.2, glyphs(key)));
        }
        let mut next = self.clone();
        if key == entry.3 {
            next.0.remove(entry.0);
        } else {
            next.0.insert(entry.0.into(), key.into());
        }
        Ok(next)
    }

    pub fn save(self, store: &mut Store, cx: &mut App) {
        store.set_pref(PREF, &self.0);
        install(self, cx);
    }
}

/// GPUI calls the Super key "platform" on PCs. Match Ctrl in handlers
/// and in the key recorder as well as in the keymap.
pub fn primary(mut mods: Modifiers) -> Modifiers {
    if !cfg!(target_os = "macos") && mods.control && !mods.platform {
        mods.control = false;
        mods.platform = true;
    }
    mods
}

/// Keep the stored chords portable. Give each command binding a Ctrl
/// equivalent without duplicating its context, action or preference.
pub trait NativeBindings {
    fn bind_shortcuts<const N: usize>(&mut self, keys: [KeyBinding; N]);
}

impl NativeBindings for App {
    fn bind_shortcuts<const N: usize>(&mut self, keys: [KeyBinding; N]) {
        if cfg!(target_os = "macos") {
            self.bind_keys(keys);
            return;
        }
        let mut aliases = Vec::new();
        for key in &keys {
            let [stroke] = key.keystrokes() else { continue };
            let chord = stroke.unparse(OperatingSystem::Mac);
            let Some(local) = ctrl_equivalent(&chord) else {
                continue;
            };
            aliases.push(
                KeyBinding::load(
                    &local,
                    key.action().boxed_clone(),
                    key.predicate(),
                    false,
                    None,
                    self,
                )
                .expect("portable command binding"),
            );
        }
        self.bind_keys(keys.into_iter().chain(aliases));
    }
}

fn ctrl_equivalent(chord: &str) -> Option<String> {
    match chord {
        "ctrl-cmd-f" => Some("f11".into()),
        "cmd-left" | "cmd-right" | "cmd-shift-left" | "cmd-shift-right" | "cmd-backspace" => None,
        _ if chord.contains("cmd-") && !chord.contains("ctrl-") => {
            Some(chord.replace("cmd-", "ctrl-"))
        }
        _ => None,
    }
}

pub fn key_name(stroke: &Keystroke) -> String {
    let mut stroke = stroke.clone();
    stroke.modifiers = primary(stroke.modifiers);
    // Store the platform modifier with a single spelling on every host.
    stroke.unparse(OperatingSystem::Mac)
}

fn allowed(entry: Entry, key: &str) -> Result<(), String> {
    if key == entry.3 {
        return Ok(());
    }
    if key.len() > 40 || key.chars().any(char::is_whitespace) {
        return Err("Use a single shortcut.".into());
    }
    let stroke = Keystroke::parse_with_os(key, OperatingSystem::Mac).map_err(|_| "Unknown key.")?;
    if key_name(&stroke) != key
        || !(stroke.key.len() == 1 && stroke.key.as_bytes()[0].is_ascii_alphanumeric())
    {
        return Err("Choose a letter or number, optionally with modifiers.".into());
    }
    let m = stroke.modifiers;
    if entry.1 == "Window" && !(m.platform || m.control) {
        return Err("Include Command or Control for a window shortcut.".into());
    }
    if (!cfg!(target_os = "macos") && key == "cmd-y")
        || matches!(
            key,
            "cmd-q"
                | "cmd-h"
                | "alt-cmd-h"
                | "cmd-m"
                | "cmd-s"
                | "cmd-0"
                | "cmd-1"
                | "cmd-2"
                | "cmd-3"
                | "cmd-4"
                | "cmd-5"
                | "cmd-6"
                | "cmd-c"
                | "cmd-v"
                | "cmd-a"
                | "cmd-x"
                | "cmd-z"
                | "cmd-shift-z"
                | "ctrl-cmd-f"
                | "ctrl-a"
                | "ctrl-e"
                | "ctrl-b"
                | "ctrl-f"
                | "ctrl-p"
                | "ctrl-n"
                | "ctrl-h"
                | "ctrl-d"
                | "ctrl-w"
                | "ctrl-u"
        )
    {
        return Err("That shortcut is reserved for the window or text editing.".into());
    }
    Ok(())
}

fn glyphs(key: &str) -> String {
    native_label(
        &key.replace("ctrl-", "⌃")
            .replace("alt-", "⌥")
            .replace("cmd-", "⌘")
            .replace("shift-", "⇧")
            .to_uppercase(),
    )
}

/// Keycaps, shortcuts in tooltips and spoken equivalents use the
/// platform's names even when the underlying assignment is unchanged.
pub fn native_label(key: &str) -> String {
    if cfg!(target_os = "macos") || !key.contains(['⌘', '⌥', '⌃', '⇧']) {
        return key.to_owned();
    }
    key.replace("⌘-click", "Ctrl-click")
        .replace("⌘↵", "Ctrl+Enter")
        .replace(['⌘', '⌃'], "Ctrl+")
        .replace('⌥', "Alt+")
        .replace('⇧', "Shift+")
}

pub fn current(cx: &App) -> &Assignments {
    static DEFAULTS: Assignments = Assignments(BTreeMap::new());
    cx.try_global().unwrap_or(&DEFAULTS)
}

pub fn display(cx: &App, old: &str) -> String {
    let map = current(cx);
    if !map.0.is_empty() {
        if let Some(entry) = EDITABLE.iter().find(|e| e.4 == old) {
            return map.label(*entry);
        }
    }
    native_label(old)
}

pub fn matches(cx: &App, id: &str, stroke: &Keystroke) -> bool {
    EDITABLE
        .iter()
        .find(|e| e.0 == id)
        .is_some_and(|&e| current(cx).get(e) == key_name(stroke))
}

pub fn graph_action(cx: &App, stroke: &Keystroke) -> Option<&'static str> {
    let map = current(cx);
    let key = key_name(stroke);
    EDITABLE
        .iter()
        .find(|&&entry| entry.1 == "Graph" && map.get(entry) == key)
        .map(|entry| entry.0)
}

pub fn binding(
    cx: &App,
    default: &'static str,
    action: impl Action,
    context: Option<&str>,
) -> KeyBinding {
    let entry = EDITABLE
        .iter()
        .find(|e| e.3 == default)
        .expect("registered shortcut");
    let map = current(cx);
    if let Some(key) = map.0.get(entry.0) {
        let predicate = context.map(|c| {
            KeyBindingContextPredicate::parse(c)
                .expect("valid context")
                .into()
        });
        KeyBinding::load(key, Box::new(action), predicate, false, None, cx).expect("validated key")
    } else {
        KeyBinding::new(default, action, context)
    }
}

pub fn load(store: &Store, cx: &mut App) {
    let mut map = Assignments(store.pref(PREF).unwrap_or_default());
    map.0.retain(|id, _| EDITABLE.iter().any(|e| e.0 == id));
    if !map.0.is_empty() && map.valid() {
        install(map, cx);
        cx.set_menus(crate::shell::menus(false));
    }
}

fn install(assignments: Assignments, cx: &mut App) {
    cx.set_global(assignments);
    cx.clear_key_bindings();
    bind_all(cx);
}

pub fn bind_all(cx: &mut App) {
    crate::ui::input::bind_keys(cx);
    crate::ui::select::bind_keys(cx);
    crate::shell::bind_keys(cx);
    crate::views::workbench::bind_keys(cx);
    crate::views::bind_keys(cx);
    crate::views::publish::bind_keys(cx);
    crate::diff::view::bind_keys(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_shortcuts_preserve_context_and_leave_word_motion_to_text_inputs() {
        assert_eq!(
            ctrl_equivalent("cmd-shift-r").as_deref(),
            Some("ctrl-shift-r")
        );
        assert_eq!(ctrl_equivalent("ctrl-cmd-f").as_deref(), Some("f11"));
        assert_eq!(ctrl_equivalent("cmd-backspace"), None);
        assert_eq!(ctrl_equivalent("cmd-left"), None);
        assert_eq!(ctrl_equivalent("ctrl-tab"), None);
        let ctrl = Keystroke::parse_with_os("ctrl-shift-r", OperatingSystem::Linux).unwrap();
        let name = key_name(&ctrl);
        assert_eq!(
            name,
            if cfg!(target_os = "macos") {
                "ctrl-shift-r"
            } else {
                "cmd-shift-r"
            }
        );
    }

    #[test]
    fn every_default_is_unique_and_remapping_cannot_steal_text_editing() {
        let map = Assignments::default();
        assert!(map.valid());
        let palette = EDITABLE[0];
        assert!(map.assign(palette, "cmd-o").is_err());
        assert!(map.assign(palette, "cmd-c").is_err());
        assert!(map.assign(palette, "ctrl-w").is_err());
        assert!(map.assign(palette, "ctrl-u").is_err());
        assert!(map.assign(palette, "d").is_err());
        assert!(map.assign(palette, "cmd-badkey").is_err());
        let mapped = map.assign(palette, "cmd-p").unwrap();
        assert_eq!(mapped.label(palette), native_label("⌘P"));
        assert_eq!(
            mapped.assign(palette, "cmd-k").unwrap().label(palette),
            native_label("⌘K")
        );
    }
}
