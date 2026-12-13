//! Shared between operation pins, exclusively for complete text diffs.
//! Path matters for language-specific context. The two full tree values
//! (including file modes) keep a rewritten commit from reusing stale hunks.

use std::collections::hash_map::RandomState;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use clru::{CLruCache, WeightScale};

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

pub(super) struct FileCache(Mutex<CLruCache<Key, Arc<Cached>, RandomState, Bytes>>);

impl Default for FileCache {
    fn default() -> Self {
        Self(Mutex::new(CLruCache::with_scale(
            NonZeroUsize::new(CACHE_BYTES).unwrap(),
            Bytes,
        )))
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
