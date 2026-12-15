//! Content windows for a continuous diff. Every path always has a header.
//! Budgeted reads materialize hunks near the reader on the background pool.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use jiji_core::reader::Reader;
use jiji_core::snapshot::{ChangeDiff, FileDiffContent};
use jiji_core::BackendError;

use super::model::{Expansion, Prepared};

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
        let end = reader.preview_end();
        Self::initial(reader, end)
    }

    /// A background tab with a short first hunk might show unloaded
    /// files below it. Fill a screenful, leaving a full page for activation.
    pub fn restore_viewport(first: &Prepared) -> Option<Prepared> {
        let page = first.page()?;
        if !page.preview || page.reader.renames_pending() || first.doc().lines.len() >= 96 {
            return None;
        }
        let end = page.reader.file_count().min(16);
        Self::initial(page.reader.clone(), end).ok()
    }

    fn initial(reader: Arc<dyn Reader>, end: usize) -> Result<Prepared, BackendError> {
        let preview = reader.renames_pending() || end < reader.file_count();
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
        let Some(reader) = self.reader.clone().resolve_with_cancel(cancelled)? else {
            return Ok(None);
        };
        let provisional = self.reader.renames_pending();
        let n = reader.file_count();
        let at = if provisional {
            let path = self.reader.path(at);
            if let Some(index) = (0..n).find(|&ix| reader.path(ix) == path) {
                index
            } else {
                // A deletion in the draft may be the source of a rename.
                // Resolve that one path from headers, without reading bodies.
                let Some(headers) = reader.page(0..0, false, cancelled)? else {
                    return Ok(None);
                };
                headers
                    .files
                    .iter()
                    .position(|f| f.renamed_from.as_deref() == path)
                    .unwrap_or_default()
            }
        } else {
            at
        };
        // Pairing can itself take a frame or more. Show the requested
        // paired hunk before formatting an entire window of other files.
        let preview = provisional && !expand && jiji_core::reader::initial_end(n, false) < n;
        let before = at.saturating_sub(BEFORE).min(n.saturating_sub(WINDOW));
        // A window stopped by the image budget won't reach this file
        // by repeating the same reads. Put the selection first.
        let after_images = !provisional
            && previous
                .files
                .get(at)
                .is_some_and(|f| matches!(f.content, FileDiffContent::Omitted))
            && previous.files[before..at]
                .iter()
                .any(|f| matches!(f.content, FileDiffContent::Image { .. }));
        let start = if expand || preview || after_images {
            at
        } else {
            before
        };
        let end = if expand || preview {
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
        // A backend can finish a blob read after the user stopped it.
        // Skip layout of up to 100,000 lines when the result is obsolete.
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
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
            preview,
            expanded: expand.then_some(at),
        };
        Ok(Some(Prepared::with_page(
            Arc::new(diff),
            expansion,
            Some(page),
        )))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jiji_core::{JjBackend, RepoBackend as _};
    use std::{fs, path::Path};

    pub(crate) fn rename_preview() -> (crate::testing::Scratch, Prepared) {
        let temp = crate::testing::scratch("rename-pages");
        let root = crate::testing::jj_repo(&temp, "repo");
        let root = Path::new(&root);
        let backend = JjBackend::default();
        let write_files = |side: &str| {
            fs::create_dir(root.join(side)).unwrap();
            for index in 0..110 {
                let mut body = format!("version {side}\n");
                for row in 0..20 {
                    body.push_str(&format!("file {index} row {row}\n"));
                }
                fs::write(root.join(format!("{side}/{index:03}")), body).unwrap();
            }
        };
        write_files("a");
        let parent = backend.refresh(root).unwrap();
        backend.new_change(root, &parent.working_copy).unwrap();
        fs::remove_dir_all(root.join("a")).unwrap();
        write_files("b");
        let snapshot = backend.refresh(root).unwrap();
        let session = backend
            .diff_session(
                root,
                &snapshot.operations[0].id,
                None,
                &snapshot.working_copy,
                false,
            )
            .unwrap()
            .unwrap();
        (temp, Page::first(session).unwrap())
    }

    #[test]
    fn a_click_on_a_provisional_deletion_opens_its_renamed_hunk_first() {
        let (_temp, draft) = rename_preview();
        assert!(draft.page().unwrap().reader.renames_pending());
        assert_eq!(draft.diff().files[93].path, "a/093");
        let read = |prepared: &Prepared, cancelled: bool| {
            prepared
                .page()
                .unwrap()
                .around(
                    93,
                    false,
                    &[],
                    prepared.diff(),
                    &Expansion::new(),
                    &AtomicBool::new(cancelled),
                )
                .unwrap()
        };
        assert!(read(&draft, true).is_none());
        let preview = read(&draft, false).unwrap();
        let files = &preview.diff().files;
        assert_eq!(files.len(), 110);
        assert!(preview.page().unwrap().preview);
        assert!(!preview.page().unwrap().reader.renames_pending());
        assert_eq!(files[93].path, "b/093");
        assert_eq!(files[93].renamed_from.as_deref(), Some("a/093"));
        assert!(matches!(files[93].content, FileDiffContent::Text { .. }));
        assert_eq!(
            files
                .iter()
                .filter(|f| matches!(f.content, FileDiffContent::Omitted))
                .count(),
            109
        );
        let window = read(&preview, false).unwrap();
        assert!(!window.page().unwrap().preview);
        assert_eq!(window.diff().files[93], files[93]);
        assert!(window
            .diff()
            .files
            .iter()
            .all(|f| matches!(f.content, FileDiffContent::Text { .. })));
    }
}
