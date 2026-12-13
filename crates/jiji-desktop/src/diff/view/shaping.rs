//! A GPUI shaped line holds inline decoration runs. Copying it on each
//! paint or moving hundreds of them when a hash table grows is expensive.
//! Borrow boxed lines, and keep just a couple of small recent viewports.

use super::*;
use std::sync::Weak;

/// GPUI measures fallback fonts in pixels. For long Unicode lines,
/// interpolate the pan between two measured grapheme boundaries. The
/// leading edge at zero and trailing edge at maximum stay exact even
/// when the fallback font isn't a multiple of the code font's advance.
pub(super) enum Origin {
    Fixed(f32),
    Measured {
        left: usize,
        right: usize,
        fraction: f32,
        screen: f32,
    },
}

impl Origin {
    pub(super) fn x(&self, shape: &ShapedLine) -> f32 {
        match *self {
            Self::Fixed(x) => x,
            Self::Measured {
                left,
                right,
                fraction,
                screen,
            } => {
                let a = f32::from(shape.x_for_index(left));
                let b = f32::from(shape.x_for_index(right));
                screen - (a + fraction * (b - a))
            }
        }
    }
}

/// Shape a small area around the visible text. Overscan keeps ligatures
/// at a window edge outside the viewport and shares shapes during pans.
pub(super) fn visible_span(
    line: &crate::diff::model::Line,
    span: Range<usize>,
    pan: f32,
    width: f32,
    ch: f32,
) -> (Range<usize>, Origin) {
    const STEP: usize = 128;
    if span.len() != line.text.len() || ch <= 0. {
        return (span, Origin::Fixed(-pan));
    }
    if let Some(map) = &line.columns {
        let stops = &map.stops;
        let visible = (width - CODE_PAD_L - CODE_PAD_R).max(1.);
        let total = line.cols as f32 * ch;
        if total <= visible {
            return (span, Origin::Fixed(-pan));
        }
        if pan >= total {
            return (span.end..span.end, Origin::Fixed(-pan));
        }
        // Keep the cursor's anchor at the same fraction of the column
        // as the thumb is along its track. Beyond a shorter cell's end
        // keep sliding it with the rest of the file.
        let ratio = (pan / (total - visible)).min(1.);
        let col = ratio * line.cols as f32;
        let hi = stops
            .partition_point(|stop| (stop.col as f32) < col)
            .clamp(1, stops.len() - 1);
        let (left, right) = (stops[hi - 1], stops[hi]);
        let from = stops
            .partition_point(|p| p.col as f32 * ch < pan)
            .saturating_sub(3);
        let until =
            (stops.partition_point(|p| p.col as f32 * ch < pan + width) + 2).min(stops.len() - 1);
        let start = stops[from].byte;
        return (
            start as usize..stops[until].byte as usize,
            Origin::Measured {
                left: (left.byte - start) as usize,
                right: (right.byte - start) as usize,
                fraction: (col - left.col as f32) / (right.col - left.col) as f32,
                screen: col * ch - pan,
            },
        );
    }
    if span.len() <= 2048 {
        return (span, Origin::Fixed(-pan));
    }
    let from = ((pan / ch) as usize / STEP).saturating_sub(1) * STEP;
    let until = (((pan + width) / ch).ceil() as usize).next_multiple_of(STEP) + STEP;
    let from = from.min(span.end);
    (
        from..until.min(span.end),
        Origin::Fixed(from as f32 * ch - pan),
    )
}

impl Metrics {
    fn cluster_width(&mut self, cluster: &str) -> f32 {
        if cluster.len() == 1 {
            return self.ch;
        }
        if let Some(width) = self.advances.get(cluster) {
            return *width;
        }
        let run = TextRun {
            len: cluster.len(),
            font: self.code.clone(),
            color: self.theme.text1,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let width = f32::from(
            self.system
                .layout_line(cluster, px(self.size), &[run], None)
                .width,
        );
        if self.advances.len() < 16384 && cluster.len() <= 128 {
            self.advances.insert(cluster.into(), width);
        }
        width
    }
}

/// Break generated lines at the last whole grapheme that fits. Measure
/// joined clusters together. A family emoji occupies one glyph even if it
/// contains multiple full-width characters and zero-width joiners.
pub(super) fn long_wraps(
    line: &crate::diff::model::Line,
    width: f32,
    metrics: &mut Metrics,
) -> Wraps {
    let columns = ((width / metrics.ch) as usize).max(1);
    let Some(map) = &line.columns else {
        return Wraps::fixed(line.text.len(), columns);
    };
    let mut cuts = Vec::new();
    let mut used = 0.;
    for pair in map.stops.windows(2) {
        let base = pair[0].byte as usize;
        let end = pair[1].byte as usize;
        let text = &line.text[base..end];
        if text.is_ascii() {
            let room = (((width - used) / metrics.ch) as usize).max(usize::from(used == 0.));
            let mut next = base + room;
            if next < end {
                while next < end {
                    cuts.push(next);
                    next += columns;
                }
                used = (end + columns - next) as f32 * metrics.ch;
            } else {
                used += text.len() as f32 * metrics.ch;
            }
            continue;
        }
        let mut starts = text
            .char_indices()
            .map(|(i, _)| i)
            .filter(|i| !map.joined(base + i))
            .chain([text.len()]);
        let mut i = starts.next().unwrap();
        for next in starts {
            let advance = metrics.cluster_width(&text[i..next]);
            if used > 0. && used + advance > width {
                cuts.push(base + i);
                used = 0.;
            }
            used += advance;
            i = next;
        }
    }
    Wraps::Measured(cuts)
}

type Fragment = (LineId, usize, usize, bool);
struct Shape {
    line: ShapedLine,
    frame: u64,
    bytes: usize,
}

#[derive(Default)]
struct Lines {
    fragments: HashMap<Fragment, Box<Shape>>,
    bytes: usize,
}

const RECENT_BYTES: usize = 768 * 1024;
const SCROLL_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Shapes {
    frame: u64,
    active: Lines,
    recent: Vec<(Weak<DiffDoc>, Lines)>,
}

impl Shapes {
    pub(super) fn clear(&mut self) {
        self.active = Lines::default();
        self.recent.clear();
    }

    pub(super) fn switch(&mut self, old: &Arc<DiffDoc>, new: &Arc<DiffDoc>) {
        if Arc::ptr_eq(old, new) {
            return;
        }
        self.recent.retain(|(doc, _)| doc.strong_count() > 0);
        let target = Arc::downgrade(new);
        let restored = self
            .recent
            .iter()
            .position(|(doc, _)| doc.ptr_eq(&target))
            .map(|i| self.recent.remove(i).1)
            .unwrap_or_default();
        let previous = std::mem::replace(&mut self.active, restored);
        // Never pin an evicted document, a long line, or the scrollback of
        // a large diff. These limits cover both inline styles and glyphs.
        if previous.bytes > 0 && previous.bytes <= RECENT_BYTES {
            self.recent.insert(0, (Arc::downgrade(old), previous));
            self.recent.truncate(2);
        }
    }

    /// Retain at least the visible fragments. Pruning by line number
    /// alone would keep an entire multi-megabyte wrapped line resident.
    pub(super) fn finish_frame(&mut self) {
        if self.active.bytes > SCROLL_BYTES {
            self.active.fragments.retain(|_, shape| {
                if shape.frame == self.frame {
                    return true;
                }
                self.active.bytes -= shape.bytes;
                false
            });
        }
        self.frame = self.frame.wrapping_add(1);
    }

    pub(super) fn code(
        &mut self,
        doc: &DiffDoc,
        id: LineId,
        range: Range<usize>,
        metrics: &Metrics,
        theme: &Theme,
        window: &Window,
    ) -> &ShapedLine {
        let line = &doc.lines[id as usize];
        let marks = doc.marks(id);
        // Each line's marks are published once. A background highlight
        // that finishes off-screen must also invalidate its plain shape.
        // Include both ends because wrapping can change at the same start.
        let key = (id, range.start, range.end, !marks.is_empty());
        let cached = self.active.fragments.entry(key).or_insert_with(|| {
            let len = range.len();
            let run = |len: usize, class: Option<Syn>| {
                let mut font = metrics.code.clone();
                match class {
                    Some(Syn::Comment | Syn::Em) => font.style = FontStyle::Italic,
                    Some(Syn::Heading | Syn::Strong) => font.weight = FontWeight::SEMIBOLD,
                    _ => {}
                }
                TextRun {
                    len,
                    font,
                    color: class
                        .and_then(|class| theme.syn(class))
                        .unwrap_or(theme.text1),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }
            };
            let mut runs = Vec::with_capacity((marks.len() * 2 + 1).min(128));
            let mut at = 0;
            let first = marks.partition_point(|m| m.range.end as usize <= range.start);
            for mark in &marks[first..] {
                if mark.range.start as usize >= range.end {
                    break;
                }
                let (start, end) = (
                    (mark.range.start as usize).saturating_sub(range.start),
                    (mark.range.end as usize).min(range.end) - range.start,
                );
                if start < at || end <= start {
                    continue;
                }
                if start > at {
                    runs.push(run(start - at, None));
                }
                runs.push(run(end - start, Some(mark.class)));
                at = end;
            }
            if at < len {
                runs.push(run(len - at, None));
            }
            let text = if range.len() == line.text.len() {
                line.text.clone()
            } else {
                line.text[range].to_owned().into()
            };
            // Budget glyphs and extra syntax runs as well as GPUI's inline
            // styles. The layout and string may be shared elsewhere.
            let bytes = size_of::<Shape>() + text.len() * 32 + runs.len().saturating_sub(32) * 128;
            self.active.bytes += bytes;
            Box::new(Shape {
                line: window
                    .text_system()
                    .shape_line(text, px(metrics.size), &runs, None),
                frame: self.frame,
                bytes,
            })
        });
        cached.frame = self.frame;
        &cached.line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remember(shapes: &mut Shapes, start: usize, bytes: usize) {
        let shape = Shape {
            line: ShapedLine::default(),
            frame: shapes.frame,
            bytes,
        };
        shapes
            .active
            .fragments
            .insert((0, start, start + 10, false), Box::new(shape));
        shapes.active.bytes += bytes;
    }

    #[test]
    fn restores_only_the_same_document_and_forgets_evicted_documents() {
        let mut shapes = Shapes::default();
        let (a, b, c) = (
            Arc::new(DiffDoc::empty()),
            Arc::new(DiffDoc::empty()),
            Arc::new(DiffDoc::empty()),
        );
        remember(&mut shapes, 0, 160);
        shapes.switch(&a, &b);
        assert_eq!(shapes.active.bytes, 0);
        remember(&mut shapes, 0, 320);
        shapes.switch(&b, &a);
        assert_eq!(shapes.active.bytes, 160);
        drop(b);
        shapes.switch(&a, &c);
        assert_eq!(Arc::strong_count(&a), 1);
        assert_eq!(shapes.recent.len(), 1);
        remember(&mut shapes, 0, RECENT_BYTES + 1);
        shapes.switch(&c, &a);
        assert!(shapes.recent.is_empty());
        shapes.clear();
        assert_eq!(shapes.active.bytes, 0);
    }

    #[test]
    fn prunes_old_wrapped_fragments_even_on_the_same_line() {
        let mut shapes = Shapes::default();
        remember(&mut shapes, 0, SCROLL_BYTES);
        shapes.finish_frame();
        remember(&mut shapes, 10, 200);
        shapes.finish_frame();
        assert_eq!(shapes.active.bytes, 200);
        assert!(shapes.active.fragments.contains_key(&(0, 10, 20, false)));
    }
}
