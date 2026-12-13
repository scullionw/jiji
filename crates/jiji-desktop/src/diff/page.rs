//! Content windows for a continuous diff. Every path always has a header.
//! Budgeted reads materialize hunks near the reader on the background pool.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use jiji_core::reader::Reader;
use jiji_core::snapshot::{ChangeDiff, FileDiffContent};
use jiji_core::BackendError;

use super::model::{Expansion, Prepared};

const INLINE_FILES: usize = 8;
const WINDOW: usize = 128;
const BEFORE: usize = 24;

#[derive(Clone)]
pub struct Page {
    pub reader: Arc<dyn Reader>,
    pub preview: bool,
    pub expanded: Option<usize>,
}

impl Page {
    /// Preloads for neighboring changes stop here. In a file-heavy change
    /// the first header and hunk are useful before the rest of the page.
    pub fn first(reader: Arc<dyn Reader>) -> Result<Prepared, BackendError> {
        let count = reader.file_count();
        let preview = reader.renames_pending() || count > INLINE_FILES;
        let end = if reader.renames_pending() {
            0
        } else if preview {
            1
        } else {
            count
        };
        let diff = reader
            .page(0..end, false, &AtomicBool::new(false))?
            .expect("the initial shared read is never cancelled");
        let page = Self {
            reader,
            preview,
            expanded: None,
        };
        Ok(Prepared::with_page(
            Arc::new(diff),
            &Expansion::new(),
            Some(page),
        ))
    }

    /// Old work receives a cancellation signal when either the comparison
    /// or the requested window changes. A user jump takes precedence over
    /// loading context before the target, even behind a giant earlier file.
    pub fn around(
        &self,
        at: usize,
        expand: bool,
        keep: &[usize],
        previous: &ChangeDiff,
        expansion: &Expansion,
        cancelled: &AtomicBool,
    ) -> Result<Option<Prepared>, BackendError> {
        let reader = self.reader.clone().resolve_renames()?;
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let provisional = self.reader.renames_pending();
        let n = reader.file_count();
        let at = if provisional {
            self.reader
                .path(at)
                .and_then(|path| (0..n).find(|&ix| reader.path(ix) == Some(path)))
                .unwrap_or(0)
        } else {
            at
        };
        let start = if expand {
            at
        } else {
            at.saturating_sub(BEFORE).min(n.saturating_sub(WINDOW))
        };
        let end = if expand {
            at + 1
        } else {
            (start + WINDOW).min(n)
        };
        let Some(mut diff) = reader.page(start..end, expand, cancelled)? else {
            return Ok(None);
        };
        if start != at
            && diff.files.get(at).is_some_and(|f| {
                matches!(
                    f.content,
                    FileDiffContent::Omitted
                        | FileDiffContent::Text {
                            truncated: true,
                            ..
                        }
                )
            })
        {
            let Some(next) = reader.page(at..end, false, cancelled)? else {
                return Ok(None);
            };
            diff = next;
        }
        if !provisional {
            // Hunk and line picks must keep their source coordinates until
            // submission, even when their file scrolls out of the window.
            for &file in keep {
                if let Some((old, current)) = previous.files.get(file).zip(diff.files.get_mut(file))
                {
                    if old.path == current.path {
                        current.content = old.content.clone();
                    }
                }
            }
        }
        let page = Self {
            reader,
            preview: false,
            expanded: expand.then_some(at),
        };
        Ok(Some(Prepared::with_page(
            Arc::new(diff),
            expansion,
            Some(page),
        )))
    }
}
