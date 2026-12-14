use super::WorkbenchView;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::{
    btn, h_flex, icon_btn, input, tooltip, truncated, v_flex, vertical_only, wrapped, IconName,
    NodeExt as _, Tabbable as _,
};
use gpui::{div, prelude::*, px, uniform_list, AnyElement, Context, FontWeight, Role, Window};
use std::ops::Range;

impl WorkbenchView {
    fn file_revisions(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let t = theme(cx);
        let panel = &self.file_panel;
        let mut column = v_flex()
            .w(px(212.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(t.border1)
            .bg(t.bg1)
            .child(
                v_flex()
                    .gap(px(6.))
                    .p(px(10.))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("File history"),
                    )
                    .child(input::field(&panel.revision, window, cx)),
            );
        if let Some(err) = &panel.history_error {
            column = column.child(
                div()
                    .p(px(10.))
                    .text_color(t.danger)
                    .child(wrapped(err.clone())),
            );
        } else if let Some(history) = &panel.history {
            let count = history.revisions.len();
            if count == 0 {
                column = column.child(
                    div()
                        .p(px(10.))
                        .text_color(t.text3)
                        .child("No matching commits"),
                );
            }
            column = column.child(
                vertical_only(uniform_list(
                    "file-history",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        let panel = &this.file_panel;
                        let t = theme(cx);
                        let Some(history) = &panel.history else {
                            return vec![];
                        };
                        range
                            .filter_map(|n| {
                                let rev = history.revisions.get(n)?;
                                let key = rev.key.clone();
                                let current = panel.selected.as_ref().is_some_and(|v| v.key == key);
                                let pinned = this.app.read(cx).ui().file_pin.as_ref() == Some(&key);
                                let title = if rev.title.is_empty() {
                                    "No description".to_owned()
                                } else {
                                    rev.title.clone()
                                };
                                let tip = format!(
                                    "{}\n{}\n{} · {}",
                                    rev.key.path, title, rev.author, rev.timestamp
                                );
                                let disabled = panel.editing || panel.saving;
                                Some(
                                    v_flex()
                                        .id(("version", n))
                                        .role(Role::Button)
                                        .aria_label(format!("{} {title}", rev.change_id))
                                        .tabbable(cx)
                                        .w_full()
                                        .h(px(50.))
                                        .px(px(10.))
                                        .justify_center()
                                        .gap(px(2.))
                                        .when(current, |d| d.bg(t.selected))
                                        .when(!current && !disabled, |d| {
                                            d.cursor_pointer().hover(|s| s.bg(t.bg_hover))
                                        })
                                        .tooltip(tooltip(tip))
                                        .child(div().text_color(t.text1).child(truncated(title)))
                                        .child(
                                            h_flex()
                                                .gap(px(8.))
                                                .text_size(px(TEXT_XS))
                                                .text_color(t.text2)
                                                .child(
                                                    div()
                                                        .text_color(t.accent_strong)
                                                        .font_family(t.mono.clone())
                                                        .child(rev.change_id.clone()),
                                                )
                                                .child(if pinned {
                                                    "Pinned".to_owned()
                                                } else {
                                                    format!("{:?}", rev.status)
                                                }),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !disabled {
                                                this.load_file_version(
                                                    super::id_revset(&key.commit_id),
                                                    key.path.clone(),
                                                    cx,
                                                );
                                            }
                                        })),
                                )
                            })
                            .collect()
                    }),
                ))
                .track_scroll(&panel.history_scroll)
                .min_h_0()
                .flex_1()
                .w_full(),
            );
            if history.truncated {
                column = column.child(
                    btn(
                        "history-more",
                        if panel.limit >= 10_000 {
                            "History limit reached"
                        } else {
                            "Load older changes"
                        },
                    )
                    .small()
                    .disabled(panel.limit >= 10_000)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.file_panel.limit = (this.file_panel.limit * 2).min(10_000);
                        this.load_file_history(cx);
                        cx.notify();
                    })),
                );
            }
        } else {
            column = column.child(
                div()
                    .p(px(10.))
                    .text_color(t.text3)
                    .child("Reading history…"),
            );
        }
        column.into_any_element()
    }

    pub(in super::super) fn render_file_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = &self.file_panel;
        let id = panel.key.as_ref()?;
        let ui = self.app.read(cx).ui();
        let t = theme(cx);
        let pin = ui.file_pin.as_ref();
        let path = panel.selected.as_ref().map_or(&id.1, |v| &v.key.path);
        let mut header = h_flex()
            .h(px(42.))
            .flex_shrink_0()
            .gap(px(7.))
            .px(px(10.))
            .bg(t.bg1)
            .border_b_1()
            .border_color(t.border1)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .font_family(t.mono.clone())
                    .child(truncated(path.clone())),
            );
        if let Some(selected) = &panel.selected {
            let key = &selected.key;
            let short = &key.commit_id[..8.min(key.commit_id.len())];
            header = header.child(
                div()
                    .text_color(t.text2)
                    .font_family(t.mono.clone())
                    .child(short.to_string()),
            );
            if panel.editing {
                let draft = ui.file_drafts.get(id);
                let stale = draft.is_some_and(|(k, _)| k != key);
                header = header
                    .child(
                        btn(
                            "file-discard",
                            if draft.is_some() {
                                "Discard draft"
                            } else {
                                "Cancel"
                            },
                        )
                        .small()
                        .disabled(panel.saving)
                        .on_click(cx.listener(|this, _, _, cx| this.discard_file_draft(cx))),
                    )
                    .child(
                        btn("file-save", if panel.saving { "Saving…" } else { "Save" })
                            .small()
                            .primary()
                            .disabled(
                                stale || draft.is_none() || !selected.editable || panel.saving,
                            )
                            .tooltip("Save in jj (⌘S)")
                            .on_click(cx.listener(|this, _, _, cx| this.save_file(cx))),
                    );
            } else {
                if let Some(rich) = panel
                    .preview
                    .as_ref()
                    .and_then(|p| p.rich.as_ref())
                    .filter(|_| panel.comparison.is_none())
                {
                    if !panel.show_source && rich.can_page() {
                        let page = panel.column_page;
                        let pages = rich.pages();
                        header = header
                            .child(
                                btn("table-prev", "‹")
                                    .small()
                                    .disabled(page == 0)
                                    .tooltip("Previous columns")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let panel = &mut this.file_panel;
                                        panel.column_page = panel.column_page.saturating_sub(1);
                                        panel.rich_scroll.remeasure();
                                        cx.notify();
                                    })),
                            )
                            .child(format!("{} / {pages}", page + 1))
                            .child(
                                btn("table-next", "›")
                                    .small()
                                    .disabled(page + 1 >= pages)
                                    .tooltip("Next columns")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let panel = &mut this.file_panel;
                                        panel.column_page = (panel.column_page + 1).min(pages - 1);
                                        panel.rich_scroll.remeasure();
                                        cx.notify();
                                    })),
                            );
                    }
                    if panel.preview.as_ref().is_some_and(|p| p.len() > 0) {
                        header = header.child(
                            btn(
                                "file-source-toggle",
                                if panel.show_source {
                                    "Preview"
                                } else {
                                    "Source"
                                },
                            )
                            .small()
                            .tooltip("Switch between the original file and the offline preview")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.file_panel.show_source = !this.file_panel.show_source;
                                cx.notify();
                            })),
                        );
                    }
                }
                if selected.editable {
                    header = header.child(
                        btn(
                            "file-edit",
                            if selected.conflict {
                                "Edit markers"
                            } else {
                                "Edit"
                            },
                        )
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| this.edit_version(window, cx))),
                    );
                }
                header = header.child(
                    btn(
                        "file-pin",
                        if pin.is_some() {
                            "Unpin"
                        } else {
                            "Pin version"
                        },
                    )
                    .small()
                    .on(pin.is_some())
                    .tooltip("Pin the exact commit and path, then choose another version")
                    .on_click(cx.listener(|this, _, _, cx| this.pin_file(cx))),
                );
            }
        } else if panel.editing {
            header = header.child(
                btn("file-discard", "Discard draft")
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| this.discard_file_draft(cx))),
            );
        } else if pin.is_some() {
            header = header.child(btn("file-reset-pin", "Unpin").small().on_click(cx.listener(
                |this, _, _, cx| {
                    this.app.update(cx, |m, _| m.tab_mut().ui.file_pin = None);
                    this.file_panel.key = None;
                    this.sync_file_panel(cx);
                },
            )));
        }
        if panel.editing
            && ui.file_drafts.get(id).is_some_and(|(key, _)| {
                panel
                    .selected
                    .as_ref()
                    .is_none_or(|v| v.key != *key || !v.editable)
                    || panel.error.is_some()
            })
        {
            header = header.child(btn("file-copy-draft", "Copy draft").small().on_click(
                cx.listener(|this, _, _, cx| {
                    let text = this.file_panel.editor.read(cx).text().to_owned();
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                }),
            ));
        }
        header = header.child(
            icon_btn("file-close", IconName::Close)
                .size(23., 14.)
                .disabled(panel.saving)
                .tooltip("Back to the diff, keeping this tab’s draft (Esc)")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dismiss_file_panel(cx);
                })),
        );
        let mut body = v_flex().flex_1().min_h_0().min_w_0().overflow_hidden();
        if let Some(error) = panel.error.as_ref() {
            body = body.child(
                div()
                    .id("file-error")
                    .alert(error.clone())
                    .p(px(10.))
                    .text_color(t.danger)
                    .child(wrapped(error.clone())),
            );
        }
        if panel.editing {
            let rows = ((self.workbench_height - 338.) / 18.).max(5.) as usize;
            panel
                .editor
                .update(cx, |input, cx| input.set_rows(Some(rows), cx));
            body = body.child(
                v_flex()
                    .key_context("FileEditor")
                    .p(px(8.))
                    .gap(px(6.))
                    .min_h_0()
                    .child(div().font_family(t.mono.clone()).child(input::field(
                        &panel.editor,
                        window,
                        cx,
                    )))
                    .child(
                        div()
                            .text_color(t.text2)
                            .child(crate::shortcuts::native_label(
                                "⌘S to save · Unsaved text stays in this tab until you close it.",
                            )),
                    ),
            );
        } else {
            if let Some(pin) = pin {
                let label = format!(
                    "Pinned · {} at {}",
                    pin.path,
                    &pin.commit_id[..pin.commit_id.len().min(8)]
                );
                body = body.child(
                    div()
                        .bg(t.bg2)
                        .text_color(t.text2)
                        .py(px(6.))
                        .px(px(10.))
                        .child(truncated(label)),
                );
            }
            body = body.child(div().flex_1().min_h_0().overflow_hidden().child(
                match panel.comparison {
                    Some(true) => panel.comparison_view.clone().into_any_element(),
                    Some(false) => div().p(px(12.)).child("No differences").into_any_element(),
                    None => self.file_preview(cx),
                },
            ));
        }
        Some(
            v_flex()
                .size_full()
                .bg(t.bg1)
                .text_color(t.text1)
                .text_size(px(TEXT_S))
                .child(header)
                .child(
                    h_flex()
                        .items_stretch()
                        .flex_1()
                        .min_h_0()
                        .child(self.file_revisions(window, cx))
                        .child(body),
                )
                .into_any_element(),
        )
    }
}
