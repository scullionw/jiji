//! One SSH transport per browser. A connection does not enter the host's
//! session map until the user chooses a folder and activates Connect.
use super::dialog;
use crate::app::app;
use crate::host::remote as deploy;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::{
    btn, focus::Trap, h_flex, icon, icon_btn, input::field, scrollbar, truncated, v_flex,
    vertical_only, wrapped, IconName, InputEvent, NodeExt as _, Tabbable as _, TextInput,
};
use gpui::{
    div, prelude::*, px, AnyView, App, Context, Entity, Role, ScrollHandle,
    UniformListScrollHandle, Window,
};
use jiji_core::remote::{self, Browser, Folder};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct Remote {
    owner: gpui::Entity<crate::app::AppModel>,
    host: Entity<TextInput>,
    folder: Entity<TextInput>,
    aliases: Vec<String>,
    session: Option<Browser>,
    listing: Option<Folder>,
    pending: Option<&'static str>,
    error: Option<String>,
    confirm: bool,
    plan: Option<deploy::Plan>,
    cancel: Arc<AtomicBool>,
    trap: Trap,
    scroll: ScrollHandle,
    folders: UniformListScrollHandle,
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Remote>| {
        let host = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("SSH host")
                .placeholder("user@host or SSH alias")
        });
        let folder = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Remote folder")
                .placeholder("~")
        });
        host.update(cx, |input, cx| input.focus(window, cx));
        for (input, first) in [(&host, true), (&folder, false)] {
            cx.subscribe_in(
                input,
                window,
                move |this, _, event, window, cx| match event {
                    InputEvent::Submit if first => {
                        this.folder.update(cx, |input, cx| input.focus(window, cx));
                    }
                    InputEvent::Submit if this.listing.as_ref().is_some_and(|f| f.jj) => {
                        this.connect(false, cx)
                    }
                    InputEvent::Submit => this.browse(cx),
                    InputEvent::Cancel => dialog::dismiss(&this.owner, cx),
                    InputEvent::Change => {
                        if first {
                            this.session = None;
                        }
                        this.error = None;
                        this.plan = None;
                        this.confirm = false;
                        this.listing = None;
                        cx.notify();
                    }
                    _ => {}
                },
            )
            .detach();
        }
        cx.spawn(async move |this, cx| {
            let aliases = cx
                .background_spawn(async {
                    std::env::home_dir()
                        .map(|home| remote::aliases(&home.join(".ssh/config")))
                        .unwrap_or_default()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.aliases = aliases;
                cx.notify();
            });
        })
        .detach();
        Remote {
            owner: app(window, cx),
            host,
            folder,
            aliases: Vec::new(),
            session: None,
            listing: None,
            pending: None,
            error: None,
            confirm: false,
            plan: None,
            cancel: Arc::new(AtomicBool::new(false)),
            trap: Trap::new(cx),
            scroll: ScrollHandle::new(),
            folders: UniformListScrollHandle::new(),
        }
    })
    .into()
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Remote {
    fn prepare(&mut self, cx: &mut Context<Self>) {
        let host = self.host.read(cx).text().trim().to_owned();
        if self.pending.is_some() || self.owner.read(cx).host.forge.api.offline() {
            return;
        }
        self.busy(Some("Checking host platform…"), cx);
        let cancel = self.cancel.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { deploy::prepare(host, &cancel) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy(None, cx);
                match result {
                    Ok(plan) => this.plan = Some(plan),
                    Err(error) => this.error = Some(error),
                }
            });
        })
        .detach();
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.owner.read(cx).host.forge.api.offline() {
            return;
        }
        let Some(plan) = self.plan.take() else { return };
        if self.host.read(cx).text().trim() != plan.host {
            return;
        }
        self.busy(Some("Downloading and verifying helper…"), cx);
        let cancel = self.cancel.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { deploy::install(plan, &cancel) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy(None, cx);
                match result {
                    Ok(session) => {
                        this.session = Some(session);
                        this.browse(cx);
                    }
                    Err(error) => this.error = Some(error),
                }
            });
        })
        .detach();
    }

    fn busy(&mut self, pending: Option<&'static str>, cx: &mut Context<Self>) {
        self.pending = pending;
        self.plan = None;
        self.confirm = false;
        self.error = None;
        for field in [&self.host, &self.folder] {
            field.update(cx, |i, cx| i.set_disabled(pending.is_some(), cx));
        }
        cx.notify();
    }

    fn visit(&mut self, path: String, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.folder.update(cx, |input, cx| input.set_text(path, cx));
        self.browse(cx);
    }

    fn browse(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let host = self.host.read(cx).text().trim().to_owned();
        let path = self.folder.read(cx).text().to_owned();
        let session = self.session.take();
        self.listing = None;
        self.busy(
            Some(if session.is_some() {
                "Reading folders…"
            } else {
                "Connecting…"
            }),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let client = match session {
                        Some(session) => session,
                        None => Browser::in_profile(&host, &jiji_forge::prefs::data_dir())?,
                    };
                    let listing = client.browse(&path)?;
                    Ok::<_, jiji_core::BackendError>((client, listing))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy(None, cx);
                match result {
                    Ok((client, listing)) => {
                        this.folder
                            .update(cx, |i, cx| i.set_text(listing.path.clone(), cx));
                        this.session = Some(client);
                        this.listing = Some(listing);
                        this.folders = UniformListScrollHandle::new();
                    }
                    Err(e) => this.error = Some(e.to_string()),
                }
            });
        })
        .detach();
    }

    fn connect(&mut self, initialize: bool, cx: &mut Context<Self>) {
        let Some(folder) = &self.listing else { return };
        if initialize && !self.confirm {
            self.confirm = true;
            cx.notify();
            return;
        }
        let Some(session) = self.session.take() else {
            return;
        };
        let path = folder.path.clone();
        self.busy(
            Some(if initialize {
                "Initializing jj…"
            } else {
                "Opening workspace…"
            }),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { session.select(&path, initialize) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy(None, cx);
                this.listing = None;
                match result {
                    Ok(connection) => this.owner.update(cx, |m, cx| m.open_remote(connection, cx)),
                    Err(e) => this.error = Some(e.to_string()),
                }
            });
        })
        .detach();
    }
}

impl Render for Remote {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let host = self.host.read(cx).text().trim().to_owned();
        let busy = self.pending.is_some();
        let mut body = v_flex()
            .flex_shrink_0()
            .p(px(16.))
            .gap(px(10.))
            .text_size(px(TEXT_S))
            .child("SSH host")
            .child(field(&self.host, window, cx).w_full())
            .child("Remote folder")
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(field(&self.folder, window, cx).flex_1())
                    .child(
                        btn("remote-browse", "Browse")
                            .disabled(host.is_empty() || busy)
                            .on_click(cx.listener(|this, _, _, cx| this.browse(cx))),
                    ),
            );
        if let Some(error) = &self.error {
            body = body.child(
                div()
                    .id("remote-error")
                    .text_color(t.danger)
                    .alert(error.clone())
                    .child(wrapped(error.clone())),
            );
        }
        if self.error.is_some()
            && deploy::supported()
            && !self.owner.read(cx).host.forge.api.offline()
            && remote::validate_host(&host).is_ok()
        {
            body = body.child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        btn("ssh-check", "Find matching helper…")
                            .on_click(cx.listener(|this, _, _, cx| this.prepare(cx))),
                    )
                    .child(div().flex_1().text_color(t.text2).child(wrapped(
                        "If jiji is missing, check the host platform over SSH before installing.",
                    ))),
            );
        }
        if let Some(plan) = &self.plan {
            body = body.child(wrapped(format!(
                "Download the {} helper for Jiji {} from GitHub and install it under .local/share/jiji/helpers on {} using SFTP?",
                plan.platform, env!("CARGO_PKG_VERSION"), plan.host)))
                .child(div().text_color(t.text2).text_size(px(TEXT_XS)).child(wrapped(format!("SHA-256  {}", plan.sha256))))
                .child(h_flex().child(btn("ssh-install", "Install and browse").primary()
                    .on_click(cx.listener(|this, _, _, cx| this.install(cx)))));
        } else if let Some(message) = self.pending {
            body = body.child(div().text_color(t.text2).child(message));
        } else if let (Some(session), Some(folder)) = (&self.session, &self.listing) {
            let mut status = h_flex()
                .gap(px(10.))
                .text_color(t.text2)
                .child(format!("{host} · {}", session.platform()))
                .child(div().flex_1());
            if let Some(parent) = folder.parent.clone() {
                status =
                    status.child(btn("remote-parent", "Up").small().on_click(
                        cx.listener(move |this, _, _, cx| this.visit(parent.clone(), cx)),
                    ));
            }
            if folder.jj {
                status = status.child(
                    btn("remote-connect", "Connect")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| this.connect(false, cx))),
                );
            } else if folder.can_init {
                status = status.child(
                    btn(
                        "remote-init",
                        if self.confirm {
                            "Confirm and open"
                        } else {
                            "Initialize jj…"
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.connect(true, cx))),
                );
            } else {
                status = status.child("Choose a jj workspace root");
            }
            body = body.child(status);
            if self.confirm {
                let hint = if folder.git {
                    "This adds .jj to the Git checkout shown above and imports the existing refs."
                } else {
                    "This creates .git and .jj on the host and snapshots files in the selected folder."
                };
                body = body.child(div().text_color(t.warn).child(wrapped(hint)));
            }
            let n = folder.children.len();
            if n > 0 {
                let list = vertical_only(gpui::uniform_list(
                    "ssh-folders",
                    n,
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        let t = theme(cx);
                        range
                            .filter_map(|ix| {
                                let (name, path) = this.listing.as_ref()?.children.get(ix)?.clone();
                                Some(
                                    h_flex()
                                        .id(("remote-child", ix))
                                        .role(Role::Button)
                                        .aria_label(format!("Browse {name}"))
                                        .tabbable_in(t.accent)
                                        .h(px(28.))
                                        .px(px(8.))
                                        .gap(px(8.))
                                        .w_full()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.bg_hover))
                                        .child(icon(IconName::Folder, 14., t.text3))
                                        .child(truncated(name))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.visit(path.clone(), cx)
                                        }))
                                        .into_any_element(),
                                )
                            })
                            .collect::<Vec<_>>()
                    }),
                ))
                .track_scroll(&self.folders)
                .size_full();
                body = body.child(
                    div()
                        .relative()
                        .border_1()
                        .border_color(t.border2)
                        .h(px(28. * n.min(8) as f32 + 2.))
                        .child(list)
                        .child(scrollbar(
                            "ssh-folders-scroll",
                            &self.folders.0.borrow().base_handle,
                        )),
                );
            } else {
                body = body.child(div().text_color(t.text3).child("No subfolders"));
            }
            if folder.truncated {
                body = body.child("More folders available. Enter the path above.");
            }
        } else {
            let recent = self.owner.read(cx).store.remote_repos();
            for (ix, item) in recent
                .into_iter()
                .filter(|item| item.host.contains(&host))
                .enumerate()
            {
                let entry = item.clone();
                let title = format!("{} · {}", item.host, item.folder);
                body = body.child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            h_flex()
                                .id(("ssh-recent", ix))
                                .role(Role::Button)
                                .aria_label(title.clone())
                                .tabbable_in(t.accent)
                                .min_w_0()
                                .flex_1()
                                .h(px(26.))
                                .cursor_pointer()
                                .hover(|s| s.bg(t.bg_hover))
                                .child(truncated(title))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.host
                                        .update(cx, |i, cx| i.set_text(entry.host.clone(), cx));
                                    this.session = None;
                                    this.visit(entry.folder.clone(), cx);
                                })),
                        )
                        .child(
                            icon_btn(("forget-ssh", ix), IconName::Close)
                                .tooltip("Forget this remote folder")
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    app(window, cx).update(cx, |m, _| m.store.forget_remote(&item));
                                    cx.notify();
                                })),
                        ),
                );
            }
            let mut aliases = h_flex().flex_wrap().gap(px(6.));
            for (ix, name) in self
                .aliases
                .iter()
                .filter(|name| name.contains(&host) && *name != &host)
                .take(12)
                .enumerate()
            {
                let value = name.clone();
                aliases = aliases.child(btn(("ssh-alias", ix), name.clone()).small().on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.host.update(cx, |i, cx| i.set_text(value.clone(), cx));
                        this.session = None;
                        this.folder.update(cx, |i, cx| i.focus(window, cx));
                        cx.notify();
                    }),
                ));
            }
            body = body.child(aliases);
        }
        body = body.child(div().text_size(px(TEXT_XS)).text_color(t.text2).child(wrapped(
            "Use a trusted host with a known key, key-based login and jiji on its PATH. Forwarding stays off. Review notes stay here."
        )));
        dialog::show(
            dialog::panel(
                dialog::heading("Open remote repository", cx),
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
