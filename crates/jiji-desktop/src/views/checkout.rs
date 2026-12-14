//! Show the exact destination before starting the clone. The operation owns
//! its staging directory until it can be published with an exclusive rename.
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use super::dialog;
use crate::app::app;
use crate::theme::{theme, TEXT_S};
use crate::ui::focus::Trap;
use crate::ui::{btn, h_flex, input::field, v_flex, wrapped, InputEvent, TextInput};
use gpui::{div, prelude::*, px, AnyView, App, Context, Entity, ScrollHandle, Window};
use jiji_core::checkout::{clone_into, suggested_name};

struct Checkout {
    owner: gpui::Entity<crate::app::AppModel>,
    source: Entity<TextInput>,
    destination: Entity<TextInput>,
    parent: Option<PathBuf>,
    own_name: bool,
    error: Option<String>,
    active: Option<Arc<AtomicBool>>,
    trap: Trap,
    scroll: ScrollHandle,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Checkout>| {
        let source = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Git URL or local folder")
                .placeholder("https://github.com/owner/project.git")
        });
        let destination = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("New folder")
                .placeholder("Absolute path to a new folder")
        });
        source.update(cx, |input, cx| input.focus(window, cx));
        for (input, first) in [(&source, true), (&destination, false)] {
            cx.subscribe_in(
                input,
                window,
                move |this, _, event, window, cx| match event {
                    InputEvent::Submit if first => {
                        this.destination
                            .update(cx, |field, cx| field.focus(window, cx));
                    }
                    InputEvent::Submit => this.start(cx),
                    InputEvent::Cancel => dialog::dismiss(&this.owner, cx),
                    InputEvent::Change => {
                        this.error = None;
                        if first {
                            this.suggest(cx);
                        } else {
                            this.own_name = !this.destination.read(cx).is_empty();
                        }
                        cx.notify();
                    }
                    _ => {}
                },
            )
            .detach();
        }
        let parent = app(window, cx)
            .read(cx)
            .repo_path()
            .and_then(|root| {
                if jiji_core::remote::is_remote(&root) || app(window, cx).read(cx).is_demo(&root) {
                    return None;
                }
                PathBuf::from(root).parent().map(PathBuf::from)
            })
            .or_else(std::env::home_dir);
        Checkout {
            owner: app(window, cx),
            source,
            destination,
            parent,
            own_name: false,
            error: None,
            active: None,
            trap: Trap::new(cx),
            scroll: ScrollHandle::new(),
        }
    })
    .into()
}

impl Checkout {
    fn stop(&self) {
        if let Some(cancel) = &self.active {
            cancel.store(true, Ordering::Release);
        }
    }

    fn suggest(&mut self, cx: &mut Context<Self>) {
        if self.own_name {
            return;
        }
        if let Some(parent) = &self.parent {
            let name = suggested_name(self.source.read(cx).text()).unwrap_or_default();
            let path = parent.join(name).to_string_lossy().into_owned();
            self.destination
                .update(cx, |input, cx| input.set_text(path, cx));
        }
    }

    fn choose_parent(&mut self, cx: &mut Context<Self>) {
        if crate::headless::allow_launch().is_err() {
            return;
        }
        let pick = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose parent".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = pick.await {
                if let Some(parent) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        if this.active.is_some() {
                            return;
                        }
                        this.parent = Some(parent);
                        this.own_name = false;
                        this.error = None;
                        this.suggest(cx);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let source = self.source.read(cx).text().trim().to_owned();
        let dest = PathBuf::from(self.destination.read(cx).text().trim());
        if source.is_empty() || !dest.is_absolute() {
            self.error = Some("Enter a Git source and the absolute path to a new folder.".into());
            cx.notify();
            return;
        }
        if self.owner.read(cx).is_demo(&dest.to_string_lossy()) {
            self.error = Some("Choose a permanent folder outside the demo.".into());
            cx.notify();
            return;
        }
        self.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some(cancel.clone());
        self.disable(true, cx);
        let job = self.owner.read(cx).bg(cx, move |host| {
            clone_into(
                host.backend(),
                &source,
                &dest,
                !host.forge.api.offline(),
                &cancel,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.active = None;
                this.disable(false, cx);
                match result {
                    Ok(root) => this.owner.update(cx, |app, cx| {
                        app.close_overlay(cx);
                        app.open_repo_at(root.to_string_lossy().into_owned(), cx);
                    }),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn disable(&self, disabled: bool, cx: &mut Context<Self>) {
        for field in [&self.source, &self.destination] {
            field.update(cx, |input, cx| input.set_disabled(disabled, cx));
        }
    }
}

impl Render for Checkout {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let busy = self.active.is_some();
        let mut body = v_flex()
            .flex_shrink_0()
            .p(px(16.))
            .gap(px(10.))
            .text_size(px(TEXT_S))
            .child("Git URL or local folder")
            .child(field(&self.source, window, cx).w_full())
            .child("New folder")
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(field(&self.destination, window, cx).flex_1())
                    .child(
                        btn("checkout-parent", "Choose parent…")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.choose_parent(cx))),
                    ),
            );
        if let Some(message) = &self.error {
            body = body.child(div().text_color(t.danger).child(wrapped(message.clone())));
        }
        let action = if busy {
            btn("stop-checkout", "Cancel").on_click(cx.listener(|this, _, _, _| this.stop()))
        } else {
            btn("start-checkout", "Clone and open")
                .primary()
                .disabled(self.source.read(cx).is_empty() || self.destination.read(cx).is_empty())
                .on_click(cx.listener(|this, _, _, cx| this.start(cx)))
        };
        let hint = if busy {
            "Cloning and setting up jj… Closing this window cancels the operation."
        } else {
            "Jiji will use Git and set up jj in the same folder. Use your existing Git login for private repositories."
        };
        body = body.child(
            h_flex()
                .gap(px(12.))
                .child(div().flex_1().text_color(t.text2).child(wrapped(hint)))
                .child(action),
        );
        dialog::show(
            dialog::panel(
                dialog::heading("Clone repository", cx),
                body,
                &self.scroll,
                window,
                cx,
            ),
            &self.trap,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{git_repo, install, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn clone_shows_the_destination_and_waits_for_confirmation(cx: &mut TestAppContext) {
        let dir = scratch("clone-form");
        let model = install(&dir, cx);
        let source = git_repo(&dir, "metro.git");
        let dest = dir.join("review copy");
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let keys = window.into();
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "clone");
        press(keys, "enter", cx);
        let form = window
            .update(cx, |shell, _, _| shell.overlay::<Checkout>())
            .unwrap()
            .unwrap();
        cx.simulate_input(keys, &source);
        press(keys, "enter", cx);
        form.read_with(cx, |form, cx| {
            assert!(form.active.is_none());
            assert!(form.destination.read(cx).text().ends_with("metro"));
        });
        press(keys, "cmd-a", cx);
        cx.simulate_input(keys, &dest.to_string_lossy());
        assert!(!dest.exists());
        press(keys, "enter", cx);
        model.read_with(cx, |m, _| {
            assert!(m.overlay.is_none());
            assert_eq!(
                m.repo_path().as_deref(),
                jiji_core::canonicalize_path(&dest).unwrap().to_str()
            );
        });
        assert!(dest.join(".jj").is_dir());
    }
}
