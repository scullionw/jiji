//! Contents of one virtual file-tree row. The parent is the entire hit
//! target and accessibility node. Its guides, icon, name, badges and
//! statistics share a baseline and available width, so measure them once.

use std::sync::Arc;

use gpui::{
    canvas, fill, font, point, prelude::*, px, size, App, Bounds, Font, FontWeight, Hsla, Pixels,
    ShapedLine, TextAlign, Window,
};
use jiji_core::snapshot::FileStatus;

use super::{file_glyph, paint_stat, shape_label, status_glyph, IconName};
use crate::logic::text::file_name_parts;
use crate::logic::tree::TreeRow;
use crate::theme::{theme, FONT_UI, TEXT_S, TEXT_XS};

pub struct TreeLine {
    pub rows: Arc<Vec<TreeRow>>,
    pub index: usize,
    pub selected: bool,
    pub counts: bool,
    pub open: bool,
    pub totals: bool,
    pub badge: Option<IconName>,
}

pub fn tree_line(line: TreeLine) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| line.paint(bounds, window, cx),
    )
    .size_full()
}

impl TreeLine {
    fn paint(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let row = &self.rows[self.index];
        let t = theme(cx);
        let mono = font(t.mono.clone());
        let cy = bounds.center().y;
        let draw = |line: &ShapedLine, x, window: &mut Window, cx: &mut App| {
            let origin = point(x, bounds.top());
            let _ = line.paint(
                origin,
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        };
        let icon = |glyph: IconName, x, width: f32, color, window: &mut Window, cx: &App| {
            let rect = Bounds::new(point(x, cy - px(width / 2.)), size(px(width), px(width)));
            let _ = window.paint_svg(rect, glyph.path(), None, Default::default(), color, cx);
        };

        // Work backwards from the right edge. Give every file the same
        // stats column, including binary files and ones awaiting counts.
        let mut right = bounds.right();
        let stat = match row {
            TreeRow::File(f) => Some((f.added, f.removed)),
            TreeRow::Dir(d) if !self.open && self.totals => Some((d.added, d.removed)),
            _ => None,
        };
        if let Some((added, removed)) = stat {
            right -= px(29.);
            if added > 0 || removed > 0 {
                paint_stat(
                    added,
                    removed,
                    point(right, cy - px(2.5)),
                    5.,
                    1.,
                    &t,
                    window,
                );
                if self.counts {
                    for (n, sign, color) in [(removed, "−", t.del_fg), (added, "+", t.add_fg)] {
                        if n > 0 {
                            let line =
                                shape_label(format!("{sign}{n}"), &mono, TEXT_XS, color, window);
                            right -= px(6.) + line.width;
                            draw(&line, right, window, cx);
                        }
                    }
                }
            }
            right -= px(8.);
        }

        let (name, glyph, hue, color, weight, conflict, gone) = match row {
            TreeRow::Dir(d) => {
                if !self.open {
                    let count =
                        shape_label(d.file_count.to_string(), &mono, TEXT_XS, t.text3, window);
                    right -= count.width;
                    draw(&count, right, window, cx);
                    right -= px(8.);
                }
                let glyph = if self.open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                };
                (
                    d.label.as_str(),
                    glyph,
                    t.text3,
                    t.text2,
                    FontWeight::MEDIUM,
                    !self.open && d.has_conflict,
                    false,
                )
            }
            TreeRow::File(f) => {
                if f.status != FileStatus::Modified {
                    let (letter, ink) = status_glyph(f.status, &t);
                    let bold = Font {
                        weight: FontWeight::SEMIBOLD,
                        ..mono
                    };
                    let mark = shape_label(letter, &bold, TEXT_XS, ink, window);
                    right -= mark.width;
                    draw(&mark, right, window, cx);
                    right -= px(8.);
                }
                let (glyph, hue) = file_glyph(&f.name);
                let gone = f.status == FileStatus::Removed;
                let weight = if self.selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                };
                (
                    f.name.as_str(),
                    glyph,
                    t.file_hue(hue),
                    if gone { t.text3 } else { t.text1 },
                    weight,
                    f.has_conflict,
                    gone,
                )
            }
        };

        let badges =
            px(if self.badge.is_some() { 16. } else { 0. } + if conflict { 11. } else { 0. });
        // Each ancestor threads one hairline under the chevron above it.
        // Keep room for at least the beginning of the name and a suffix.
        let mut x = bounds.left();
        for _ in 0..row.depth() {
            if right - x - badges < px(92.) {
                break;
            }
            let guide = Bounds::new(
                point(x + px(6.5), bounds.top()),
                size(px(1.), bounds.size.height),
            );
            window.paint_quad(fill(guide, t.border2));
            x += px(14.);
        }
        if matches!(row, TreeRow::Dir(_)) {
            icon(glyph, x + px(1.5), 11., hue, window, cx);
        } else {
            icon(glyph, x, 14., hue, window, cx);
        }
        x += px(19.);
        let face = Font {
            weight,
            ..font(FONT_UI)
        };
        let available = right - x - badges;
        if let Some(line) = fit(
            name,
            matches!(row, TreeRow::File(_)),
            available,
            &face,
            color,
            window,
        ) {
            draw(&line, x, window, cx);
            if gone {
                let strike = Bounds::new(point(x, cy), size(line.width, px(1.)));
                window.paint_quad(fill(strike, color));
            }
            x += line.width;
        }
        if let Some(badge) = self.badge {
            icon(
                badge,
                x + px(3.),
                13.,
                if badge == IconName::Check {
                    t.ok
                } else {
                    t.warn
                },
                window,
                cx,
            );
            x += px(16.);
        }
        if conflict {
            let dot = Bounds::new(point(x + px(6.), cy - px(2.5)), size(px(5.), px(5.)));
            window.paint_quad(fill(dot, t.danger).corner_radii(px(2.5)));
        }
    }
}

/// The common case shapes one string. Only a clipped file needs to
/// measure its suffix separately. Never cut inside a UTF-8 character.
fn fit(
    name: &str,
    file: bool,
    width: Pixels,
    face: &Font,
    ink: Hsla,
    window: &Window,
) -> Option<ShapedLine> {
    let shape = |s: String| shape_label(s, face, TEXT_S, ink, window);
    let full = shape(name.to_owned());
    if full.width <= width {
        return Some(full);
    }
    let (stem, suffix) = if file {
        file_name_parts(name)
    } else {
        (name, "")
    };
    let tail = shape(format!("…{suffix}"));
    if tail.width >= width {
        let ellipsis = shape("…".to_owned());
        return (ellipsis.width <= width).then_some(ellipsis);
    }
    let end = full
        .index_for_x(width - tail.width)
        .unwrap_or(stem.len())
        .min(stem.len());
    let prefix = stem[..stem.floor_char_boundary(end)].trim_end();
    let line = shape(format!("{prefix}…{suffix}"));
    Some(if line.width <= width { line } else { tail })
}
