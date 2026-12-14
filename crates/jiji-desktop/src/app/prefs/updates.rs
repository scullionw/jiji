//! One check loop and staging slot per app. Prompts stay in the window
//! that requested them even when the user switches to a different one.
use super::*;
use gpui::AnyWindowHandle;

impl AppModel {
    pub(in crate::app) fn start_update_checks(&mut self, cx: &mut Context<Self>) {
        self.update.update(cx, UpdateUi::start);
    }

    pub fn set_update_alpha(&mut self, alpha: bool, cx: &mut Context<Self>) {
        if self.update.read(cx).installing || self.update.read(cx).alpha == alpha {
            return;
        }
        self.store.set_pref(ALPHA_CHANNEL, &alpha);
        self.update.update(cx, |ui, cx| {
            ui.alpha = alpha;
            if let Some(staged) = ui.staged.take() {
                let _ = std::fs::remove_file(&staged.archive);
                ui.version = None;
            }
            cx.notify();
            if ui.feed.supported() {
                ui.check(None, cx).detach();
            }
        });
    }

    pub fn restart_to_update(&mut self, cx: &mut Context<Self>) {
        self.update.update(cx, |ui, cx| ui.restart(self.window, cx));
    }

    pub fn check_for_update_now(&mut self, cx: &mut Context<Self>) {
        if let Some(window) = self.window {
            self.update
                .update(cx, |ui, cx| ui.check(Some(window), cx).detach());
        }
    }
}

fn tell(
    window: Option<AnyWindowHandle>,
    level: PromptLevel,
    title: &str,
    detail: &str,
    cx: &mut Context<UpdateUi>,
) {
    if let Some(w) = window {
        let _ = cx.update_window(w, |_, w, cx| {
            drop(w.prompt(level, title, Some(detail), &["OK"], cx))
        });
    }
}

impl UpdateUi {
    fn start(&mut self, cx: &mut Context<Self>) {
        if !self.feed.supported() || self.monitoring {
            return;
        }
        self.monitoring = true;
        cx.spawn(async move |this, cx| loop {
            let Ok(task) = this.update(cx, |ui, cx| ui.check(None, cx)) else {
                break;
            };
            task.await;
            cx.background_executor().timer(UPDATE_RECHECK).await;
        })
        .detach();
    }

    pub(super) fn check(
        &mut self,
        window: Option<AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        if !self.feed.supported() {
            tell(
                window,
                PromptLevel::Info,
                "Check for Updates",
                "This build was not installed as an app bundle, so it cannot update itself.",
                cx,
            );
            return Task::ready(());
        }
        if self.installing || self.checking {
            tell(
                window,
                PromptLevel::Info,
                "Check for Updates",
                "An update check or installation is already in progress.",
                cx,
            );
            return Task::ready(());
        }
        if let Some(staged) = &self.staged {
            if let Some(window) = window {
                let staged = staged.clone();
                let answer = cx.update_window(window, |_, w, cx| {
                    w.prompt(
                        PromptLevel::Info,
                        "Update ready",
                        Some(&format!(
                            "Jiji {} is downloaded. Restart now to update?",
                            staged.version
                        )),
                        &["Restart", "Later"],
                        cx,
                    )
                });
                if let Ok(answer) = answer {
                    return cx.spawn(async move |this, cx| {
                        if answer.await == Ok(0) {
                            let _ = this.update(cx, |ui, cx| {
                                if ui.staged.as_ref() == Some(&staged) {
                                    ui.restart(Some(window), cx);
                                }
                            });
                        }
                    });
                }
            }
            return Task::ready(());
        }
        self.checking = true;
        let alpha = self.alpha;
        let dir = self.dir.clone();
        let feed = self.feed.clone();
        let checked = cx.background_spawn({
            let feed = feed.clone();
            async move { feed.check(alpha) }
        });
        cx.spawn(async move |this, cx| {
            let found = checked.await;
            let mut install_now = false;
            let result = match found {
                Ok(Some(found)) => {
                    if let Some(w) = window {
                        let answer = cx.update_window(w, |_, w, cx| {
                            w.prompt(
                                PromptLevel::Info,
                                "Update available",
                                Some(&format!(
                                    "Jiji {} is available. You have {}. Update now?",
                                    found.version,
                                    update::CURRENT_VERSION
                                )),
                                &["Update", "Later"],
                                cx,
                            )
                        });
                        if let Ok(answer) = answer {
                            install_now = answer.await == Ok(0);
                        }
                    }
                    // "Later" keeps a verified download ready for restart.
                    cx.background_spawn(async move { feed.download(&found, &dir).map(Some) })
                        .await
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            };
            let _ = this.update(cx, |ui, cx| {
                ui.checking = false;
                if ui.alpha != alpha {
                    if let Ok(Some(staged)) = result {
                        let _ = std::fs::remove_file(&staged.archive);
                    }
                    ui.check(None, cx).detach();
                    return;
                }
                match result {
                    Ok(Some(staged)) => {
                        ui.version = Some(staged.version.clone());
                        ui.staged = Some(staged);
                        cx.notify();
                        if install_now {
                            ui.restart(window, cx);
                        }
                    }
                    Ok(None) => tell(
                        window,
                        PromptLevel::Info,
                        "You're up to date",
                        &format!("Jiji {} is the latest version.", update::CURRENT_VERSION),
                        cx,
                    ),
                    Err(e) => {
                        log::warn!("app update check failed: {e}");
                        tell(
                            window,
                            PromptLevel::Warning,
                            "Check for Updates",
                            &format!("The update check failed. {e}"),
                            cx,
                        );
                    }
                }
            });
        })
    }

    fn restart(&mut self, window: Option<AnyWindowHandle>, cx: &mut Context<Self>) {
        let Some(staged) = self.staged.clone() else {
            return;
        };
        if self.installing {
            return;
        }
        let ui = cx.weak_entity();
        crate::app::drafts::before_restart(cx, move |edits, cx| {
            let _ = ui.update(cx, |ui, cx| {
                if !ui.installing && ui.staged.as_ref() == Some(&staged) {
                    ui.install(window, staged, edits, cx);
                }
            });
        });
    }

    fn install(
        &mut self,
        window: Option<AnyWindowHandle>,
        staged: Staged,
        edits: crate::app::drafts::Edits,
        cx: &mut Context<Self>,
    ) {
        self.installing = true;
        cx.notify();
        let feed = self.feed.clone();
        let installed = cx.background_spawn(async move { feed.install_and_relaunch(&staged) });
        cx.spawn(async move |this, cx| {
            let result = installed.await;
            let _ = this.update(cx, |ui, cx| match result {
                Ok(()) => {
                    ui.installing = false;
                    ui.staged = None;
                    ui.version = None;
                    cx.notify();
                    edits.quit_after_install(cx);
                }
                Err(error) => {
                    ui.installing = false;
                    if error == InstallError::Unverified {
                        ui.staged = None;
                        ui.version = None;
                        ui.check(None, cx).detach();
                    }
                    log::warn!("app update install failed: {error}");
                    tell(
                        window,
                        PromptLevel::Warning,
                        "Update failed",
                        &format!("The update could not be installed. {error}"),
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
