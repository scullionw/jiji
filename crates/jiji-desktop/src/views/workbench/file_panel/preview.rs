use gpui::{div, list, prelude::*, px, AnyElement, Context, FontWeight};
use jiji_core::inspect::Version;
use std::ops::Range;

use super::{rich::Rich, WorkbenchView};
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::{h_flex, selectable};

// Keep the original bytes once. A large source view retains only line
// offsets and creates elements for rows in the viewport.
pub(super) struct Preview {
    lines: Vec<(Option<usize>, Range<usize>)>,
    pub(super) rich: Option<Rich>,
    truncated: bool,
}

impl Preview {
    pub(super) fn build(file: &Version) -> Self {
        let mut lines = Vec::new();
        let mut offset = 0;
        let mut truncated = false;
        if let Some(text) = file.text() {
            'rows: for (number, line) in text.split_inclusive('\n').enumerate() {
                let mut rest = line.trim_end_matches(['\r', '\n']);
                let mut start = offset;
                loop {
                    if lines.len() == 100_000 {
                        truncated = true;
                        break 'rows;
                    }
                    let n = rest.floor_char_boundary(4096);
                    lines.push(((start == offset).then_some(number + 1), start..start + n));
                    if n == rest.len() {
                        break;
                    }
                    start += n;
                    rest = &rest[n..];
                }
                offset += line.len();
            }
        }
        Self {
            lines,
            truncated,
            rich: Rich::read(file),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.lines.len() + usize::from(self.truncated)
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
        if let Some(rich) = preview
            .rich
            .as_ref()
            .filter(|_| !panel.show_source || preview.lines.is_empty())
        {
            return rich.view(self, cx);
        }
        if preview.lines.is_empty() {
            return note("Binary file. Pin a revision to compare it.");
        }
        list(
            panel.scroll.clone(),
            cx.processor(|this, n: usize, _, cx| {
                let t = theme(cx);
                let (Some(preview), Some(file)) =
                    (&this.file_panel.preview, &this.file_panel.selected)
                else {
                    return div().into_any_element();
                };
                let row = h_flex()
                    .items_start()
                    .min_h(px(19.))
                    .w_full()
                    .font_family(t.mono.clone())
                    .text_size(px(TEXT_S));
                if let Some((number, bytes)) = preview.lines.get(n) {
                    let line = String::from_utf8_lossy(&file.bytes[bytes.clone()]).into_owned();
                    row.child(
                        div()
                            .w(px(56.))
                            .flex_shrink_0()
                            .pr(px(10.))
                            .text_right()
                            .text_color(t.text3)
                            .text_size(px(TEXT_XS))
                            .child(number.map(|n| n.to_string()).unwrap_or_default()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .pr(px(8.))
                            .child(selectable(("preview-line", n), line).wrap()),
                    )
                    .into_any_element()
                } else {
                    row.font_weight(FontWeight::MEDIUM)
                        .text_color(t.warn)
                        .child("Preview ends at 100,000 rows.")
                        .into_any_element()
                }
            }),
        )
        .size_full()
        .into_any_element()
    }
}
