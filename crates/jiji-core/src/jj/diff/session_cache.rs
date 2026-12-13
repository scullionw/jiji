//! Shared between operation pins. Patches, summaries and rename pairs have
//! independent budgets so a full scan cannot evict the visible patches.
//! Path matters for language-specific context. The two full tree values
//! (including file modes) keep a rewritten commit from reusing stale hunks.

use std::collections::hash_map::RandomState;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use clru::{CLruCache, WeightScale};

use super::session::Summary;
use super::*;

const CACHE_BYTES: usize = 32 << 20;
const MAX_ENTRY: usize = 512 << 10;

#[derive(Hash, PartialEq, Eq)]
pub(super) struct Key {
    repo: Arc<Path>,
    path: String,
    source: Option<String>,
    before: Option<TreeValue>,
    after: Option<TreeValue>,
    ignore_space: bool,
}

impl Key {
    pub(super) fn new(
        repo: &Arc<Path>,
        path: &str,
        source: Option<&str>,
        values: &MergeDiff<MergedTreeValue>,
        mode: LineCompareMode,
    ) -> Option<Self> {
        let ignore_space = match mode {
            LineCompareMode::Exact => false,
            LineCompareMode::IgnoreAllSpace => true,
            _ => return None,
        };
        Some(Self {
            before: values.before.as_resolved()?.clone(),
            after: values.after.as_resolved()?.clone(),
            repo: repo.clone(),
            path: path.to_owned(),
            source: source.map(str::to_owned),
            ignore_space,
        })
    }
}

struct Cached {
    bytes: usize,
    lines: usize,
    context: usize,
    content: FileDiffContent,
}

struct Bytes;
impl WeightScale<Key, Arc<Cached>> for Bytes {
    fn weight(&self, _: &Key, file: &Arc<Cached>) -> usize {
        file.bytes
    }
}

pub(super) struct FileCache(
    Mutex<CLruCache<Key, Arc<Cached>, RandomState, Bytes>>,
    Mutex<Pairs>,
    Mutex<Summaries>,
);

impl Default for FileCache {
    fn default() -> Self {
        Self(
            Mutex::new(CLruCache::with_scale(
                NonZeroUsize::new(CACHE_BYTES).unwrap(),
                Bytes,
            )),
            Mutex::new(CLruCache::with_scale(
                NonZeroUsize::new(8 << 20).unwrap(),
                PairBytes,
            )),
            Mutex::new(CLruCache::with_scale(
                NonZeroUsize::new(8 << 20).unwrap(),
                SummaryBytes,
            )),
        )
    }
}

impl FileCache {
    pub(super) fn get(&self, key: &Key, budget: &mut DiffBudget) -> Option<FileDiffContent> {
        // A clone can walk thousands of segments. Release the lock first.
        let file = self.0.lock().unwrap().get(key)?.clone();
        if file.lines > budget.lines || file.context > budget.context {
            return None;
        }
        budget.lines -= file.lines;
        budget.context -= file.context;
        Some(file.content.clone())
    }

    pub(super) fn remember(
        &self,
        key: Key,
        content: &FileDiffContent,
        lines: usize,
        context: usize,
    ) {
        if !matches!(
            content,
            FileDiffContent::Text {
                truncated: false,
                ..
            }
        ) {
            return;
        }
        let bytes = 512
            + key.path.len()
            + key.source.as_ref().map_or(0, String::len)
            + content.estimated_bytes();
        if bytes <= MAX_ENTRY {
            let cached = Arc::new(Cached {
                bytes,
                lines,
                context,
                content: content.clone(),
            });
            let _ = self.0.lock().unwrap().put_with_weight(key, cached);
        }
    }

    #[cfg(test)]
    pub(in crate::jj) fn size(&self) -> (usize, usize) {
        let cache = self.0.lock().unwrap();
        (cache.len(), cache.weight())
    }
}

/// Copy detection depends on the immutable commit pair, not on whitespace
/// display settings or the operation from which those commits were seen.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct Pair(Arc<Path>, Vec<CommitId>, CommitId);

struct PairBytes;
impl WeightScale<Pair, (usize, Arc<CopyRecords>)> for PairBytes {
    fn weight(&self, _: &Pair, value: &(usize, Arc<CopyRecords>)) -> usize {
        value.0
    }
}
type Pairs = CLruCache<Pair, (usize, Arc<CopyRecords>), RandomState, PairBytes>;

impl FileCache {
    pub(super) fn copies(
        &self,
        root: &Arc<Path>,
        sources: &[CommitId],
        to: &CommitId,
    ) -> Option<Arc<CopyRecords>> {
        let pair = Pair(root.clone(), sources.to_vec(), to.clone());
        self.1
            .lock()
            .unwrap()
            .get(&pair)
            .map(|(_, copies)| copies.clone())
    }

    pub(super) fn save_copies(
        &self,
        root: &Arc<Path>,
        sources: &[CommitId],
        to: &CommitId,
        copies: Arc<CopyRecords>,
        bytes: usize,
    ) {
        let pair = Pair(root.clone(), sources.to_vec(), to.clone());
        let _ = self
            .1
            .lock()
            .unwrap()
            .put_with_weight(pair, (bytes + 512 + 64 * sources.len(), copies));
    }
}

struct SummaryBytes;
impl WeightScale<Key, Arc<Summary>> for SummaryBytes {
    fn weight(&self, key: &Key, summary: &Arc<Summary>) -> usize {
        512 + key.path.len() + key.source.as_ref().map_or(0, String::len) + summary.bytes()
    }
}
type Summaries = CLruCache<Key, Arc<Summary>, RandomState, SummaryBytes>;

impl FileCache {
    pub(super) fn summary(&self, key: &Key) -> Option<Arc<Summary>> {
        self.2.lock().unwrap().get(key).cloned()
    }

    pub(super) fn save_summary(&self, key: Key, value: Arc<Summary>) {
        if SummaryBytes.weight(&key, &value) <= MAX_ENTRY {
            let _ = self.2.lock().unwrap().put_with_weight(key, value);
        }
    }
}
