//! A searchable shortcut editor. The recorder lives only while this
//! dialog is listening. It consumes a shortcut before the original action
//! has a chance to run.
use gpui::{
    div, prelude::*, px, AnyView, App, Context, Entity, FontWeight, Role, ScrollHandle,
    Subscription, Window,
};

use super::dialog;
use crate::app::{app, Overlay};
use crate::shortcuts::{current, key_name, Assignments, Entry, EDITABLE, FIXED};
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::focus::Trap;
use crate::ui::{
    btn, h_flex, input::field, kbd, truncated, v_flex, InputEvent, NodeExt as _, TextInput,
};

struct Sheet {
    trap: Trap,
    scroll: ScrollHandle,
    query: Entity<TextInput>,
    listening: Option<(Entry, Subscription)>,
    error: Option<String>,
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Sheet>| {
        let query = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Search shortcuts")
                .placeholder("Filter by action or key")
        });
        cx.subscribe_in(
            &query,
            window,
            |this, input, event, window, cx| match event {
                InputEvent::Cancel => dialog::close(window, cx),
                InputEvent::Submit => {
                    let query = input.read(cx).text().to_lowercase();
                    if !query.is_empty() {
                        if let Some(&entry) =
                            EDITABLE.iter().find(|&&e| matches_entry(e, &query, cx))
                        {
                            this.record(entry, window, cx);
                        }
                    }
                }
                InputEvent::Change => {
                    this.scroll.set_offset(Default::default());
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        query.update(cx, |input, cx| input.focus(window, cx));
        Sheet {
            trap: Trap::new(cx),
            query,
            scroll: ScrollHandle::new(),
            listening: None,
            error: None,
        }
    })
    .into()
}

fn matches_entry(entry: Entry, query: &str, cx: &App) -> bool {
    query.is_empty()
        || entry.2.to_lowercase().contains(query)
        || entry.1.to_lowercase().contains(query)
        || current(cx).label(entry).to_lowercase().contains(query)
}

impl Sheet {
    fn assign(
        &mut self,
        result: Result<Assignments, String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.listening = None;
        self.error = match result {
            Ok(next) => {
                app(window, cx).update(cx, |model, cx| {
                    next.save(&mut model.store, cx);
                    cx.set_menus(crate::shell::menus(window.is_fullscreen()));
                    cx.notify();
                });
                None
            }
            Err(error) => {
                self.scroll.set_offset(Default::default());
                Some(error)
            }
        };
        cx.notify();
    }

    fn record(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.trap.focus(window, cx);
        let target = window.window_handle();
        let sheet = cx.weak_entity();
        let subscription = cx.intercept_keystrokes(move |event, w, cx| {
            if w.window_handle() != target
                || app(w, cx).read(cx).overlay != Some(Overlay::Shortcuts)
            {
                return;
            }
            let _ = sheet.update(cx, |this, cx| {
                if this.listening.is_none() {
                    return;
                }
                cx.stop_propagation();
                w.prevent_default();
                if event.keystroke.key == "escape" {
                    this.listening = None;
                    cx.notify();
                } else {
                    let key = key_name(&event.keystroke);
                    let result = current(cx).assign(entry, &key);
                    this.assign(result, w, cx);
                }
            });
        });
        self.listening = Some((entry, subscription));
        cx.notify();
    }
}

impl Render for Sheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let query = self.query.read(cx).text().trim().to_lowercase();
        let mut bar =
            dialog::heading("Keyboard shortcuts", cx)
                .child(div().w(px(212.)).child(field(&self.query, window, cx)))
                .child(
                    btn("reset-keys", "Reset all")
                        .small()
                        .disabled(!EDITABLE.iter().any(|e| current(cx).changed(e.0)))
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.assign(Ok(Assignments::default()), w, cx)
                        })),
                );
        if self.listening.is_some() {
            bar = dialog::heading("Press the new shortcut · Esc cancels", cx);
        }
        let mut body = v_flex()
            .flex_shrink_0()
            .px(px(14.))
            .pb(px(12.))
            .text_size(px(TEXT_S));
        if let Some(error) = self.error.as_ref() {
            body = body.child(
                div()
                    .id("key-error")
                    .alert(error.clone())
                    .py(px(9.))
                    .text_color(t.danger)
                    .child(error.clone()),
            );
        }
        let group = |text: &'static str| {
            div()
                .pt(px(11.))
                .pb(px(4.))
                .text_color(t.text2)
                .text_size(px(TEXT_XS))
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
        };
        let mut last = "";
        for &entry in EDITABLE.iter().filter(|&&e| matches_entry(e, &query, cx)) {
            if entry.1 != last {
                last = entry.1;
                body = body.child(group(last));
            }
            let recording = self.listening.as_ref().is_some_and(|(e, _)| e.0 == entry.0);
            let keys = current(cx).label(entry);
            let row = h_flex()
                .h(px(34.))
                .gap(px(8.))
                .border_b_1()
                .border_color(t.border1)
                .child(div().flex_1().min_w_0().child(truncated(entry.2)))
                .when(current(cx).changed(entry.0), |row| {
                    row.child(
                        btn(format!("reset-{}", entry.0), "Reset")
                            .small()
                            .tooltip(format!(
                                "Restore {}",
                                crate::shortcuts::native_label(entry.4)
                            ))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.assign(current(cx).assign(entry, entry.3), w, cx)
                            })),
                    )
                })
                .child(
                    btn(
                        entry.0,
                        if recording {
                            "Listening…".to_owned()
                        } else {
                            keys.clone()
                        },
                    )
                    .small()
                    .tooltip(format!("Change {} ({keys})", entry.2))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.record(entry, window, cx)),
                    ),
                );
            body = body.child(row);
        }
        for &(name, chord) in FIXED {
            let chord = crate::shortcuts::native_label(chord);
            if !query.is_empty() && !format!("{name} {chord}").to_lowercase().contains(&query) {
                continue;
            }
            if last != "Standard controls" {
                last = "Standard controls";
                body = body.child(group(last));
            }
            body = body.child(
                h_flex()
                    .h(px(32.))
                    .child(div().min_w_0().flex_1().child(truncated(name)))
                    .child(kbd(chord, cx)),
            );
        }
        if last.is_empty() {
            body = body.child(div().p(px(12.)).child("No matching shortcuts"));
        }
        let panel = dialog::panel(bar, body, &self.scroll, window, cx)
            .h((window.viewport_size().height * 0.84).min(px(720.)))
            .role(Role::Dialog)
            .aria_label("Keyboard shortcuts");
        dialog::show(panel, &self.trap, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install_mock, press, scratch};
    use gpui::TestAppContext;
    #[gpui::test]
    fn recording_blocks_old_actions_and_rebinds_the_palette_immediately(cx: &mut TestAppContext) {
        let dir = scratch("keyboard");
        let (model, _) = install_mock(&dir, cx);
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        press(
            keys,
            if cfg!(target_os = "macos") {
                "cmd-/"
            } else {
                "ctrl-/"
            },
            cx,
        );
        let overlay = |cx: &mut TestAppContext| model.read_with(cx, |m, _| m.overlay);
        assert_eq!(overlay(cx), Some(Overlay::Shortcuts));
        cx.simulate_input(keys, "command palette");
        press(
            keys,
            if cfg!(target_os = "macos") {
                "enter cmd-t"
            } else {
                "enter ctrl-t"
            },
            cx,
        );
        let sheet = window
            .update(cx, |shell, _, _| shell.overlay::<Sheet>())
            .unwrap()
            .unwrap();
        sheet.read_with(cx, |sheet, _| {
            assert!(sheet.error.as_ref().unwrap().contains("New tab"))
        });
        assert_eq!(model.read_with(cx, |m, _| m.tabs.len()), 1);
        window
            .update(cx, |_, window, cx| {
                sheet.update(cx, |sheet, cx| sheet.record(EDITABLE[0], window, cx))
            })
            .unwrap();
        press(
            keys,
            if cfg!(target_os = "macos") {
                "cmd-p"
            } else {
                "ctrl-p"
            },
            cx,
        );
        assert_eq!(
            model.read_with(cx, |_, cx| crate::shortcuts::display(cx, "⌘K")),
            crate::shortcuts::native_label("⌘P")
        );
        press(
            keys,
            if cfg!(target_os = "macos") {
                "escape cmd-k"
            } else {
                "escape ctrl-k"
            },
            cx,
        );
        assert_eq!(overlay(cx), None);
        press(
            keys,
            if cfg!(target_os = "macos") {
                "cmd-p"
            } else {
                "ctrl-p"
            },
            cx,
        );
        assert_eq!(overlay(cx), Some(Overlay::Palette));
        model.read_with(cx, |m, _| {
            let saved: std::collections::BTreeMap<String, String> =
                m.store.pref("keyboard.bindings").unwrap();
            assert_eq!(saved["palette"], "cmd-p");
        });
    }
}
