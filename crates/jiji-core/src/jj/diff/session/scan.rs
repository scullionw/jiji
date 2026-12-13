//! Count only the uncached files in parallel. Plan and reduce in tree
//! order on the calling thread, so a warm scan needs no worker handoff
//! and move detection has the same input order regardless of scheduling.

use rayon::prelude::*;

use super::*;

const BATCH: usize = 32;

pub(super) fn workers() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cpus = std::thread::available_parallelism().ok()?.get();
        if cpus < 4 {
            return None;
        }
        rayon::ThreadPoolBuilder::new()
            .thread_name(|i| format!("jiji-diff-{i}"))
            .num_threads((cpus / 2).min(6))
            .build()
            .ok()
    })
    .as_ref()
}

enum Plan<'a> {
    Known(DiffStat, Option<&'a FileDiffContent>),
    Ready(Arc<Summary>),
    Read(Option<(&'a FileCache, Key)>),
}

impl DiffSession {
    fn plan<'a>(
        &'a self,
        index: usize,
        entry: &'a Entry,
        visible: Option<&'a ChangeDiff>,
    ) -> Plan<'a> {
        if let Some(&stat) = entry.stat.get() {
            let needs_lines = visible.is_some()
                && matches!(stat, DiffStat::Text {added, removed} if added.max(removed) >= 3);
            if !needs_lines {
                return Plan::Known(stat, None);
            }
            if let Some(file) = visible.and_then(|d| d.files.get(index)).filter(|f| {
                self.path(index) == Some(&f.path)
                    && matches!(
                        f.content,
                        FileDiffContent::Text {
                            truncated: false,
                            ..
                        }
                    )
            }) {
                return Plan::Known(stat, Some(&file.content));
            }
        }
        if !entry.values.after.is_resolved() {
            return Plan::Known(DiffStat::Unavailable, None);
        }
        let shared = self.file_key(entry);
        if let Some(summary) = shared.as_ref().and_then(|(cache, key)| cache.summary(key)) {
            return Plan::Ready(summary);
        }
        Plan::Read(shared)
    }

    pub(super) fn scan(
        &self,
        visible: Option<&ChangeDiff>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Vec<DiffStat>>, BackendError> {
        let mut moves = visible.map(|_| MoveBuilder::default());
        let mut stats = Vec::with_capacity(self.entries.len());
        let mut batch = Vec::with_capacity(BATCH);
        let serial = Blobs::default();
        for entries in self.entries.chunks(BATCH) {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let offset = stats.len();
            batch.extend(
                entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| self.plan(offset + i, e, visible)),
            );
            let cold = batch.iter().filter(|p| matches!(p, Plan::Read(_))).count();
            let read =
                |blobs: &Blobs, (plan, entry): (&mut Plan, &Entry)| -> Result<(), BackendError> {
                    if let Plan::Read(key) = plan {
                        if !cancelled.load(Ordering::Relaxed) {
                            *plan = Plan::Ready(self.read_summary(
                                entry,
                                visible.is_some(),
                                blobs,
                                key.take(),
                            )?);
                        }
                    }
                    Ok(())
                };
            let pool = (cold >= 8 && git::get_git_backend(self.inputs.repo.store()).is_ok())
                .then(workers)
                .flatten();
            if let Some(pool) = pool {
                pool.install(|| {
                    batch
                        .par_iter_mut()
                        .zip(entries)
                        .with_min_len(2)
                        .try_for_each_init(Blobs::default, |blobs, input| read(blobs, input))
                })?;
            } else if cold > 0 {
                for pair in batch.iter_mut().zip(entries) {
                    read(&serial, pair)?;
                }
            }
            for (plan, entry) in batch.drain(..).zip(entries) {
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let index = stats.len();
                let stat = match plan {
                    Plan::Known(stat, patch) => {
                        if let (Some(builder), Some(content)) = (&mut moves, patch) {
                            builder.content(index, content);
                        }
                        stat
                    }
                    Plan::Ready(summary) => {
                        if let Some(builder) = &mut moves {
                            summary.collect_moves(index, builder);
                        }
                        summary.stat
                    }
                    Plan::Read(_) => return Ok(None), // cancelled while reading the batch
                };
                let _ = entry.stat.set(stat);
                stats.push(stat);
            }
        }
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(builder) = moves {
            let index = builder.finish();
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let _ = self.moves.set(Arc::new(index));
        }
        Ok(Some(stats))
    }
}
