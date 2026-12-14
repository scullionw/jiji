//! A compact history row with no interactive labels. Its parent owns
//! keyboard focus, dragging, the tooltip and the accessibility node.
use gpui::{
    canvas, font, point, prelude::*, px, App, Bounds, Font, FontWeight, Hsla, Pixels, ShapedLine,
    TextAlign, Window,
};

use super::{label::Face, shape_label, tabular_features};
use crate::theme::{theme, FONT_UI, TEXT_M, TEXT_S, TEXT_XS};

pub struct GraphLine {
    pub prefix: String,
    pub suffix: String,
    pub prefix_color: Hsla,
    pub title: String,
    pub title_color: Hsla,
    pub author: Option<String>,
    pub age: String,
    pub gap: f32,
}

impl GraphLine {
    /// The row height is fixed, so the text and its constraints can be
    /// painted in one pass without a separate layout node for each part.
    pub fn element(self) -> impl IntoElement {
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| self.paint(bounds, window, cx),
        )
        .flex_1()
        .min_w_0()
        .h_full()
    }

    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let t = theme(cx);
        let gap = px(self.gap);
        let ui = font(FONT_UI);
        let mono = font(t.mono.clone());
        let bold = Font {
            weight: FontWeight::BOLD,
            ..mono.clone()
        };
        let numbers = Font {
            features: tabular_features(),
            ..ui.clone()
        };
        let prefix = shape_label(self.prefix, &bold, TEXT_S, self.prefix_color, window);
        let suffix = shape_label(self.suffix, &mono, TEXT_S, t.text3, window);
        let age = shape_label(self.age, &numbers, TEXT_XS, t.text3, window);
        let draw = |line: &ShapedLine, x: Pixels, window: &mut Window, cx: &mut App| {
            let _ = line.paint(
                point(x, bounds.top()),
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        };
        let mut left = bounds.left();
        draw(&prefix, left, window, cx);
        left += prefix.width.ceil();
        draw(&suffix, left, window, cx);
        left += suffix.width.ceil() + gap;
        draw(&age, bounds.right() - age.width.ceil(), window, cx);

        let fit = |text: String, size, ink, width, window: &Window| {
            let face = Face {
                font: ui.clone(),
                font_size: px(size),
                line_height: bounds.size.height,
            };
            let line = shape_label(text, &ui, size, ink, window);
            face.clipped(
                &line.text,
                &line,
                width,
                &[face.run(line.text.len(), ink)],
                window,
            )
            .unwrap_or(line)
        };
        let mut right = bounds.right() - age.width.ceil().max(px(24.));
        if let Some(name) = self.author {
            let author = fit(name, TEXT_XS, t.text3, px(76.), window);
            right -= gap + author.width.ceil();
            draw(&author, right, window, cx);
        }
        // Compact rows keep two gaps around the empty ref column.
        let width = right - gap * 2. - left;
        if width > px(0.) {
            let title = fit(self.title, TEXT_M, self.title_color, width, window);
            if title.width <= width + px(0.5) {
                draw(&title, left, window, cx);
            }
        }
    }
}
