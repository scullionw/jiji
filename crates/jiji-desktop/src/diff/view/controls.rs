//! Only visible controls become GPUI elements. The painted rows and sticky
//! headers reserve their measured widths, including while scrolling.

use super::*;
use crate::ui::{btn, checkbox, h_flex, tooltip};
use gpui::{div, size, AnyElement, AvailableSpace, KeyDownEvent};
use RegionChoice::*;

#[derive(Default)]
pub(super) struct Controls {
    pub elements: Vec<AnyElement>,
    pub left: HashMap<usize, f32>,
}

const CONTEXT_STEP: u32 = 40;

impl Controls {
    fn place(
        &mut self,
        item: impl IntoElement,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut element = item.into_any_element();
        let space = AvailableSpace::MaxContent;
        element.layout_as_root(size(space, space), window, cx);
        element.prepaint_at(at, window, cx);
        self.elements.push(element);
    }
}

impl DiffSurface {
    fn line_label(&self, cell: crate::diff::model::Cell, limit: usize) -> String {
        let change = match cell.kind {
            Kind::Added => "Added",
            Kind::Removed => "Removed",
            Kind::Context => "Context",
        };
        let text = &self.doc.lines[cell.line as usize].text;
        let end = text.floor_char_boundary(limit);
        let more = if end < text.len() { "…" } else { "" };
        let text = &text[..end];
        match cell.no {
            0 => format!("{change}, {text}{more}"),
            n => format!("{change} {n}, {text}{more}"),
        }
    }

    /// One spoken row per source line, including when it wraps. Paired
    /// context appears on both sides of a split but only needs reading once.
    fn spoken(
        &self,
        index: usize,
        file: usize,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        use gpui::Role;
        let row = &self.layout().rows[index];
        let node = gpui::div().id(("diff-row", index));
        let text = match row {
            Row::FileHeader { .. } => {
                let model = &self.doc.files[file];
                let title = file_title(&model.path, model.renamed_from.as_deref());
                let surface = cx.weak_entity();
                return Some(
                    node.role(Role::Heading)
                        .aria_label(title)
                        .aria_expanded(!self.collapsed[file])
                        .on_a11y_action(gpui::AccessibleAction::Click, move |_, _, cx| {
                            let _ = surface.update(cx, |s, cx| s.toggle_file(file, cx));
                        }),
                );
            }
            Row::Region {
                text,
                side: Some((_, caption)),
                ..
            } => format!("{text}, {caption}"),
            Row::Region { text, .. } | Row::Note { text, .. } => text.to_string(),
            Row::Line { .. } | Row::Split { .. } => row
                .cells()
                .map(|cell| self.line_label(cell, 1024))
                .collect::<Vec<_>>()
                .join("\n"),
            Row::Gap {
                skipped,
                expand: None,
                ..
            } => crate::logic::text::counted(*skipped as usize, "unchanged line"),
            // Interactive rows have their own accessible controls.
            _ => return None,
        };
        Some(if matches!(row, Row::Region { .. }) {
            node.role(Role::Heading).aria_label(text)
        } else {
            node.role(Role::Label).aria_value(text)
        })
    }

    pub(super) fn gap_at(&self, x: f32, y: f32) -> Option<(usize, usize, u32, u32)> {
        let geo = self.geo?;
        let layout = self.layout();
        let at = y - geo.top + self.scroll_y;
        if self.stale
            || x < geo.left
            || x >= geo.right - THUMB_ZONE
            || at < 0.
            || at >= layout.height()
        {
            return None;
        }
        let row = layout.row_at(at);
        match layout.rows[row] {
            Row::Gap {
                expand: Some((i, shown)),
                skipped,
                ..
            } => Some((layout.file_of(row), i, shown, skipped)),
            _ => None,
        }
    }

    pub(super) fn expand(
        &mut self,
        file: usize,
        gap: usize,
        shown: u32,
        skipped: u32,
        cx: &mut Context<Self>,
    ) {
        let Some(diff) = self.source.clone() else {
            return;
        };
        if skipped == 0 {
            self.expansion.remove(&(file, gap));
        } else {
            self.expansion
                .insert((file, gap), shown + skipped.min(CONTEXT_STEP));
        }
        let expansion = self.expansion.clone();
        let showing = self.doc.clone();
        let page = self.page.clone();
        cx.spawn(async move |this, cx| {
            let (prepared, expansion) = cx
                .background_spawn(async move {
                    (Prepared::with_page(diff, &expansion, page), expansion)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if Arc::ptr_eq(&showing, &this.doc) && this.expansion == expansion {
                    this.install_doc(&prepared, true, cx);
                    this.search_other_pages(cx);
                }
            });
        })
        .detach();
    }

    fn choose(&mut self, file: usize, index: usize, choice: RegionChoice, cx: &mut Context<Self>) {
        let model = &self.doc.files[file];
        let picks = self
            .choices
            .entry(model.path.clone())
            .or_insert_with(|| vec![None; model.regions as usize]);
        picks[index] = (picks[index] != Some(choice)).then_some(choice);
        self.region = Some((file, index));
        cx.notify();
    }

    fn apply_choices(&self, file: usize, cx: &mut Context<Self>) {
        let picks = self
            .choices
            .get(&self.doc.files[file].path)
            .filter(|p| p.iter().any(Option::is_some))
            .cloned()
            .unwrap_or_default();
        cx.emit(DiffEvent::Resolve(file, picks));
    }

    pub(super) fn region_key(
        &mut self,
        event: &KeyDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = crate::shortcuts::primary(event.keystroke.modifiers);
        let key = event.keystroke.key.as_str();
        if self.picks.is_some() {
            if !self.stale
                && !event.is_held
                && key == "enter"
                && mods.platform
                && !mods.alt
                && !mods.shift
                && !mods.control
            {
                cx.emit(DiffEvent::ConfirmSplit);
                cx.stop_propagation();
            }
            return;
        }
        if self.stale
            || event.is_held
            || !self.resolve.as_ref().is_some_and(|o| !o.disabled)
            || mods.alt
            || mods.control
            || mods.shift
            || (mods.platform && key != "enter")
        {
            return;
        }
        let layout = self.layout();
        let regions: Vec<_> = layout
            .rows
            .iter()
            .enumerate()
            .filter_map(|(row, entry)| {
                let Row::Region {
                    side: None,
                    index,
                    sides,
                    ..
                } = entry
                else {
                    return None;
                };
                let file = layout.file_of(row);
                self.doc.files[file].revision.as_ref()?;
                Some(((file, *index), *sides, layout.tops[row]))
            })
            .collect();
        if regions.is_empty() {
            return;
        }
        let pos = regions.iter().position(|(r, _, _)| Some(*r) == self.region);
        let first = regions
            .iter()
            .position(|(_, _, top)| *top >= self.scroll_y)
            .unwrap_or(regions.len() - 1);
        let i = match (key, pos) {
            ("n", Some(i)) => (i + 1) % regions.len(),
            ("p", Some(i)) => (i + regions.len() - 1) % regions.len(),
            _ => pos.unwrap_or(first),
        };
        let ((file, index), sides, top) = regions[i];
        match key {
            "n" | "p" => {
                self.region = Some((file, index));
                self.scroll_to(top - HEADER_H, cx);
                cx.notify();
            }
            "enter"
                if mods.platform
                    && self
                        .choices
                        .get(&self.doc.files[file].path)
                        .is_some_and(|p| p.iter().any(Option::is_some)) =>
            {
                self.apply_choices(file, cx)
            }
            "0" if sides == 2 => self.choose(file, index, Base, cx),
            "b" if sides == 2 => self.choose(file, index, Both, cx),
            _ => {
                let Ok(n @ 1..=9) = key.parse::<usize>() else {
                    return;
                };
                if n > sides {
                    return;
                }
                self.choose(file, index, Side(n - 1), cx);
            }
        }
        cx.stop_propagation();
    }

    pub(super) fn controls(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Controls {
        self.ensure_metrics(&theme(cx), window);
        let geo = self.geometry(bounds);
        let mut out = Controls::default();
        if self.layout().rows.is_empty() {
            self.geo = Some(geo);
            return out;
        }
        self.reflow(geo, cx);
        self.geo = Some(geo);
        self.tick_autoscroll(window, cx);
        self.clamp_scroll();
        if self.stale {
            return out;
        }
        let layout = self.layout();
        let first = layout.row_at(self.scroll_y);
        let pinned = layout.file_of(first);
        let top = geo.top - self.scroll_y;
        let edge = (geo.top + HEADER_H).min(top + layout.file_bottom(pinned));
        let pin = layout.file_rows[pinned];
        let moves = self.moves();
        let rows = std::iter::once(pin).chain(first.max(pin + 1)..layout.rows.len());
        for row in rows {
            let y = top + layout.tops[row];
            if y >= geo.bottom {
                break;
            }
            let file = layout.file_of(row);
            let model = &self.doc.files[file];
            let offer = self
                .resolve
                .as_ref()
                .filter(|_| self.picks.is_none() && model.has_conflict);
            let y = if row == pin { edge - HEADER_H } else { y };
            if window.is_a11y_active() {
                let start = y.max(if row == pin { geo.top } else { edge });
                let end = (y + layout.tops[row + 1] - layout.tops[row]).min(geo.bottom);
                if end > start {
                    if let Some(label) = self.spoken(row, file, cx) {
                        out.place(
                            label.w(px(geo.right - geo.left)).h(px(end - start)),
                            point(px(geo.left), px(start)),
                            window,
                            cx,
                        );
                    }
                }
            }
            if row != pin && y + 2. < edge {
                continue;
            }
            let picks = self.choices.get(&model.path);
            let check = |cx: &Context<Self>, part: Part, label: String| {
                let state =
                    part.checked(self.picks.as_ref().and_then(|p| p.get(model.path.as_ref())));
                let id = SharedString::from(format!("split-{file}-{part:?}"));
                checkbox(
                    id,
                    label.clone(),
                    state,
                    cx,
                    cx.listener(move |_, _, _, cx| {
                        cx.emit(DiffEvent::Pick(file, part));
                    }),
                )
                .tooltip(tooltip(label))
                .block_mouse_except_scroll()
            };
            let review = self
                .review
                .as_ref()
                .filter(|_| self.picks.is_none())
                .and_then(|state| state.files.get(file))
                .filter(|f| f.path == model.path.as_ref());
            let feedback =
                |cx: &Context<Self>, hunk: Option<usize>, state: Option<bool>, label: String| {
                    let mut title = format!("Review {label} in {}", model.path);
                    if let Some(f) = review {
                        let owners = hunk
                            .and_then(|n| f.hunks.get(n - 1))
                            .map_or(&f.owners, |h| &h.owners);
                        let agents = owners
                            .iter()
                            .filter_map(|s| s.strip_prefix("agent:"))
                            .collect::<Vec<_>>();
                        if !agents.is_empty() {
                            title.push_str(&format!(" · Reviewed by {}", agents.join(", ")));
                        }
                    }
                    h_flex()
                        .gap(px(6.))
                        .child(
                            checkbox(
                                SharedString::from(format!("review-{file}-{hunk:?}")),
                                title.clone(),
                                state,
                                cx,
                                cx.listener(move |_, _, _, cx| {
                                    cx.emit(DiffEvent::Review {
                                        file,
                                        hunk,
                                        note: false,
                                    })
                                }),
                            )
                            .tooltip(tooltip(title)),
                        )
                        .child(label)
                        .child(
                            btn(("add-note", row), "Note")
                                .ghost()
                                .small()
                                .tooltip(format!("Leave a local note on {}", model.path))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(DiffEvent::Review {
                                        file,
                                        hunk,
                                        note: true,
                                    })
                                })),
                        )
                };
            if let Some(status) = self.review.as_ref().filter(|_| review.is_some()) {
                for (index, marker) in self
                    .markers
                    .on_row(file, &layout.rows[row])
                    .into_iter()
                    .enumerate()
                {
                    let Some(note) = marker.and_then(|index| status.notes.get(index)) else {
                        continue;
                    };
                    let id = note.id;
                    let x = if index == 1 { geo.mid + 1. } else { geo.left };
                    let label = format!(
                        "Show note from {}: {}",
                        note.author,
                        note.body.chars().take(160).collect::<String>()
                    );
                    out.place(
                        crate::ui::icon_btn(("line-note", id as usize), IconName::Edit)
                            .size(18., 13.)
                            .color(theme(cx).accent_strong)
                            .label(label.clone())
                            .tooltip(label)
                            .on_click(
                                cx.listener(move |_, _, _, cx| cx.emit(DiffEvent::OpenNote(id))),
                            ),
                        point(px(x + EDGE), px(y + (layout.line_h - 18.) / 2.)),
                        window,
                        cx,
                    );
                }
            }
            if let Some(moves) = moves.filter(|m| !m.links().is_empty()) {
                for cell in layout.rows[row]
                    .cells()
                    .filter(|c| c.no > 0 && c.kind != Kind::Context)
                {
                    let location = moves::location(file, cell);
                    let Some(link) = moves.at(location).filter(|l| l.start == location) else {
                        continue;
                    };
                    let Some(destination) = self.doc.files.get(link.other.file) else {
                        continue;
                    };
                    let code = match layout.rows[row] {
                        Row::Split { .. } if link.start.added => geo.right_code,
                        Row::Split { .. } => geo.left_code,
                        _ => geo.full_code,
                    };
                    let direction = if link.start.added { "from" } else { "to" };
                    let label = format!(
                        "{} lines moved {direction} {}:{} ({})",
                        link.lines,
                        destination.path,
                        link.other.line,
                        crate::shortcuts::display(cx, "⌥M")
                    );
                    let icon = if (link.start.file, link.start.line)
                        < (link.other.file, link.other.line)
                    {
                        IconName::ArrowDown
                    } else {
                        IconName::ArrowUp
                    };
                    let t = theme(cx);
                    let target = div()
                        .bg(if link.start.added {
                            t.add_gutter
                        } else {
                            t.del_gutter
                        })
                        .child(
                            crate::ui::icon_btn(("move", cell.line as usize), icon)
                                .size(geo.signw, geo.signw.min(13.))
                                .color(t.accent_strong)
                                .label(label.clone())
                                .tooltip(label)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.reveal_move(link.other, cx);
                                })),
                        );
                    out.place(
                        target,
                        point(
                            px(code - geo.signw),
                            px(y + (layout.line_h - geo.signw) / 2.),
                        ),
                        window,
                        cx,
                    );
                }
            }
            if self.picks.is_some() && model.pickable {
                for cell in layout.rows[row].cells().filter(|c| c.kind != Kind::Context) {
                    let id = cell.line;
                    let i = model.hunks.partition_point(|r| r.end <= id);
                    let Some(hunk) = model.hunks.get(i).filter(|r| r.contains(&id)) else {
                        continue;
                    };
                    let part = Part::Line(i, id - hunk.start);
                    let right =
                        cell.kind == Kind::Added && matches!(layout.rows[row], Row::Split { .. });
                    let x = if right { geo.mid + 1. } else { geo.left };
                    let label = self.line_label(cell, 160);
                    out.place(
                        check(cx, part, label),
                        point(px(x + 5.), px(y + (layout.line_h - 14.) / 2.)),
                        window,
                        cx,
                    );
                }
            }
            if !matches!(
                layout.rows[row],
                Row::Gap {
                    expand: Some(_),
                    ..
                } | Row::Region { .. }
                    | Row::FileHeader { .. }
                    | Row::PickHunk(_)
            ) {
                continue;
            }
            let mut group = h_flex().gap(px(6.)).block_mouse_except_scroll();
            let (y, height) = match (&layout.rows[row], offer) {
                (
                    Row::Gap {
                        expand: Some((i, shown)),
                        skipped,
                        ..
                    },
                    _,
                ) => {
                    let (i, shown, skipped) = (*i, *shown, *skipped);
                    if shown > 0 {
                        group = group.child(
                            btn(("fold-gap", row), "Collapse")
                                .small()
                                .ghost()
                                .expanded(true)
                                .tooltip(format!("Hide {shown} revealed lines in {}", model.path))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.expand(file, i, shown, 0, cx)
                                })),
                        );
                    }
                    if skipped > 0 {
                        let label = if skipped <= CONTEXT_STEP {
                            "Expand".to_owned()
                        } else {
                            format!("Show {CONTEXT_STEP} more")
                        };
                        group = group.child(
                            btn(("expand-gap", row), label)
                                .small()
                                .ghost()
                                .expanded(shown > 0)
                                .tooltip(format!(
                                    "Reveal unchanged lines in {} · {skipped} hidden",
                                    model.path
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.expand(file, i, shown, skipped, cx)
                                })),
                        );
                    }
                    (y, GAP_H)
                }
                (Row::PickHunk(i), _) => {
                    let Some(hunk) = self
                        .source
                        .as_ref()
                        .and_then(|diff| diff.files.get(file))
                        .and_then(|file| split::file_hunks(file).get(*i))
                    else {
                        continue;
                    };
                    let (adds, removes) = split::hunk_stats(hunk);
                    let label = format!(
                        "Hunk {}    {}    +{adds} −{removes}",
                        i + 1,
                        split::hunk_label(hunk)
                    );
                    let t = theme(cx);
                    group = group
                        .text_size(px(XS))
                        .font_family(t.mono.clone())
                        .text_color(t.text2)
                        .when_some(review, |group, f| {
                            let Some(h) = f.hunks.get(*i) else {
                                return group.child(label.clone());
                            };
                            let done = h.owners.iter().any(|s| s == jiji_core::review::HUMAN);
                            group.child(feedback(cx, Some(*i + 1), Some(done), label.clone()))
                        })
                        .when(review.is_none(), |group| {
                            group
                                .child(check(cx, Part::Hunk(*i), label.clone()))
                                .child(label)
                        });
                    (y, GAP_H)
                }
                (Row::FileHeader { .. }, _) if self.picks.is_some() => {
                    group = group
                        .text_size(px(SMALL))
                        .text_color(theme(cx).text2)
                        .child("File")
                        .child(check(cx, Part::File, format!("Select {}", model.path)));
                    (y, HEADER_H)
                }
                (Row::FileHeader { .. }, None) if review.is_some() => {
                    let f = review.unwrap();
                    let done = f.reviewed_by(jiji_core::review::HUMAN);
                    let mixed = !done
                        && f.hunks
                            .iter()
                            .any(|h| h.owners.iter().any(|s| s == jiji_core::review::HUMAN));
                    group = group
                        .text_size(px(SMALL))
                        .text_color(theme(cx).text2)
                        .child(feedback(cx, None, (!mixed).then_some(done), "File".into()));
                    (y, HEADER_H)
                }
                (Row::FileHeader { .. }, Some(offer)) if !offer.external => {
                    let n = picks.into_iter().flatten().flatten().count();
                    let (label, hint) = if n > 0 {
                        (
                            format!("Apply {n} of {}", model.regions),
                            "Apply this file’s choices and leave unpicked regions conflicted (⌘↵)"
                                .to_owned(),
                        )
                    } else if let Some(tool) = &offer.tool {
                        let waiting = offer.waiting.as_deref() == Some(&model.path);
                        let compact = geo.right - geo.left < 420.;
                        let label = match (waiting, compact) {
                            (true, true) => "Waiting…".to_owned(),
                            (true, false) => format!("Waiting for {tool}…"),
                            (false, true) => "Resolve…".to_owned(),
                            (false, false) => format!("Resolve in {tool}"),
                        };
                        (label, format!("Resolve {} in {tool}", model.path))
                    } else {
                        continue;
                    };
                    group = group.child(
                        btn(("resolve", file), label)
                            .small()
                            .armed(n > 0)
                            .disabled(offer.disabled)
                            .tooltip(hint)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.apply_choices(file, cx)),
                            ),
                    );
                    (y, HEADER_H)
                }
                (Row::Region {
                    index, side, sides, ..
                },Some(offer)) if model.revision.is_some() => {
                    let index = *index;
                    let picked = picks.and_then(|p| p[index]);
                    let mut buttons = Vec::new();
                    let mut add = |choice: RegionChoice, label: String, hint: &str| {
                        let id = SharedString::from(format!("pick-{row}-{choice:?}"));
                        let button = btn(id, label)
                            .small()
                            .selected(picked == Some(choice))
                            .disabled(offer.disabled)
                            .tooltip(format!("Region {} · {hint}", index + 1))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                window.focus(&this.focus, cx);
                                this.choose(file, index, choice, cx);
                            }));
                        buttons.push(button);
                    };
                    let height = if *sides == 2 && side.is_none() {
                        let compact = geo.right - geo.left < 365.;
                        add(
                            Side(0),
                            if compact { "1" } else { "Ours" }.into(),
                            "Keep side 1 (1) · Next / previous region (N / P)",
                        );
                        add(
                            Side(1),
                            if compact { "2" } else { "Theirs" }.into(),
                            "Keep side 2 (2)",
                        );
                        add(Both, "Both".into(), "Keep ours followed by theirs (B)");
                        add(Base, "Base".into(), "Keep the common base (0)");
                        REGION_H
                    } else if let (Some((i, _)), true) = (side, *sides > 2) {
                        add(
                            Side(*i),
                            format!("Use #{}", i + 1),
                            "Use this side of the conflict",
                        );
                        SIDE_H
                    } else {
                        continue;
                    };
                    group = group.children(buttons);
                    (y, height)
                }
                _ => continue,
            };
            let mut element = group.into_any_element();
            let space = AvailableSpace::MaxContent;
            let size = element.layout_as_root(size(space, space), window, cx);
            let left = if matches!(layout.rows[row], Row::PickHunk(_)) {
                geo.left + 5.
            } else {
                geo.right - THUMB_ZONE - 4. - f32::from(size.width)
            };
            let origin = point(px(left), px(y + (height - f32::from(size.height)) / 2.));
            element.prepaint_at(origin, window, cx);
            out.left.insert(row, left);
            out.elements.push(element);
        }
        out
    }
}
