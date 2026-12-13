use gpui::{div, prelude::*, px, uniform_list, AnyElement, Context, FontWeight};
use jiji_core::inspect::Version;
use std::ops::Range;

use super::WorkbenchView;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::{h_flex, selectable, vertical_only};

// Keep the original bytes once. A large source view retains only line
// offsets and creates elements for rows in the viewport.
pub(super) struct Preview {
    lines: Vec<Range<usize>>,
    truncated: bool,
}

impl Preview {
    pub(super) fn build(file: &Version) -> Self {
        let mut lines = Vec::new();
        let mut offset = 0;
        let mut truncated = false;
        if let Some(text) = file.text() {
            for line in text.split_inclusive('\n') {
                if lines.len() == 100_000 {
                    truncated = true;
                    break;
                }
                let end = offset + line.trim_end_matches(['\r', '\n']).len();
                lines.push(offset..end);
                offset += line.len();
            }
        }
        Self { lines, truncated }
    }
}

impl WorkbenchView {
    pub(super) fn file_preview(&self, cx: &Context<Self>) -> AnyElement {
        let panel = &self.file_panel;
        let t = theme(cx);
        let note = |s: &str| {
            div()
                .p(px(14.))
                .text_size(px(TEXT_S))
                .text_color(t.text2)
                .child(s.to_owned())
                .into_any_element()
        };
        let Some((selected, preview)) = panel.selected.as_ref().zip(panel.preview.as_ref()) else {
            return note(if panel.error.is_some() {
                ""
            } else {
                "Reading file…"
            });
        };
        if selected.absent {
            return note(
                "The file is absent at this revision. Select an older version to read it.",
            );
        }
        if selected.bytes.is_empty() {
            return note("Empty file");
        }
        if preview.lines.is_empty() {
            return note("Binary file. Pin a revision to compare it.");
        }
        let count = preview.lines.len() + usize::from(preview.truncated);
        vertical_only(uniform_list(
            "file-source",
            count,
            cx.processor(|this, range: Range<usize>, _, cx| {
                let t = theme(cx);
                let (Some(preview), Some(file)) =
                    (&this.file_panel.preview, &this.file_panel.selected)
                else {
                    return vec![];
                };
                range
                    .map(|n| {
                        let mut row = h_flex()
                            .h(px(19.))
                            .w_full()
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_S));
                        if let Some(bytes) = preview.lines.get(n) {
                            let line =
                                String::from_utf8_lossy(&file.bytes[bytes.clone()]).to_string();
                            row = row
                                .child(
                                    div()
                                        .w(px(56.))
                                        .flex_shrink_0()
                                        .pr(px(10.))
                                        .text_right()
                                        .text_color(t.text3)
                                        .text_size(px(TEXT_XS))
                                        .child((n + 1).to_string()),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .overflow_hidden()
                                        .child(selectable(("preview-line", n), line)),
                                );
                        } else {
                            row = row
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.warn)
                                .child("Preview ends at 100,000 lines.");
                        }
                        row
                    })
                    .collect()
            }),
        ))
        .track_scroll(&panel.scroll)
        .size_full()
        .into_any_element()
    }
}
