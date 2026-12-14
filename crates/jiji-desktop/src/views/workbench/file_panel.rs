//! Inspect a file independently of the graph window. Revision changes in
//! this pane never move the working copy. Pinning retains the full commit
//! ID and original path so a later rename or rewrite cannot retarget it.
use std::path::Path;
use std::sync::Arc;

use gpui::{prelude::*, Context, Entity, UniformListScrollHandle, Window};
use jiji_core::inspect::{compare_files, id_revset, History, Version};

use super::WorkbenchView;
use crate::app::DiffLayout;
use crate::diff::model::Prepared;
use crate::diff::view::DiffSurface;
use crate::ui::{InputEvent, TextInput};

mod preview;
mod render;
mod rich;
use preview::Preview;

pub(super) struct FilePanel {
    key: Option<(String, String)>,
    request: u64,
    generation: u64,
    operation: Option<String>,
    history: Option<History>,
    history_error: Option<String>,
    selected: Option<Arc<Version>>,
    comparison: Option<bool>,
    pub(super) comparison_view: Entity<DiffSurface>,
    preview: Option<Preview>,
    scroll: gpui::ListState,
    rich_scroll: gpui::ListState,
    column_page: usize,
    show_source: bool,
    history_scroll: UniformListScrollHandle,
    revision: Entity<TextInput>,
    editor: Entity<TextInput>,
    editing: bool,
    saving: bool,
    error: Option<String>,
    limit: usize,
}

impl FilePanel {
    pub(super) fn new(window: &mut Window, cx: &mut Context<WorkbenchView>) -> Self {
        let editor = cx.new(|cx| {
            TextInput::new(window, cx)
                .multiline(4, 100)
                .label("File contents")
        });
        let revision = cx.new(|cx| {
            TextInput::new(window, cx)
                .placeholder("Revision or bookmark")
                .label("Read file at revision")
        });
        cx.subscribe_in(&revision, window, |this, field, event, _, cx| match event {
            InputEvent::Submit => {
                let rev = field.read(cx).text().trim().to_string();
                if !rev.is_empty() && !this.file_panel.editing {
                    if let Some((_, path)) = this.file_panel.key.clone() {
                        this.load_file_version(rev, path, cx);
                    }
                }
            }
            InputEvent::Cancel => {
                this.dismiss_file_panel(cx);
            }
            _ => {}
        })
        .detach();
        cx.subscribe_in(&editor, window, |this, input, event, _, cx| match event {
            InputEvent::Change => {
                if !this.file_panel.editing || this.file_panel.saving {
                    return;
                }
                let Some(id) = this.file_panel.key.clone() else {
                    return;
                };
                let version = this.file_panel.selected.as_ref();
                let text = input.read(cx).text();
                // Typing into a recovered draft must not silently rebase
                // the expected version onto an external edit.
                let Some(base) = this
                    .app
                    .read(cx)
                    .ui()
                    .file_drafts
                    .get(&id)
                    .map(|d| d.0.clone())
                    .or_else(|| version.map(|v| v.key.clone()))
                else {
                    return;
                };
                let stale = version.is_none_or(|v| v.key != base);
                let draft = (stale || Some(text) != version.and_then(|v| v.text()))
                    .then(|| (base, Arc::<str>::from(text)));
                this.app.update(cx, |m, _| {
                    let map = &mut m.tab_mut().ui.file_drafts;
                    if let Some(draft) = draft {
                        map.insert(id, draft);
                    } else {
                        map.remove(&id);
                    }
                });
                if !stale {
                    this.file_panel.error = None;
                }
                cx.notify();
            }
            InputEvent::Submit => this.save_file(cx),
            InputEvent::Cancel => {
                this.dismiss_file_panel(cx);
            }
            _ => {}
        })
        .detach();
        Self {
            key: None,
            request: 0,
            generation: 0,
            operation: None,
            history: None,
            history_error: None,
            selected: None,
            comparison: None,
            comparison_view: cx.new(|cx| DiffSurface::new(false, cx)),
            preview: None,
            scroll: gpui::ListState::new(0, gpui::ListAlignment::Top, gpui::px(160.)),
            rich_scroll: gpui::ListState::new(0, gpui::ListAlignment::Top, gpui::px(160.)),
            column_page: 0,
            show_source: false,
            history_scroll: Default::default(),
            revision,
            editor,
            editing: false,
            saving: false,
            error: None,
            limit: 100,
        }
    }
}

impl WorkbenchView {
    pub(super) fn toggle_file_panel(&mut self, cx: &mut Context<Self>) {
        if self.dismiss_file_panel(cx) {
            return;
        }
        if self.app.read(cx).ui().selected_range.is_some()
            || self.header.tray != super::header::Tray::None
        {
            return;
        }
        let Some((id, path)) = self.app.read(cx).ui().selected_node.clone().zip(
            self.diff
                .current()
                .and_then(|d| d.files.get(self.diff.active_file))
                .map(|f| f.path.clone()),
        ) else {
            return;
        };
        self.app.update(cx, |m, cx| m.inspect_file(id, path, cx));
    }

    pub(super) fn dismiss_file_panel(&mut self, cx: &mut Context<Self>) -> bool {
        if self.app.read(cx).ui().file_panel.is_none() {
            return false;
        }
        if !self.file_panel.saving {
            self.app.update(cx, |m, cx| {
                m.tab_mut().ui.file_panel = None;
                cx.notify();
            });
        }
        true
    }

    pub(super) fn sync_file_panel(&mut self, cx: &mut Context<Self>) {
        let target = self.app.read(cx).ui().file_panel.clone();
        let panel = &mut self.file_panel;
        let op = self.snapshot.operations.first().map(|o| o.id.clone());
        if panel.key == target
            && (target.is_none() || panel.operation == op || panel.editing || panel.saving)
        {
            return;
        }
        panel.operation = op;
        panel.generation += 1;
        panel.request += 1;
        panel.key = target.clone();
        panel.history = None;
        panel.history_error = None;
        panel.limit = 100;
        panel.history_scroll = Default::default();
        panel.selected = None;
        panel.comparison = None;
        panel.preview = None;
        panel.editing = false;
        panel.error = None;
        panel.show_source = false;
        panel.revision.update(cx, |i, cx| i.set_text("", cx));
        let Some((rev, path)) = target else { return };
        self.load_file_version(id_revset(&rev), path, cx);
        self.load_file_history(cx);
    }

    fn load_file_history(&mut self, cx: &mut Context<Self>) {
        let Some((rev, path)) = self.file_panel.key.clone() else {
            return;
        };
        let limit = self.file_panel.limit;
        let epoch = self.file_panel.generation;
        let repo = self.snapshot.repo_path.clone();
        let task = self.app.read(cx).bg(cx, move |host| {
            host.backend_for(&repo)
                .file_history(Path::new(&repo), &id_revset(&rev), &path, limit)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let panel = &mut this.file_panel;
                if panel.generation != epoch || panel.limit != limit {
                    return;
                }
                match result {
                    Ok(history) => panel.history = Some(history),
                    Err(err) => panel.history_error = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_file_version(&mut self, rev: String, path: String, cx: &mut Context<Self>) {
        let panel = &mut self.file_panel;
        if panel.saving || panel.editing {
            return;
        }
        let origin = panel
            .key
            .as_ref()
            .is_some_and(|(s, p)| id_revset(s) == rev && p == &path);
        panel.request += 1;
        let request = panel.request;
        panel.selected = None;
        panel.preview = None;
        panel.comparison = None;
        panel.error = None;
        panel.column_page = 0;
        let repo = self.snapshot.repo_path.clone();
        let pin = self.app.read(cx).ui().file_pin.clone();
        let task = self.app.read(cx).bg(cx, move |host| {
            let read = |rev: &str, path: &str| {
                host.backend_for(&repo)
                    .file_version(Path::new(&repo), rev, path)
            };
            let version = read(&rev, &path)?;
            let preview = Preview::build(&version);
            let compare = pin
                .filter(|p| p != &version.key)
                .map(|p| {
                    let a = read(&id_revset(&p.commit_id), &p.path)?;
                    compare_files(&a, &version).map(|diff| Prepared::new(Arc::new(diff)))
                })
                .transpose();
            Ok::<_, jiji_core::BackendError>((version, preview, compare))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let panel = &mut this.file_panel;
                if panel.request != request {
                    return;
                }
                match result {
                    Ok((version, preview, compare)) => {
                        panel
                            .rich_scroll
                            .reset(preview.rich.as_ref().map_or(0, rich::Rich::len));
                        panel.scroll.reset(preview.len());
                        panel.preview = Some(preview);
                        match compare {
                            Ok(Some(doc)) => {
                                panel.comparison = Some(!doc.diff().files.is_empty());
                                panel.comparison_view.update(cx, |surface, cx| {
                                    surface.set_split(this.diff.layout == DiffLayout::Split, cx);
                                    surface.set_doc(&doc, false, cx);
                                });
                            }
                            Err(error) => panel.error = Some(error.to_string()),
                            _ => {}
                        }
                        panel.selected = Some(Arc::new(version));
                    }
                    Err(err) => panel.error = Some(err.to_string()),
                }
                // Show the draft even if the change was abandoned, the
                // file became unreadable or a remote session disconnected.
                if origin {
                    if let Some((key, text)) = panel.key.as_ref()
                        .and_then(|id| this.app.read(cx).ui().file_drafts.get(id)).cloned() {
                        panel.editing = true;
                        let text = text.to_string();
                        panel.editor.update(cx, |i, cx| i.set_text(text, cx));
                        if panel.selected.as_ref().is_none_or(|version| version.key != key) {
                            panel.error = Some(
                                "The original file changed or is unavailable. Copy your draft before discarding it.".into(),
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn pin_file(&mut self, cx: &mut Context<Self>) {
        let Some(v) = self.file_panel.selected.clone() else {
            return;
        };
        let key = v.key.clone();
        self.app.update(cx, |app, _| {
            let pin = &mut app.tab_mut().ui.file_pin;
            *pin = if pin.is_some() {
                None
            } else {
                Some(key.clone())
            };
        });
        self.load_file_version(id_revset(&key.commit_id), key.path, cx);
    }

    pub(super) fn edit_version(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.file_panel.selected.as_ref().filter(|v| v.editable) else {
            return;
        };
        let Some(text) = file.text() else {
            return;
        };
        self.file_panel.editing = true;
        self.file_panel.editor.update(cx, |i, cx| {
            i.set_text(text, cx);
            i.focus(window, cx);
        });
        cx.notify();
    }

    fn discard_file_draft(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.file_panel.key.clone() else {
            return;
        };
        self.app.update(cx, |m, _| {
            m.tab_mut().ui.file_drafts.remove(&id);
        });
        self.file_panel.editing = false;
        self.file_panel.error = None;
        self.load_file_version(id_revset(&id.0), id.1, cx);
    }

    pub(super) fn save_file(&mut self, cx: &mut Context<Self>) {
        let panel = &mut self.file_panel;
        if !panel.editing || panel.saving {
            return;
        }
        let Some(id) = panel.key.clone() else {
            return;
        };
        let Some((key, text)) = self.app.read(cx).ui().file_drafts.get(&id).cloned() else {
            return;
        };
        if panel
            .selected
            .as_ref()
            .is_none_or(|v| v.key != key || !v.editable)
        {
            return;
        }
        let tab_id = self.app.read(cx).tab().id;
        let saved = text.clone();
        let generation = panel.generation;
        panel.saving = true;
        panel.editor.update(cx, |i, cx| i.set_disabled(true, cx));
        let app = self.app.clone();
        let save = app.update(cx, |m, cx| {
            m.mutate(cx, move |backend, path| {
                backend.edit_file(path, &key, &text)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = save.await;
            if result.is_ok() {
                app.update(cx, |m, _| m.finish_file_save(tab_id, &id, &saved));
            }
            let _ = this.update(cx, |this, cx| {
                let panel = &mut this.file_panel;
                panel.saving = false;
                panel.editor.update(cx, |i, cx| i.set_disabled(false, cx));
                if panel.generation != generation {
                    return;
                }
                match result {
                    Ok(_) => {
                        panel.editing = false;
                        panel.key = None;
                        this.sync_file_panel(cx);
                    }
                    Err(error) => panel.error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn file_layout(&mut self, layout: DiffLayout, cx: &mut Context<Self>) {
        self.file_panel
            .comparison_view
            .update(cx, |s, cx| s.set_split(layout == DiffLayout::Split, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn a_draft_can_be_retrieved_even_after_the_original_revision_is_gone(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = crate::testing::scratch("file-draft-orphan");
        let repo = crate::testing::jj_repo(&dir, "repo");
        std::fs::write(Path::new(&repo).join("today.txt"), "now\n").unwrap();
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        let window = cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        let id = ("missingrevision".to_string(), "lost.rs".to_string());
        model.update(cx, |m, cx| {
            m.tab_mut().ui.file_drafts.insert(
                id.clone(),
                (
                    jiji_core::inspect::FileKey {
                        commit_id: "gone".into(),
                        path: id.1.clone(),
                    },
                    Arc::from("unsaved"),
                ),
            );
            m.inspect_file(id.0.clone(), id.1.clone(), cx);
        });
        cx.run_until_parked();
        view.update(cx, |v, cx| {
            assert!(v.file_panel.selected.is_none());
            assert!(v.file_panel.editing);
            assert!(v
                .file_panel
                .error
                .as_ref()
                .unwrap()
                .contains("Copy your draft"));
            assert_eq!(v.file_panel.editor.read(cx).text(), "unsaved");
            v.save_file(cx);
            assert!(!v.file_panel.saving);
            v.file_panel
                .editor
                .update(cx, |i, cx| i.replace_all("recovered", cx));
        });
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert_eq!(&*m.ui().file_drafts[&id].1, "recovered")
        });
        view.update(cx, |v, cx| v.discard_file_draft(cx));
        cx.run_until_parked();
        model.read_with(cx, |m, _| assert!(m.ui().file_drafts.is_empty()));
    }
}
