//! A native reader, deliberately independent of the diff hot path. All
//! decoding runs on the file worker. The UI asks only for visible rows.
use std::sync::Arc;

use gpui::{
    div, img, list, prelude::*, px, AnyElement, Context, FontWeight, ObjectFit, RenderImage,
};
use jiji_core::inspect::Version;

use super::WorkbenchView;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::{h_flex, selectable};

mod data;
mod markup;
mod picture;
#[cfg(test)]
mod tests;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_ROWS: usize = 20_000;
const MAX_BLOCK: usize = 8192;
const COLUMNS: usize = 4;

pub(super) enum Rich {
    Blocks(Blocks),
    Image(Arc<RenderImage>),
    Unavailable(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Style {
    #[default]
    Body,
    Title,
    Heading,
    Quote,
    Code,
    Meta,
    Warning,
    Error,
}

enum Row {
    Text(Style, String),
    Cells(Vec<String>),
}

#[derive(Default)]
pub(super) struct Blocks {
    rows: Vec<Row>,
    columns: usize,
    bytes: usize,
    truncated: bool,
}

impl Blocks {
    fn full(&self) -> bool {
        self.truncated || self.rows.len() >= MAX_ROWS || self.bytes >= MAX_BYTES * 2
    }

    fn push(&mut self, style: Style, text: &str) {
        let mut text = if style == Style::Code {
            text.trim_end_matches('\n')
        } else {
            text.trim()
        };
        while !text.is_empty() {
            if self.full() {
                self.truncated = true;
                break;
            }
            let end = text.floor_char_boundary(MAX_BLOCK);
            self.bytes += end;
            self.rows.push(Row::Text(style, text[..end].to_owned()));
            text = &text[end..];
        }
    }

    fn finish(mut self) -> Rich {
        if self.truncated {
            self.rows.push(Row::Text(
                Style::Warning,
                "Preview truncated. Open Source to read the original file.".into(),
            ));
        }
        if self.rows.is_empty() {
            Rich::Unavailable("No readable content in this preview.")
        } else {
            Rich::Blocks(self)
        }
    }
}

impl Rich {
    pub(super) fn read(file: &Version) -> Option<Self> {
        if file.absent || file.conflict || file.bytes.is_empty() {
            return None;
        }
        let ext = file.key.path.rsplit_once('.')?.1.to_ascii_lowercase();
        let ext = ext.as_str();
        let bytes = &file.bytes[..];
        if matches!(
            ext,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "svg"
        ) {
            return Some(match picture::read(bytes, ext == "svg") {
                Some(image) => Self::Image(image),
                None => Self::Unavailable("Unsupported, oversized or invalid image."),
            });
        }
        if !matches!(
            ext,
            "md" | "markdown"
                | "mdown"
                | "htm"
                | "html"
                | "csv"
                | "tsv"
                | "ipynb"
                | "sarif"
                | "plist"
        ) && !file.key.path.ends_with(".sarif.json")
        {
            return None;
        }
        if bytes.len() > MAX_BYTES {
            // Go straight to the virtual source reader for oversized text.
            return None;
        }
        let mut blocks = Blocks::default();
        let valid = if ext == "plist" {
            data::plist(&mut blocks, bytes).is_some()
        } else {
            let text = file.text()?.trim_start_matches('\u{feff}');
            match ext {
                "md" | "markdown" | "mdown" => {
                    markup::markdown(&mut blocks, text);
                    true
                }
                "htm" | "html" => {
                    markup::html(&mut blocks, text);
                    true
                }
                "csv" | "tsv" => {
                    data::csv(&mut blocks, text, if ext == "csv" { b',' } else { b'\t' }).is_some()
                }
                "ipynb" => data::notebook(&mut blocks, text).is_some(),
                _ => data::sarif(&mut blocks, text).is_some(),
            }
        };
        Some(if valid {
            blocks.finish()
        } else {
            Self::Unavailable("Could not read this format.")
        })
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Blocks(b) => b.rows.len(),
            _ => 0,
        }
    }

    pub(super) fn columns(&self) -> usize {
        match self {
            Self::Blocks(b) => b.columns,
            _ => 0,
        }
    }

    pub(super) fn can_page(&self) -> bool {
        self.columns() > COLUMNS
    }

    pub(super) fn pages(&self) -> usize {
        self.columns().div_ceil(COLUMNS)
    }

    pub(super) fn view(&self, this: &WorkbenchView, cx: &Context<WorkbenchView>) -> AnyElement {
        match self {
            Self::Unavailable(msg) => div()
                .p(px(14.))
                .text_color(theme(cx).text2)
                .child(*msg)
                .into_any_element(),
            Self::Image(image) => div()
                .size_full()
                .p(px(12.))
                .child(
                    img(image.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element(),
            Self::Blocks(_) => list(
                this.file_panel.rich_scroll.clone(),
                cx.processor(|this, n, _, cx| {
                    let panel = &this.file_panel;
                    let Some(Self::Blocks(blocks)) =
                        panel.preview.as_ref().and_then(|p| p.rich.as_ref())
                    else {
                        return div().into_any_element();
                    };
                    let t = theme(cx);
                    match blocks.rows.get(n) {
                        Some(Row::Text(style, text)) => {
                            let row = div().w_full().px(px(16.)).py(px(5.)).text_size(px(14.));
                            let row = match style {
                                Style::Title => row
                                    .text_size(px(22.))
                                    .font_weight(FontWeight::BOLD)
                                    .pt(px(16.)),
                                Style::Heading => row
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .pt(px(14.)),
                                Style::Quote => row
                                    .bg(t.bg2)
                                    .border_l_2()
                                    .border_color(t.accent_strong)
                                    .text_color(t.text2),
                                Style::Code => row
                                    .bg(t.bg2)
                                    .font_family(t.mono.clone())
                                    .text_size(px(TEXT_S)),
                                Style::Meta => row
                                    .text_color(t.accent_strong)
                                    .text_size(px(TEXT_XS))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .pt(px(11.)),
                                Style::Error => {
                                    row.text_color(t.danger).font_weight(FontWeight::SEMIBOLD)
                                }
                                Style::Warning => {
                                    row.text_color(t.warn).font_weight(FontWeight::SEMIBOLD)
                                }
                                Style::Body => row,
                            };
                            row.child(selectable(("read-block", n), text.clone()).wrap())
                                .into_any_element()
                        }
                        Some(Row::Cells(cells)) => {
                            let mut row = h_flex()
                                .items_stretch()
                                .w_full()
                                .border_b_1()
                                .border_color(t.border1)
                                .when(n % 2 == 0, |row| row.bg(t.bg2))
                                .when(n == 0, |row| row.font_weight(FontWeight::SEMIBOLD));
                            let first = panel.column_page * COLUMNS;
                            for col in first..(first + COLUMNS).min(blocks.columns) {
                                let text = cells.get(col).cloned().unwrap_or_default();
                                row = row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .p(px(6.))
                                        .min_h(px(25.))
                                        .border_r_1()
                                        .border_color(t.border1)
                                        .child(
                                            selectable(
                                                ("read-cell", n * blocks.columns + col),
                                                text,
                                            )
                                            .wrap(),
                                        ),
                                );
                            }
                            row.into_any_element()
                        }
                        None => div().into_any_element(),
                    }
                }),
            )
            .size_full()
            .into_any_element(),
        }
    }
}
