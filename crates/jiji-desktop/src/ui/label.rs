//! Shrinkable labels. Report the natural size while layout probes a flex
//! row, then wrap or ellipsize only at the width the row actually grants.

use gpui::{
    point, px, size, App, AvailableSpace, Bounds, Element, ElementId, Font, GlobalElementId, Hsla,
    InspectorElementId, LayoutId, LineLayout, Pixels, ShapedLine, SharedString, Size, Style,
    TextAlign, TextRun, Window, WrappedLine,
};

pub struct Label {
    text: SharedString,
    wrap: bool,
}

pub fn truncated(text: impl Into<SharedString>) -> Label {
    Label {
        text: text.into(),
        wrap: false,
    }
}

pub fn wrapped(text: impl Into<SharedString>) -> Label {
    Label {
        text: text.into(),
        wrap: true,
    }
}

/// Hover can change the ink, but layout and paint must agree on the font.
#[derive(Clone)]
pub struct Face {
    pub(super) font: Font,
    pub(super) font_size: Pixels,
    pub(super) line_height: Pixels,
}

impl Face {
    pub(super) fn run(&self, len: usize, color: Hsla) -> TextRun {
        TextRun {
            len,
            font: self.font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }
    }

    fn paragraph(
        &self,
        text: &SharedString,
        color: Hsla,
        width: Option<Pixels>,
        window: &Window,
    ) -> Vec<WrappedLine> {
        window
            .text_system()
            .shape_text(
                text.clone(),
                self.font_size,
                &[self.run(text.len(), color)],
                width,
                None,
            )
            .map(|lines| lines.into_vec())
            .unwrap_or_default()
    }

    /// Preserve emphasis in the visible prefix. The ellipsis itself is
    /// plain and the original text remains available to selection.
    pub(super) fn clipped(
        &self,
        text: &str,
        layout: &LineLayout,
        width: Pixels,
        runs: &[TextRun],
        window: &Window,
    ) -> Option<ShapedLine> {
        if layout.width <= width + px(0.5) {
            return None;
        }
        let plain = self.run("…".len(), window.text_style().color);
        let shape = |s: SharedString, runs: &[TextRun]| {
            window
                .text_system()
                .shape_line(s, self.font_size, runs, None)
        };
        let ellipsis = shape("…".into(), std::slice::from_ref(&plain));
        if ellipsis.width >= width {
            return Some(ellipsis);
        }
        let end = layout
            .index_for_x(width - ellipsis.width)
            .unwrap_or(text.len());
        let kept = text[..text.floor_char_boundary(end)].trim_end();
        let mut runs = cut_runs(runs, kept.len());
        runs.push(plain);
        Some(shape(format!("{kept}…").into(), &runs))
    }
}

/// The first `cut` bytes of `runs`.
pub(super) fn cut_runs(runs: &[TextRun], cut: usize) -> Vec<TextRun> {
    let mut kept = Vec::new();
    let mut at = 0;
    for run in runs {
        if at >= cut {
            break;
        }
        kept.push(TextRun {
            len: run.len.min(cut - at),
            ..run.clone()
        });
        at += run.len;
    }
    kept
}

/// The box the shaped lines fill: the widest line, every line's height.
fn extent(lines: &[WrappedLine], line_height: Pixels) -> Size<Pixels> {
    lines.iter().fold(size(px(0.), px(0.)), |total, line| {
        let line = line.size(line_height);
        size(total.width.max(line.width), total.height + line.height)
    })
}

pub(super) fn measure(text: &SharedString, wrap: bool, window: &mut Window) -> (LayoutId, Face) {
    let text_style = window.text_style();
    let face = Face {
        font: text_style.font(),
        font_size: text_style.font_size.to_pixels(window.rem_size()),
        line_height: window.line_height(),
    };
    let mut style = Style {
        flex_shrink: 1.,
        ..Style::default()
    };
    style.min_size.width = px(0.).into();
    let height = face.line_height;
    if !wrap {
        let full = window
            .text_system()
            .shape_line(
                text.clone(),
                face.font_size,
                &[text_style.to_run(text.len())],
                None,
            )
            .width
            .ceil();
        let id = window.request_measured_layout(style, move |known, _, _, _| {
            size(known.width.unwrap_or(full), height)
        });
        return (id, face);
    }
    let color = text_style.color;
    let natural = extent(&face.paragraph(text, color, None, window), height);
    let natural = size(natural.width.ceil(), natural.height.max(height));
    let (text, measured) = (text.clone(), face.clone());
    let id = window.request_measured_layout(style, move |known, available, window, _| {
        let width = known.width.or(match available.width {
            AvailableSpace::Definite(width) => Some(width),
            _ => None,
        });
        // Very narrow widths are probes. Returning a one-character-wide
        // paragraph here would permanently stretch the parent row.
        if let Some(width) = width.filter(|&w| w >= px(120.) && w < natural.width) {
            let lines = measured.paragraph(&text, color, Some(width), window);
            size(width, extent(&lines, height).height)
        } else {
            size(known.width.unwrap_or(natural.width), natural.height)
        }
    });
    (id, face)
}

impl Element for Label {
    type RequestLayoutState = Face;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        measure(&self.text, self.wrap, window)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        face: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let color = window.text_style().color;
        let width = bounds.size.width;
        if !self.wrap {
            let runs = [face.run(self.text.len(), color)];
            let full =
                window
                    .text_system()
                    .shape_line(self.text.clone(), face.font_size, &runs, None);
            let cut = face.clipped(&self.text, &full, width, &runs, window);
            let line = cut.as_ref().unwrap_or(&full);
            if line.width <= width + px(0.5) {
                let _ = line.paint(
                    bounds.origin,
                    face.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            return;
        }
        let mut top = bounds.top();
        for line in face.paragraph(&self.text, color, Some(width), window) {
            let _ = line.paint(
                point(bounds.left(), top),
                face.line_height,
                TextAlign::Left,
                Some(bounds),
                window,
                cx,
            );
            top += line.size(face.line_height).height;
        }
    }
}
