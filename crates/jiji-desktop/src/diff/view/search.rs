//! A match is stable across page replacements by (file, occurrence).
//! Only the on-screen page needs text ranges. Store one cumulative count
//! per file for stepping through a whole change, even with a common query.

use std::sync::atomic::{AtomicBool, Ordering};
use jiji_core::snapshot::FileDiffContent;
use super::*;

#[derive(Default)]
pub(super) struct Search {
    running: Option<Arc<AtomicBool>>,
    partial: bool,
    offsets: Vec<usize>,
    selected: usize,
    waiting: bool,
}

impl Drop for Search {
    fn drop(&mut self) {
        if let Some(stop) = &self.running {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

fn incomplete(content: &FileDiffContent) -> bool {
    matches!(
        content,
        FileDiffContent::Omitted
            | FileDiffContent::TooLarge
            | FileDiffContent::Text {
                truncated: true,
                ..
            }
            | FileDiffContent::Conflict {
                truncated: true,
                ..
            }
    )
}

impl Search {
    fn position(&self) -> Option<(usize, usize)> {
        let count = *self.offsets.last()?;
        (count > 0).then_some((self.selected, count))
    }

    fn target(&self) -> Option<(usize, usize)> {
        let (at, _) = self.position()?;
        let file = self.offsets.partition_point(|&n| n <= at) - 1;
        Some((file, at - self.offsets[file]))
    }
}

impl DiffSurface {
    pub fn search_status(&self) -> Option<&'static str> {
        if self.search.running.is_some() {
            Some("Searching other files…")
        } else if self.search.partial {
            Some("Some files exceed the preview limit or could not be searched.")
        } else {
            None
        }
    }

    fn local_target(&self) -> Option<(usize, usize)> {
        let file = self.find.get(self.find_current)?.file;
        Some((
            file,
            self.find_current - self.find.partition_point(|m| m.file < file),
        ))
    }

    fn local_index(&self, file: usize, n: usize) -> Option<usize> {
        let at = self.find.partition_point(|m| m.file < file) + n;
        (self.find.get(at)?.file == file).then_some(at)
    }

    pub(super) fn refreshed_matches(&mut self, cx: &mut Context<Self>) {
        let was = self.search.target().or_else(|| self.local_target());
        self.find = find_in_doc(&self.doc, &self.query);
        self.find_current = was
            .and_then(|(file, n)| self.local_index(file, n))
            .unwrap_or(if self.search.position().is_some() {
                usize::MAX
            } else {
                0
            });
        if self.search.waiting && self.find_current < self.find.len() {
            self.search.waiting = false;
            self.reveal_match(cx);
        }
    }

    /// Jump to the file immediately. Finish the line jump as soon as its
    /// page lands, without stepping through intermediate pages.
    fn reveal_indexed(&mut self, cx: &mut Context<Self>) {
        let Some((file, n)) = self.search.target() else {
            return;
        };
        self.search.waiting = false;
        if let Some(at) = self.local_index(file, n) {
            self.find_current = at;
            self.reveal_match(cx);
        } else {
            self.find_current = usize::MAX;
            self.search.waiting = true;
            self.scroll_to_file(file, cx);
            cx.emit(DiffEvent::ActiveFile(file));
        }
    }

    pub(super) fn indexed_step(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some((at, total)) = self.search.position() else {
            return false;
        };
        self.search.selected = (at as isize + delta).rem_euclid(total as isize) as usize;
        self.reveal_indexed(cx);
        true
    }

    pub(super) fn indexed_position(&self) -> Option<(usize, usize)> {
        self.search.position()
    }

    pub(super) fn search_other_pages(&mut self, cx: &mut Context<Self>) {
        self.search = Search::default();
        if self.find_current >= self.find.len() {
            self.find_current = 0;
        }
        if self.query.is_empty() {
            return;
        }
        let (Some(source), Some(page)) = (&self.source, &self.page) else {
            return;
        };
        if page.reader.renames_pending() {
            return;
        }
        let mut others = Vec::new();
        for (i, f) in source.files.iter().enumerate() {
            if matches!(f.content, FileDiffContent::Omitted) {
                others.push(i);
            } else if incomplete(&f.content) {
                self.search.partial = true;
            }
        }
        if others.is_empty() {
            return;
        }
        let reader = page.reader.clone();
        let query = self.query.clone();
        let expansion = self.expansion.clone();
        let mut counts = vec![0usize; source.files.len()];
        for m in &self.find {
            counts[m.file] += 1;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.search.running = Some(stop.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(70))
                .await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let cancel = stop.clone();
            let result = cx
                .background_spawn(async move {
                    let mut partial = false;
                    for index in others {
                        if cancel.load(Ordering::Relaxed) {
                            return None;
                        }
                        let Ok(file) = reader.file(index, false) else {
                            partial = true;
                            continue;
                        };
                        partial |= incomplete(&file.content);
                        // Build and discard at most one additional file at once.
                        let visible: Expansion = expansion
                            .iter()
                            .filter_map(|(&(i, gap), &lines)| {
                                (i == index).then_some(((0, gap), lines))
                            })
                            .collect();
                        let single = ChangeDiff {
                            id: String::new(),
                            from: None,
                            files: vec![file],
                            truncated: false,
                        };
                        let doc = DiffDoc::expanded(&single, &visible, false);
                        counts[index] = find_in_doc(&doc, &query).len();
                    }
                    let mut offsets = Vec::with_capacity(counts.len() + 1);
                    offsets.push(0);
                    for n in counts {
                        offsets.push(offsets.last().unwrap() + n);
                    }
                    Some((offsets, partial))
                })
                .await;
            let Some((offsets, partial)) = result else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let current = this.local_target();
                this.search.running = None;
                this.search.partial |= partial;
                this.search.offsets = offsets;
                if let Some((file, n)) = current {
                    this.search.selected = this.search.offsets[file] + n;
                } else {
                    this.reveal_indexed(cx);
                }
                cx.emit(DiffEvent::FindProgress);
                cx.notify();
            });
        })
        .detach();
    }
}
