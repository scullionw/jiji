//! A GPUI shaped line holds inline decoration runs. Copying it on each
//! paint or moving hundreds of them when a hash table grows is expensive.
//! Borrow boxed lines, and keep just a couple of small recent viewports.

use super::*;
use std::sync::Weak;

/// Keep long, unwrapped fixed-pitch lines in small overlapping windows.
/// The byte and column indices coincide only for ASCII after tab expansion.
/// GPUI shapes wrapped and multi-byte text as before, with its own glyph
/// widths and cluster boundaries. Overscan keeps ligatures at a window
/// edge outside the viewport and shares shapes during short pans.
pub(super) fn visible_span(
    line: &crate::diff::model::Line,
    span: Range<usize>,
    pan: f32,
    width: f32,
    ch: f32,
) -> (Range<usize>, f32) {
    const STEP: usize = 128;
    if span.len() <= 2048
        || span.len() != line.text.len()
        || line.text.len() != line.cols as usize
        || ch <= 0.
    {
        return (span, -pan);
    }
    let from = ((pan / ch) as usize / STEP).saturating_sub(1) * STEP;
    let until = (((pan + width) / ch).ceil() as usize).next_multiple_of(STEP) + STEP;
    let from = from.min(span.end);
    (from..until.min(span.end), from as f32 * ch - pan)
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
