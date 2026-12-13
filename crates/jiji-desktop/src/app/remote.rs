//! Remote tabs only connect at the user's request. They retain their last
//! graph and loaded pages while disconnected. A new connection grants no
//! writes until a freshly synchronized graph reaches the tab.
use std::sync::Arc;
use std::time::Duration;

use gpui::{AppContext as _, Context};
use jiji_core::remote::{is_remote, Connection};

use super::{AppEvent, AppModel, Overlay};
use crate::host::CommandError;

impl AppModel {
    pub fn on_remote(&self) -> bool {
        self.tab().path.as_deref().is_some_and(is_remote)
    }

    pub fn show_remote(&mut self, cx: &mut Context<Self>) {
        self.overlay = Some(Overlay::Remote);
        cx.notify();
    }

    pub fn open_remote(&mut self, connection: Connection, cx: &mut Context<Self>) {
        let key = connection.endpoint().key();
        self.close_overlay(cx);
        if let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.path.as_ref() == Some(&key) || tab.opening.as_ref() == Some(&key))
            .map(|tab| tab.id)
        {
            self.activate_tab(tab, cx);
            if self
                .host
                .remote
                .get(&key)
                .is_some_and(|c| c.error().is_none())
            {
                return;
            }
            if let Err(error) = self.host.remote.attach(connection) {
                self.set_error(error.to_string(), cx);
            } else {
                self.refresh_remote(key, false, cx);
            }
            return;
        }
        match self.host.remote.attach(connection) {
            Ok(path) => self.open_repo_at(path, cx),
            Err(error) => self.set_error(error.to_string(), cx),
        }
    }

    pub fn change_connection(&mut self, reconnect: bool, cx: &mut Context<Self>) {
        let Some(path) = self.repo_path() else { return };
        let Some(connection) = self.host.remote.get(&path) else {
            return;
        };
        if self.ui().remote_busy || connection.error().is_some() != reconnect {
            return;
        }
        if reconnect {
            self.refresh_remote(path, true, cx);
        } else {
            self.tab_mut().ui.remote_busy = true;
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_spawn(async move { connection.disconnect() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(tab) = this.tab_for_path(&path) {
                        tab.ui.remote_busy = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn refresh_remote(&mut self, path: String, reconnect: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tab_for_path(&path) else {
            return;
        };
        tab.ui.remote_busy = true;
        cx.notify();
        let job = self.bg(cx, {
            let path = path.clone();
            move |host| {
                if reconnect {
                    host.remote.reconnect(&path).map_err(CommandError::from)?;
                }
                host.refresh_snapshot(&path).inspect_err(|_| {
                    if let Some(connection) = host.remote.get(&path) {
                        connection.disconnect();
                    }
                })
            }
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                let Some(tab) = this.tab_for_path(&path) else {
                    return;
                };
                tab.ui.remote_busy = false;
                match result {
                    Ok(snapshot) => {
                        tab.ui.error = None;
                        this.apply_snapshot(snapshot, cx);
                        this.watch_remote(&path, cx);
                        // Retry a failed read even when the head did not change.
                        if this.repo_path().as_ref() == Some(&path) {
                            cx.emit(AppEvent::Snapshot);
                        }
                    }
                    Err(error) => tab.ui.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn watch_remote(&self, key: &str, cx: &mut Context<Self>) {
        let Some(connection) = self.host.remote.get(key) else {
            return;
        };
        let key = key.to_owned();
        let host = Arc::downgrade(&self.host);
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let Some(host) = host.upgrade() else { return };
            if !host
                .remote
                .get(&key)
                .is_some_and(|c| Arc::ptr_eq(&c, &connection))
            {
                return;
            }
            if connection.error().is_some() {
                let _ = this.update(cx, |_, cx| cx.notify());
                return;
            }
            let path = key.clone();
            let result = cx
                .background_spawn(async move { host.poll_remote(&path) })
                .await;
            if let Err(error) = result {
                let disconnected = connection.error().is_some();
                let _ = this.update(cx, |this, cx| {
                    if this
                        .host
                        .remote
                        .get(&key)
                        .is_some_and(|c| Arc::ptr_eq(&c, &connection))
                    {
                        this.set_error_for(&key, Some(error), cx);
                    }
                });
                if disconnected {
                    return;
                }
            }
        })
        .detach();
    }
}
