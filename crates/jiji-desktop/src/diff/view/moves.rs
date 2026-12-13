//! Moves use original line numbers so they survive layout changes,
//! context expansion, and paging the counterpart in from disk.
use super::*;
use jiji_core::moves::{Location, MovedBlocks};

#[derive(Default)]
pub(super) struct Navigation {
    pub(super) pending: Option<Location>,
    last: Option<Location>,
    local: Option<Arc<MovedBlocks>>,
}

pub(super) fn location(file: usize, cell: Cell) -> Location {
    Location {
        file,
        added: cell.kind == Kind::Added,
        line: cell.no,
    }
}

impl DiffSurface {
    // Paged comparisons fill this index while counting. Standalone tool
    // windows and comparisons without a reader have the entire document.
    pub(super) fn index_local_moves(&mut self, cx: &mut Context<Self>) {
        let Some(diff) = self.source.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let input = diff.clone();
            let links = cx
                .background_spawn(async move { Arc::new(MovedBlocks::in_diff(&input)) })
                .await;
            if !links.links().is_empty() {
                let _ = this.update(cx, |this, cx| {
                    if this.source.as_ref().is_some_and(|d| Arc::ptr_eq(d, &diff)) {
                        this.movement.local = Some(links);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn moves(&self) -> Option<&MovedBlocks> {
        self.page
            .as_ref()
            .and_then(|p| p.reader.moves())
            .or(self.movement.local.as_ref())
            .map(AsRef::as_ref)
    }

    pub(super) fn follow_move(&mut self, cx: &mut Context<Self>) {
        if self.stale || self.layout().rows.is_empty() {
            return;
        }
        let Some(moves) = self.moves().filter(|m| !m.links().is_empty()) else {
            return;
        };
        let layout = self.layout();
        let top = layout.row_at(self.scroll_y);
        let end = layout.row_at(self.scroll_y + self.geo.map_or(600., |geo| geo.height()));
        let mut first = None;
        for row in top..=end.min(layout.rows.len() - 1) {
            for cell in layout.rows[row]
                .cells()
                .filter(|c| c.kind != Kind::Context && c.no > 0)
            {
                if let Some(link) = moves.at(location(layout.file_of(row), cell)) {
                    first.get_or_insert(link.other);
                    if self.movement.last == Some(link.start) {
                        self.reveal_move(link.other, cx);
                        return;
                    }
                }
            }
        }
        let next = first.unwrap_or_else(|| {
            moves
                .links()
                .iter()
                .find(|l| l.start.file >= layout.file_of(top))
                .unwrap_or(&moves.links()[0])
                .start
        });
        self.reveal_move(next, cx);
    }

    pub(super) fn reveal_move(&mut self, target: Location, cx: &mut Context<Self>) {
        self.scroll_to_file(target.file, cx);
        self.movement.last = Some(target);
        let layout = self.layout();
        let Some(&start) = layout.file_rows.get(target.file) else {
            return;
        };
        let end = layout
            .file_rows
            .get(target.file + 1)
            .copied()
            .unwrap_or(layout.rows.len());
        let row = (start..end).find(|&row| {
            layout.rows[row]
                .cells()
                .any(|cell| cell.kind != Kind::Context && location(target.file, cell) == target)
        });
        if let Some(row) = row {
            let y = layout.tops[row];
            let top = (y - HEADER_H - 2. * layout.line_h).max(layout.file_top(target.file));
            self.go_to(top, y, cx);
        } else if self.page.is_some() {
            self.movement.pending = Some(target);
        }
    }
}
