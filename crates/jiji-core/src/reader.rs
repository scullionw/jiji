//! A paged diff pinned to one operation. Paths, known counts and moves are
//! always local lookups. Methods that can touch disk or wait on a transport
//! run on the background pool.
use std::ops::Range;
use std::sync::{atomic::AtomicBool, Arc};

use crate::jj::{DiffSession, DiffStat};
use crate::moves::MovedBlocks;
use crate::review::Document;
use crate::snapshot::{ChangeDiff, FileDiff};
use crate::BackendError;

/// Read small changes in full. Above eight paths a single file is enough
/// to start reading while the desktop schedules the surrounding window.
pub fn initial_end(count: usize, provisional: bool) -> usize {
    if provisional {
        0
    } else if count > 8 {
        1
    } else {
        count
    }
}

pub trait Reader: Send + Sync {
    fn file_count(&self) -> usize;
    fn path(&self, index: usize) -> Option<&str>;
    fn known_stat(&self, index: usize) -> Option<DiffStat>;
    fn moves(&self) -> Option<&Arc<MovedBlocks>>;
    /// Number of entries that can show their final bodies immediately.
    fn preview_end(&self) -> usize {
        initial_end(self.file_count(), self.renames_pending())
    }
    fn renames_pending(&self) -> bool;
    fn resolve_renames(self: Arc<Self>) -> Result<Arc<dyn Reader>, BackendError>;
    fn file(&self, index: usize, expanded: bool) -> Result<FileDiff, BackendError>;
    fn page(
        &self,
        range: Range<usize>,
        expanded: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<ChangeDiff>, BackendError>;
    fn index_moves(&self, visible: &ChangeDiff, cancel: &AtomicBool) -> Result<(), BackendError>;
    fn review_document(
        self: Arc<Self>,
        cancel: &AtomicBool,
    ) -> Result<Option<Document>, BackendError>;
}

impl Reader for DiffSession {
    fn file_count(&self) -> usize {
        self.file_count()
    }

    fn path(&self, index: usize) -> Option<&str> {
        self.path(index)
    }

    fn known_stat(&self, index: usize) -> Option<DiffStat> {
        self.known_stat(index)
    }

    fn moves(&self) -> Option<&Arc<MovedBlocks>> {
        self.moves()
    }

    fn preview_end(&self) -> usize {
        self.preview_end()
    }

    fn renames_pending(&self) -> bool {
        self.renames_pending()
    }

    fn resolve_renames(self: Arc<Self>) -> Result<Arc<dyn Reader>, BackendError> {
        Ok(DiffSession::resolve_renames(&self)?)
    }

    fn file(&self, index: usize, expanded: bool) -> Result<FileDiff, BackendError> {
        self.file(index, expanded)
    }

    fn page(
        &self,
        range: Range<usize>,
        expanded: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<ChangeDiff>, BackendError> {
        self.page(range, expanded, cancel)
    }

    fn index_moves(&self, visible: &ChangeDiff, cancel: &AtomicBool) -> Result<(), BackendError> {
        self.index_moves(visible, cancel)
    }

    fn review_document(
        self: Arc<Self>,
        cancel: &AtomicBool,
    ) -> Result<Option<Document>, BackendError> {
        DiffSession::review_document(&self, cancel)
    }
}
