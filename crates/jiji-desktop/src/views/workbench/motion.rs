//! The graph after a rewrite: each change's row moves from where it stood
//! to where the rewrite put it, a row that is new fades in while the rows
//! around it part, and a row the rewrite took away folds away where it
//! was — the rewrite read as one movement rather than a jump. A row's
//! rails and station travel with it and take their new columns at once:
//! rails are drawn row by row, and rows moving at different speeds could
//! not keep a line joined across them while its columns turned.
//!
//! Only a rewrite moves rows: a new operation in the same repository and
//! view. Opening, switching the view or the density, and every refresh
//! that changed nothing are instant.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use jiji_core::snapshot::RepoSnapshot;

use crate::logic::graph::{GraphModel, GraphRow, RowDensity};
use crate::ui::motion::{ease_out, STRUCTURE};

/// A new row waits this share of the move before fading in, so the rows
/// making room for it read first.
const ARRIVAL_WAIT: f32 = 0.25;

pub(super) struct Motion {
    since: Instant,
    /// Starting position of each row in the new graph. New arrivals
    /// fade in at their destination. Computed once per operation.
    origins: Vec<Option<f32>>,
    /// What was on screen, for the rows the rewrite took away.
    pub old_model: Rc<GraphModel>,
    pub old_snapshot: Arc<RepoSnapshot>,
    /// Those rows: their place in the old model, and their top in it.
    pub gone: Vec<(usize, f32)>,
}

/// The change a row stands for.
fn key<'a>(snapshot: &'a RepoSnapshot, row: &GraphRow) -> Option<&'a str> {
    match row {
        GraphRow::Node(node) => Some(snapshot.nodes[node.node].id.as_str()),
        GraphRow::Elision(_) => None,
    }
}

/// An elision immediately below a change travels with that change.
/// Borrow the change ids for the lifetime of the comparison only.
fn row_keys<'a>(
    snapshot: &'a RepoSnapshot,
    model: &'a GraphModel,
) -> impl Iterator<Item = Option<(&'a str, bool)>> + 'a {
    let mut above = None;
    model.rows.iter().map(move |row| match key(snapshot, row) {
        Some(id) => {
            above = Some(id);
            Some((id, false))
        }
        None => above.map(|id| (id, true)),
    })
}

fn head_operation(snapshot: &RepoSnapshot) -> Option<&str> {
    snapshot.operations.first().map(|op| op.id.as_str())
}

impl Motion {
    /// The move from the graph on screen to the one `new` draws, when
    /// `new` is a rewrite of it that put rows somewhere else.
    pub fn between(
        old: (&Arc<RepoSnapshot>, &Rc<GraphModel>),
        new: (&RepoSnapshot, &GraphModel),
        density: RowDensity,
        now: Instant,
    ) -> Option<Self> {
        let ((old_snapshot, old_model), (snapshot, model)) = (old, new);
        if old_snapshot.repo_path != snapshot.repo_path
            || old_snapshot.view != snapshot.view
            || head_operation(old_snapshot) == head_operation(snapshot)
        {
            return None;
        }
        let old_tops = old_model.tops(density);
        let mut prior: HashMap<_, _> = row_keys(old_snapshot, old_model)
            .enumerate()
            .filter_map(|(index, key)| Some((key?, index)))
            .collect();
        let mut moved = false;
        let origins = row_keys(snapshot, model)
            .zip(model.tops(density))
            .map(|(key, &top)| {
                let Some(key) = key else { return Some(top) };
                let from = prior.remove(&key).map(|index| old_tops[index]);
                moved |= from != Some(top);
                from
            })
            .collect();
        let mut gone: Vec<_> = prior
            .into_values()
            .map(|index| (index, old_tops[index]))
            .collect();
        gone.sort_unstable_by_key(|&(index, _)| index);
        (moved || !gone.is_empty()).then(|| Self {
            since: now,
            origins,
            old_model: old_model.clone(),
            old_snapshot: old_snapshot.clone(),
            gone,
        })
    }

    /// How far through the move `now` is, from 0 to 1.
    pub fn progress(&self, now: Instant) -> f32 {
        (now.saturating_duration_since(self.since).as_secs_f32() / STRUCTURE.as_secs_f32()).min(1.)
    }

    /// Test the interpolated position itself. A row rebased from the
    /// top to the bottom of a large graph must not cause every row in
    /// between to be built for the duration of the animation.
    pub fn visible<'a>(
        &'a self,
        tops: &'a [f32],
        progress: f32,
        viewport: std::ops::Range<f32>,
    ) -> impl Iterator<Item = (usize, f32, f32)> + 'a {
        let travel = ease_out(progress);
        let arrival = ease_out(((progress - ARRIVAL_WAIT) / (1. - ARRIVAL_WAIT)).clamp(0., 1.));
        self.origins
            .iter()
            .zip(tops.windows(2))
            .enumerate()
            .filter_map(move |(index, (from, pair))| {
                let (top, opacity) = match from {
                    Some(from) => (from + (pair[0] - from) * travel, 1.),
                    None => (pair[0], arrival),
                };
                let bottom = top + pair[1] - pair[0];
                (top < viewport.end && bottom > viewport.start).then_some((index, top, opacity))
            })
    }

    /// The change a row in the new graph stands for.
    pub fn key<'a>(snapshot: &'a RepoSnapshot, row: &GraphRow) -> Option<&'a str> {
        key(snapshot, row)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::*;
    use crate::logic::graph::build_graph_model;

    fn graph(snapshot: &RepoSnapshot) -> (Arc<RepoSnapshot>, Rc<GraphModel>) {
        (
            Arc::new(snapshot.clone()),
            Rc::new(build_graph_model(snapshot)),
        )
    }

    #[test]
    fn a_rewrite_moves_rows_from_where_they_stood_and_nothing_else_moves_them() {
        let before = jiji_core::mock::mock_snapshot(Path::new("/repo"));
        // Abandon the change under the working copy: the working copy stays
        // put, everything below it moves up a row, and the change folds away.
        let mut after = before.clone();
        let gone = after.nodes.iter().position(|n| n.id == "lwnouzpy").unwrap();
        let parents = after.nodes[gone].parents.clone();
        after.nodes.remove(gone);
        for node in &mut after.nodes {
            if node.parents.iter().any(|parent| parent == "lwnouzpy") {
                node.parents = parents.clone();
            }
        }
        for stream in &mut after.workstreams {
            stream.node_ids.retain(|id| id != "lwnouzpy");
        }
        let mut op = after.operations[0].clone();
        op.id = "fresh-operation".into();
        after.operations.insert(0, op);

        let density = RowDensity::Compact;
        let now = Instant::now();
        let (old_snapshot, old_model) = graph(&before);
        let (_, new_model) = graph(&after);
        let mut motion = Motion::between(
            (&old_snapshot, &old_model),
            (&after, &new_model),
            density,
            now,
        )
        .expect("a rewrite moves rows");
        assert_eq!(motion.gone.len(), 1);
        let new_tops = new_model.tops(density);
        let row_of = |id: &str| {
            new_model
                .rows
                .iter()
                .position(|row| Motion::key(&after, row) == Some(id))
                .unwrap()
        };
        let moved = row_of("mvkortsq");
        let (to, from) = (
            new_tops[moved],
            new_tops[moved] + crate::logic::graph::node_row_height(density),
        );
        // It starts where it stood and ends where it went, decelerating.
        let placement = |motion: &Motion, progress| {
            let (_, top, opacity) = motion
                .visible(new_tops, progress, 0.0..f32::MAX)
                .find(|(i, _, _)| *i == moved)
                .unwrap();
            (top, opacity)
        };
        assert_eq!(placement(&motion, 0.), (from, 1.));
        let (halfway, _) = placement(&motion, 0.5);
        assert!(to < halfway && halfway < to + 13., "{halfway}");
        assert_eq!(placement(&motion, 1.), (to, 1.));
        // A row that was not there waits, then fades in.
        motion.origins[moved] = None;
        assert_eq!(placement(&motion, 0.2), (to, 0.));
        assert_eq!(placement(&motion, 1.), (to, 1.));

        // Swapping the ends of a long chain exposes just the rows that
        // intersect this particular viewport, including partial rows.
        let tops = (0..=10_000).map(|i| i as f32 * 28.).collect::<Vec<_>>();
        motion.origins = tops[..10_000].iter().copied().map(Some).collect();
        motion.origins.swap(0, 9_999);
        let visible = |progress| {
            motion
                .visible(&tops, progress, 1.0..280.5)
                .map(|(i, _, _)| i)
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(0.), (1..=10).chain([9_999]).collect::<Vec<_>>());
        assert_eq!(visible(0.5), (1..=10).collect::<Vec<_>>());
        assert_eq!(visible(1.), (0..=10).collect::<Vec<_>>());
        assert_eq!(motion.progress(now + STRUCTURE / 2), 0.5);
        assert_eq!(motion.progress(now + Duration::from_secs(1)), 1.);

        // The same operation again moves nothing; nor does another view.
        assert!(Motion::between(
            (&old_snapshot, &old_model),
            (&before, &old_model),
            density,
            now
        )
        .is_none());
        let mut other_view = after.clone();
        other_view.view = jiji_core::snapshot::SnapshotView::All;
        assert!(Motion::between(
            (&old_snapshot, &old_model),
            (&other_view, &new_model),
            density,
            now
        )
        .is_none());
    }
}
