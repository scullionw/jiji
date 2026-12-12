//! Only visible controls become GPUI elements. The painted rows and sticky
//! headers reserve their measured widths, including while scrolling.

use super::*;
use crate::ui::{btn, h_flex};
use gpui::{size, AnyElement, AvailableSpace, KeyDownEvent};
use RegionChoice::*;

#[derive(Default)]
pub(super) struct Controls {
    pub elements: Vec<AnyElement>,
    pub left: HashMap<usize, f32>,
}

impl DiffSurface {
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
        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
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
        self.geo = Some(geo);
        let mut out = Controls::default();
        if self.layout().rows.is_empty() {
            return out;
        }
        self.tick_autoscroll(window, cx);
        self.clamp_scroll();
        let Some(offer) = self.resolve.as_ref().filter(|_| !self.stale) else {
            return out;
        };
        let layout = self.layout();
        let first = layout.row_at(self.scroll_y);
        let pinned = layout.file_of(first);
        let top = geo.top - self.scroll_y;
        let edge = (geo.top + HEADER_H).min(top + layout.file_bottom(pinned));
        let rows = std::iter::once(layout.file_rows[pinned]).chain(first..layout.rows.len());
        for row in rows {
            let y = top + layout.tops[row];
            if y >= geo.bottom {
                break;
            }
            let file = layout.file_of(row);
            let model = &self.doc.files[file];
            if !model.has_conflict {
                continue;
            }
            let is_pinned = row == layout.file_rows[pinned];
            if is_pinned && out.left.contains_key(&row) {
                continue;
            }
            if !is_pinned && y + 2. < edge {
                continue;
            }
            let picks = self.choices.get(&model.path);
            let mut group = h_flex().gap(px(4.)).block_mouse_except_scroll();
            let (y, height) = match &layout.rows[row] {
                Row::FileHeader { .. } => {
                    let n = picks.into_iter().flatten().flatten().count();
                    let (label, hint) =
                        if n > 0 {
                            (format!("Apply {n} of {}", model.regions),
                            "Apply this file’s choices and leave unpicked regions conflicted (⌘↵)")
                        } else if let Some(tool) = &offer.tool {
                            let waiting = offer.waiting.as_deref() == Some(&model.path);
                            (
                                if waiting {
                                    format!("Waiting for {tool}…")
                                } else {
                                    format!("Resolve in {tool}")
                                },
                                "Open the file in the external merge tool",
                            )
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
                    (if is_pinned { edge - HEADER_H } else { y }, HEADER_H)
                }
                Row::Region {
                    index, side, sides, ..
                } if model.revision.is_some() => {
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
            let left = geo.right - THUMB_ZONE - 4. - f32::from(size.width);
            let origin = point(px(left), px(y + (height - f32::from(size.height)) / 2.));
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                element.prepaint_at(origin, window, cx);
            });
            out.left.insert(row, left);
            out.elements.push(element);
        }
        out
    }
}
