//! The stack as a line into trunk: one station per pull request, the tip
//! at the top and trunk at the bottom, the way the graph draws it. Each
//! station carries its gates in columns (its branch against GitHub's, its
//! checks, its review) and what the plan on screen does to it this round.
//! A pull request that landed turns into history on trunk's line, and
//! someone else's that rests on the stack branches off it.

use std::collections::HashMap;

use gpui::{
    canvas, div, fill, point, prelude::*, px, AnyElement, Bounds, Context, FontWeight, Hsla,
    PathBuilder, Pixels, SharedString, Window,
};
use jiji_core::snapshot::RepoSnapshot;
use jiji_forge::{LandSegment, LandSegmentStatus, PrSummary, PublishStack, StackSegment};

use crate::logic::inspect::summary_of;
use crate::logic::landing::{
    checks_gate, landed_of, review_gate, sync_gate, Gate, Light, Note, NoteKind,
};
use crate::logic::text::{counted, short_id};
use crate::theme::{theme, Theme, RADIUS_S, ROW_H, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::{
    h_flex, icon, monogram, node_mark, ref_label, tooltip, truncated, trunk_label, v_flex,
    IconName, Mark, Tabbable as _, Tabular as _,
};
use crate::views::publish::PublishView;

/// Where the line runs across a row, and the room its gutter takes.
const RAIL_X: f32 = 28.;
const GUTTER: f32 = 52.;
/// A station, and how far its middle sits below the row's top: level
/// with the title beside it.
const STATION: f32 = 22.;
const STATION_Y: f32 = 21.;
const LINE_W: f32 = 3.;
/// Someone else's pull request sits this far off the line, on a spur.
const SPUR_DX: f32 = 24.;
const SPUR_STATION: f32 = 14.;
/// The gate columns, with words and without.
const GATE_W: f32 = 86.;
const REVIEW_W: f32 = 128.;
const GATE_NARROW: f32 = 30.;
const ROUND_W: f32 = 188.;
const ROW_PAD_Y: f32 = 10.;
const LINE_H: f32 = 22.;

/// How much of each row the detail has room for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Columns {
    /// Gates say their word beside their light.
    pub words: bool,
    /// The round's column, headed this; none in a mode that says nothing
    /// per pull request.
    pub round: Option<&'static str>,
}

/// What the line is drawn from.
pub(super) struct Line<'a> {
    pub stack: &'a PublishStack,
    pub snapshot: &'a RepoSnapshot,
    /// Where each segment stands in the landing story, when a land plan or
    /// a job says.
    pub landing: &'a [LandSegment],
    /// What the plan on screen does to each segment, by bookmark: `None`
    /// while the plan is out.
    pub notes: Option<&'a HashMap<String, Note>>,
    /// Someone else's pull requests this round points elsewhere, and where.
    pub retargets: &'a HashMap<u64, String>,
    pub columns: Columns,
    /// The stack's own line, as the graph draws it.
    pub hue: Hsla,
}

/// The paint behind a row: the line through it and where it stops.
#[derive(Clone, Copy)]
struct Track {
    up: Option<Hsla>,
    down: Option<Hsla>,
    /// A line passing through a row that has no station of its own.
    pass: Option<Hsla>,
    spur: Option<Spur>,
    /// History going on under trunk: a dashed stub.
    tail: Option<Hsla>,
    radius: f32,
}

#[derive(Clone, Copy)]
struct Spur {
    color: Hsla,
    /// The lowest of a spur's rows leaves the line here; the rest carry
    /// the spur on up.
    from_line: bool,
    up: bool,
}

fn vertical(window: &mut Window, x: Pixels, y0: Pixels, y1: Pixels, color: Hsla) {
    if y1 > y0 {
        window.paint_quad(fill(
            Bounds::from_corners(
                point(x - px(LINE_W / 2.), y0),
                point(x + px(LINE_W / 2.), y1),
            ),
            color,
        ));
    }
}

fn stroke(window: &mut Window, color: Hsla, dashed: bool, points: impl FnOnce(&mut PathBuilder)) {
    let mut builder = PathBuilder::stroke(px(LINE_W));
    if dashed {
        builder = builder.dash_array(&[px(2.), px(3.)]);
    }
    points(&mut builder);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

impl Track {
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window) {
        let x = bounds.left() + px(RAIL_X);
        let (top, bottom) = (bounds.top(), bounds.bottom());
        let cy = top + px(STATION_Y);
        if let Some(color) = self.pass {
            vertical(window, x, top, bottom, color);
        }
        if let Some(spur) = self.spur {
            let sx = x + px(SPUR_DX);
            let r = px(SPUR_STATION / 2.);
            if spur.from_line {
                // Off the line and onto the spur: the S-bend the graph
                // draws where a line changes track.
                let end = cy + r;
                let mid = end + (bottom - end) / 2.;
                stroke(window, spur.color, false, |path| {
                    path.move_to(point(x, bottom));
                    path.cubic_bezier_to(point(sx, end), point(x, mid), point(sx, mid));
                });
            } else {
                vertical(window, sx, cy + r, bottom, spur.color);
            }
            if spur.up {
                vertical(window, sx, top, cy - r, spur.color);
            }
            return;
        }
        let r = px(self.radius);
        if let Some(color) = self.up {
            vertical(window, x, top, cy - r, color);
        }
        if let Some(color) = self.down {
            vertical(window, x, cy + r, bottom, color);
        }
        if let Some(color) = self.tail {
            stroke(window, color, true, |path| {
                path.move_to(point(x, cy + r + px(3.)));
                path.line_to(point(x, bottom));
            });
        }
    }
}

fn track(spec: Track) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| spec.paint(bounds, window),
    )
    .absolute()
    .top_0()
    .left_0()
    .h_full()
    .w(px(GUTTER + SPUR_DX))
}

/// Something laid over the gutter at the station's place.
fn at_station(size: f32, dx: f32) -> gpui::Div {
    div()
        .absolute()
        .left(px(RAIL_X + dx - size / 2.))
        .top(px(STATION_Y - size / 2.))
        .size(px(size))
        .flex()
        .items_center()
        .justify_center()
}

impl PublishView {
    /// One gate, its light and (with room) its word, its sentence on hover.
    fn gate_cell(
        &self,
        id: String,
        column: &'static str,
        gate: Gate,
        width: f32,
        words: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let t = theme(cx);
        let (glyph, color) = match gate.light {
            Light::Pass => (IconName::Check, t.ok),
            Light::Wait => (IconName::Clock, t.warn),
            Light::Fail => (IconName::Close, t.danger),
            Light::Off => (IconName::Minus, t.text3),
        };
        let ink = match gate.light {
            Light::Pass | Light::Wait => t.text2,
            Light::Fail => t.danger,
            Light::Off => t.text3,
        };
        let tip = if words {
            gate.detail.clone()
        } else {
            format!("{}: {}", gate.word, gate.detail)
        };
        let mut cell = h_flex()
            .id(SharedString::from(id))
            .role(gpui::Role::Label)
            .aria_label(format!("{column}: {}", gate.word))
            .aria_description(gate.detail.clone())
            .w(px(width))
            .h(px(LINE_H))
            .flex_shrink_0()
            .gap(px(5.))
            .text_size(px(TEXT_XS))
            .text_color(ink)
            .tooltip(tooltip(tip))
            .child(icon(glyph, 12., color));
        if words {
            cell = cell.child(div().min_w_0().child(truncated(gate.word.to_owned())));
        }
        cell
    }

    /// A row's gates, or the room they take when the row has none to show.
    fn gates(
        &self,
        key: &str,
        gates: Option<[Gate; 3]>,
        number: Option<u64>,
        columns: Columns,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let widths = if columns.words {
            [GATE_W, GATE_W, REVIEW_W]
        } else {
            [GATE_NARROW; 3]
        };
        let hover = theme(cx).bg_hover;
        let mut row = h_flex().flex_shrink_0().gap(px(4.));
        match gates {
            Some(gates) => {
                let names = ["In sync", "Checks", "Review"];
                for (ix, (gate, width)) in gates.into_iter().zip(widths).enumerate() {
                    let cell = self.gate_cell(
                        format!("seg-gate-{key}-{ix}"),
                        names[ix],
                        gate,
                        width,
                        columns.words,
                        cx,
                    );
                    row = row.child(cell.when_some(number.filter(|_| ix == 1), |cell, number| {
                        cell.role(gpui::Role::Button)
                            .tabbable(cx)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(crate::views::feedback::show(number))
                    }));
                }
            }
            None => {
                for width in widths {
                    row = row.child(div().w(px(width)).flex_shrink_0());
                }
            }
        }
        row
    }

    /// What the round does to a row, in its own column.
    fn round_cell(
        &self,
        key: &str,
        note: Option<&Note>,
        loading: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let cell = v_flex().w(px(ROUND_W)).flex_shrink_0().min_w_0();
        if loading {
            return cell
                .child(
                    div()
                        .h(px(LINE_H))
                        .flex()
                        .items_center()
                        .child(crate::ui::motion::breathing(
                            SharedString::from(format!("round-{key}")),
                            div()
                                .h(px(8.))
                                .w(px(96.))
                                .rounded(px(RADIUS_S))
                                .bg(Theme::fade(t.text1, 0.08)),
                        )),
                )
                .into_any_element();
        }
        let Some(note) = note else {
            return cell.into_any_element();
        };
        let (glyph, color, ink) = match note.kind {
            NoteKind::Lands => (IconName::GitMerge, t.accent_strong, t.accent_strong),
            NoteKind::Publishes => (IconName::ArrowUp, t.accent_strong, t.accent_strong),
            NoteKind::Landed => (IconName::Check, t.ok, t.ok),
            NoteKind::Settled => (IconName::Check, t.ok, t.text2),
            NoteKind::Moves => (IconName::ArrowDown, t.text2, t.text2),
            NoteKind::Waits => (IconName::Clock, t.warn, t.text2),
            NoteKind::Queued => (IconName::Dot, t.text3, t.text3),
            NoteKind::Blocked => (IconName::CircleAlert, t.danger, t.danger),
        };
        let spoken = match &note.detail {
            Some(detail) => format!("{}, {detail}", note.text),
            None => note.text.clone(),
        };
        let mut cell = cell
            .id(SharedString::from(format!("round-{key}")))
            .role(gpui::Role::Label)
            .aria_label(spoken)
            .child(
                h_flex()
                    .h(px(LINE_H))
                    .gap(px(6.))
                    .min_w_0()
                    .text_size(px(TEXT_S))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink)
                    .child(icon(glyph, 13., color))
                    .child(div().min_w_0().child(truncated(note.text.clone()))),
            );
        if let Some(detail) = &note.detail {
            cell = cell.child(
                div()
                    .pl(px(19.))
                    .min_w_0()
                    .text_size(px(TEXT_XS))
                    .text_color(t.text3)
                    .child(truncated(detail.clone())),
            );
        }
        cell.into_any_element()
    }

    /// The pull request's number, which opens it on GitHub.
    fn pr_link(&self, key: &str, number: u64, url: String, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        div()
            .id(SharedString::from(format!("seg-pr-{key}")))
            .role(gpui::Role::Link)
            .aria_label(format!("Pull request #{number}"))
            .aria_description(format!("Open on {}", self.provider(cx).name()))
            .tabbable(cx)
            .flex_shrink_0()
            .font_family(t.mono.clone())
            .text_size(px(TEXT_S))
            .text_color(t.text3)
            .tabular()
            .cursor_pointer()
            .hover(|style| style.text_color(t.accent_strong))
            .tooltip(tooltip(format!(
                "Open pull request #{number} on {}",
                self.provider(cx).name()
            )))
            .on_mouse_down(
                gpui::MouseButton::Right,
                crate::views::menu::pr_menu(number),
            )
            .on_click(move |_, _, cx| crate::open_url(cx, &url))
            .child(format!("#{number}"))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_station(
        &self,
        line: &Line,
        segment: &StackSegment,
        index: usize,
        up: Option<Hsla>,
        down: Option<Hsla>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let key = segment
            .bookmark
            .clone()
            .unwrap_or_else(|| index.to_string());
        let planned = line
            .landing
            .iter()
            .find(|item| Some(&item.bookmark) == segment.bookmark.as_ref());
        let status = planned.map(|item| &item.status);
        let merged = match status {
            Some(LandSegmentStatus::Merged { number, url }) => Some((*number, url.clone())),
            _ => None,
        };
        let next = matches!(
            status,
            Some(LandSegmentStatus::Landing | LandSegmentStatus::Waiting)
        );
        let pr: Option<&PrSummary> = planned
            .and_then(|item| item.pr.as_ref())
            .or(segment.pr.as_ref());
        let open = self.open.contains(&format!("segment-{key}"));
        let hue = line.hue;

        // The station: a numbered ring on the stack's line, filled for the
        // one that lands next, dashed while it has no pull request; a
        // landed one is history now, a diamond on trunk's line.
        let (radius, station) = if merged.is_some() {
            (
                8.,
                at_station(16., 0.)
                    .child(node_mark(Mark::Base, t.ok, 16.))
                    .into_any_element(),
            )
        } else {
            let ring = at_station(STATION, 0.)
                .rounded(px(STATION / 2.))
                .border(px(2.5))
                .border_color(hue)
                .text_size(px(TEXT_XS))
                .font_weight(FontWeight::BOLD)
                .tabular()
                .child((index + 1).to_string());
            (
                STATION / 2.,
                if next {
                    ring.bg(hue).text_color(t.bg1)
                } else if pr.is_none() {
                    ring.border_dashed().bg(t.bg1).text_color(hue)
                } else {
                    ring.bg(t.bg1).text_color(hue)
                }
                .into_any_element(),
            )
        };

        let mut first = h_flex().gap(px(8.)).min_w_0().h(px(LINE_H));
        let number = merged
            .clone()
            .or_else(|| pr.map(|pr| (pr.number, pr.url.clone())));
        if let Some((number, url)) = number {
            first = first.child(self.pr_link(&key, number, url, cx));
        }
        first = first.child(
            div()
                .min_w(px(40.))
                .flex_shrink_1()
                .text_size(px(TEXT_M))
                .font_weight(if next {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if merged.is_some() { t.text2 } else { t.text1 })
                .child(truncated(
                    pr.map_or_else(|| segment.title.clone(), |pr| pr.title.clone()),
                )),
        );
        if pr.is_some_and(|pr| pr.is_draft) && merged.is_none() {
            first = first.child(crate::ui::tag("Draft", t.text3));
        }

        let mut second = h_flex()
            .gap(px(10.))
            .min_w_0()
            .h(px(20.))
            .overflow_hidden()
            .text_size(px(TEXT_XS))
            .text_color(t.text3);
        let new = self.series_active()
            && segment.bookmark.as_ref().is_some_and(|name| {
                !line
                    .snapshot
                    .bookmarks
                    .iter()
                    .any(|b| b.is_local && b.name == *name)
            })
            && !segment.changes.is_empty();
        second = match &segment.bookmark {
            Some(bookmark) if new => {
                let id = segment.changes[0].id.clone();
                let name = bookmark.clone();
                second
                    .child(
                        ref_label(None, name.clone(), cx)
                            .flex_shrink_1()
                            .min_w_0()
                            .max_w(px(240.)),
                    )
                    .child(self.text_button(
                        SharedString::from(format!("edit-series-{id}")),
                        "Edit branch",
                        move |this, w, cx| this.edit_branch(id.clone(), name.clone(), w, cx),
                        cx,
                    ))
            }
            Some(bookmark) => second.child(
                ref_label(None, bookmark.clone(), cx)
                    .id(SharedString::from(format!("seg-ref-{key}")))
                    .flex_shrink_1()
                    .min_w_0()
                    .max_w(px(240.))
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        crate::views::menu::bookmark_menu(bookmark.clone(), None),
                    ),
            ),
            None => second.child(
                div()
                    .id(SharedString::from(format!("seg-new-{key}")))
                    .flex_shrink_0()
                    .tooltip(tooltip("Branch name is chosen when publishing"))
                    .child("new branch"),
            ),
        };
        if !segment.changes.is_empty() {
            let toggle = format!("segment-{key}");
            second = second.child(
                h_flex()
                    .id(SharedString::from(format!("seg-changes-{key}")))
                    .role(gpui::Role::Button)
                    .aria_label(counted(segment.changes.len(), "change"))
                    .aria_expanded(open)
                    .tabbable(cx)
                    .flex_shrink_0()
                    .gap(px(3.))
                    .cursor_pointer()
                    .hover(|style| style.text_color(t.text1))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_open(&toggle, cx)))
                    .child(counted(segment.changes.len(), "change"))
                    .child(icon(
                        if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                        11.,
                        t.text3,
                    )),
            );
        }
        if !self.series_active()
            && index + 1 < line.stack.segments.len()
            && merged.is_none()
            && !segment.changes.is_empty()
        {
            if let Some(name) = segment.bookmark.clone() {
                second = second.child(self.text_button(
                    SharedString::from(format!("seg-through-{key}")),
                    "Plan through here",
                    move |this, _, cx| this.target_through(Some(name.clone()), cx),
                    cx,
                ));
            }
        }
        // A pull request that was someone else's and was taken over says
        // so where its row was, with the way back beside it.
        if let (Some(taken), false) = (&segment.taken_over, merged.is_some()) {
            let number = taken.number;
            let from = taken
                .author
                .as_ref()
                .map_or_else(|| "its author".to_owned(), |login| format!("@{login}"));
            let who = taken.author.clone().unwrap_or_default();
            second = second
                .child(
                    h_flex()
                        .id(SharedString::from(format!("seg-taken-{key}")))
                        .debug_selector(move || format!("seg-taken-{number}"))
                        .min_w_0()
                        .gap(px(5.))
                        .text_color(t.text2)
                        .tooltip(tooltip(format!(
                            "Taken over from {from}: its branch is a bookmark here. Publish \
                             pushes it with the stack and Land merges it. A push goes \
                             through only if the branch is where the last fetch saw it"
                        )))
                        .child(monogram(&who, &crate::ui::initials(&who), 14., true, cx))
                        .child(
                            div()
                                .min_w_0()
                                .child(truncated(format!("Taken over from {from}"))),
                        ),
                )
                .child(
                    div()
                        .debug_selector(move || format!("give-back-{number}"))
                        .flex_shrink_0()
                        .child(self.text_button(
                            SharedString::from(format!("give-back-{number}")),
                            "Give back",
                            move |this, _, cx| this.ask_give_back(number, cx),
                            cx,
                        )),
                );
        }

        let mut main = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(2.))
            .child(first)
            .child(second);
        if open {
            main = main.child(self.render_changes(&key, segment, line.snapshot, cx));
        }

        let gates = (merged.is_none()).then(|| {
            let states = &line.snapshot.bookmarks;
            [
                sync_gate(
                    if new {
                        None
                    } else {
                        segment.bookmark.as_deref()
                    },
                    states,
                    pr.is_some(),
                ),
                checks_gate(pr),
                review_gate(pr),
            ]
        });
        let note = segment
            .bookmark
            .as_ref()
            .and_then(|bookmark| line.notes.and_then(|notes| notes.get(bookmark)));
        let landed_note;
        let note = match (note, &merged) {
            (None, Some(_)) => {
                landed_note = Note {
                    kind: NoteKind::Landed,
                    text: "Landed".into(),
                    detail: None,
                };
                Some(&landed_note)
            }
            (note, _) => note,
        };
        let asked = segment
            .taken_over
            .as_ref()
            .is_some_and(|taken| self.takeover_for == Some(taken.number));
        let mut row = div()
            .relative()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.))
            .pl(px(GUTTER))
            .pr(px(16.))
            .py(px(ROW_PAD_Y))
            .when(asked, |row| {
                let who = segment
                    .taken_over
                    .as_ref()
                    .and_then(|taken| taken.author.as_deref())
                    .map_or(hue, |login| t.identity(login));
                row.bg(Theme::fade(who, if t.is_dark() { 0.12 } else { 0.08 }))
                    .child(crate::ui::lead_bar_in(who))
            })
            .child(track(Track {
                up,
                down,
                pass: None,
                spur: None,
                tail: None,
                radius,
            }))
            .child(station)
            .child(main)
            .child(self.gates(&key, gates, pr.map(|pr| pr.number), line.columns, cx));
        if line.columns.round.is_some() {
            row = row.child(self.round_cell(
                &key,
                note,
                line.notes.is_none() && merged.is_none(),
                cx,
            ));
        }
        row.into_any_element()
    }

    /// The changes a segment holds, each with the graph's mark, in order.
    fn render_changes(
        &self,
        key: &str,
        segment: &StackSegment,
        snapshot: &RepoSnapshot,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let t = theme(cx);
        let mut changes = v_flex().mt(px(4.)).mb(px(2.));
        for (ix, change) in segment.changes.iter().enumerate().rev() {
            let (app, id) = (self.app.clone(), change.id.clone());
            let title = match summary_of(&change.description) {
                "" => "Untitled change",
                title => title,
            };
            let (mark, hue) = crate::ui::mark_for(snapshot, &change.id, &t).unwrap_or((
                Mark::Station { filled: false },
                line_hue(snapshot, &change.id, &t),
            ));
            let short = short_id(&change.change_id, 8).to_owned();
            let prefix = short.chars().take(2).collect::<String>();
            let rest = short.chars().skip(2).collect::<String>();
            changes = changes.child(
                h_flex()
                    .id(SharedString::from(format!("seg-change-{key}-{ix}")))
                    .role(gpui::Role::Button)
                    .aria_label(format!("{title}, {}", change.id))
                    .aria_description("Review this change on the workbench")
                    .tabbable(cx)
                    .gap(px(8.))
                    .h(px(26.))
                    .mx(px(-6.))
                    .px(px(6.))
                    .rounded(px(RADIUS_S))
                    .text_size(px(TEXT_S))
                    .text_color(t.text2)
                    .cursor_pointer()
                    .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
                    .tooltip(tooltip("Review this change on the workbench"))
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        crate::views::menu::change_menu(change.id.clone()),
                    )
                    .on_click(move |_, _, cx| {
                        app.update(cx, |model, cx| model.reveal_change(id.clone(), cx))
                    })
                    .child(node_mark(mark, hue, 10.))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_XS))
                            .child(
                                div()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(hue)
                                    .child(prefix),
                            )
                            .child(div().text_color(t.text3).child(rest)),
                    )
                    .child(div().flex_1().min_w_0().child(truncated(title.to_owned()))),
            );
        }
        changes
    }

    /// Someone else's pull request resting on the stack: off the line on
    /// a spur, in its author's hue, plainly not one of the stack's own.
    #[allow(clippy::too_many_arguments)]
    fn render_other(
        &self,
        line: &Line,
        other: &PrSummary,
        pass: Option<Hsla>,
        spur: (bool, bool),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let login = other.author.clone().unwrap_or_default();
        let hue = if login.is_empty() {
            t.text3
        } else {
            t.identity(&login)
        };
        let url = other.url.clone();
        let number = other.number;
        let who = if login.is_empty() {
            "someone else".to_owned()
        } else {
            format!("@{login}")
        };
        let link = h_flex()
            .id(SharedString::from(format!("seg-other-{}", other.number)))
            .debug_selector(move || format!("seg-other-{number}"))
            .role(gpui::Role::Link)
            .aria_label(format!(
                "Pull request {}, someone else's, based on {}",
                other.by_author(),
                other.base_branch
            ))
            .aria_description(format!("Open on {}", self.provider(cx).name()))
            .tabbable(cx)
            .gap(px(8.))
            .min_w_0()
            .h(px(LINE_H))
            .cursor_pointer()
            .tooltip(tooltip(
                "Someone else's pull request on this stack: its branch is not a \
                 bookmark here. Publish and Land never merge it and never push to \
                 its branch; Land points it at trunk when its base lands. Take over \
                 makes it a part of this stack",
            ))
            .on_click(move |_, _, cx| crate::open_url(cx, &url))
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(t.mono.clone())
                    .text_size(px(TEXT_S))
                    .text_color(t.text3)
                    .tabular()
                    .child(format!("#{}", other.number)),
            )
            .child(
                div()
                    .min_w(px(40.))
                    .flex_shrink_1()
                    .text_size(px(TEXT_M))
                    .text_color(t.text2)
                    .hover(|style| style.text_color(t.text1))
                    .child(truncated(other.title.clone())),
            );
        let second = h_flex()
            .gap(px(8.))
            .min_w_0()
            .h(px(20.))
            .text_size(px(TEXT_XS))
            .text_color(t.text3)
            .child(monogram(
                &login,
                &crate::ui::initials(&login),
                14.,
                true,
                cx,
            ))
            .child(div().flex_shrink_0().text_color(hue).child(who))
            .child(
                ref_label(None, other.head_branch.clone(), cx)
                    .flex_shrink_1()
                    .min_w_0()
                    .max_w(px(220.)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .child(format!("on {}", other.base_branch)),
            )
            .child(
                div()
                    .debug_selector(move || format!("take-over-{number}"))
                    .flex_shrink_0()
                    .child(self.text_button(
                        SharedString::from(format!("take-over-{number}")),
                        "Take over",
                        move |this, _, cx| this.ask_take_over(number, cx),
                        cx,
                    )),
            );
        let theirs = Gate {
            light: Light::Off,
            word: "Theirs",
            detail: "Their branch is not a bookmark here: Jiji never pushes to it".into(),
        };
        let note = match line.retargets.get(&other.number) {
            Some(base) => Note {
                kind: NoteKind::Moves,
                text: format!("Retargets to {base}"),
                detail: Some("their branch is left alone".into()),
            },
            None => Note {
                kind: NoteKind::Queued,
                text: "Not landed here".into(),
                detail: Some("its author lands it".into()),
            },
        };
        let key = format!("other-{number}");
        // The pull request the verdict is asking about wears its author's
        // hue across its row, the way a selection wears its line's.
        let asked = self.takeover_for == Some(number);
        let mut row = div()
            .relative()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.))
            .pl(px(GUTTER + SPUR_DX))
            .pr(px(16.))
            .py(px(ROW_PAD_Y))
            .when(asked, |row| {
                row.bg(Theme::fade(hue, if t.is_dark() { 0.12 } else { 0.08 }))
                    .child(crate::ui::lead_bar_in(hue))
            })
            .child(track(Track {
                up: None,
                down: None,
                pass,
                spur: Some(Spur {
                    color: Theme::fade(hue, 0.85),
                    from_line: spur.0,
                    up: spur.1,
                }),
                tail: None,
                radius: SPUR_STATION / 2.,
            }))
            .child(
                at_station(SPUR_STATION, SPUR_DX)
                    .rounded(px(SPUR_STATION / 2.))
                    .border_2()
                    .border_color(hue)
                    .bg(t.bg1),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(link)
                    .child(second),
            )
            .child(self.gates(
                &key,
                Some([theirs, checks_gate(Some(other)), review_gate(Some(other))]),
                Some(other.number),
                line.columns,
                cx,
            ));
        if line.columns.round.is_some() {
            row = row.child(self.round_cell(&key, Some(&note), false, cx));
        }
        row.into_any_element()
    }

    /// Trunk, where the line lands: history's diamond, the branch, and
    /// what it holds now.
    fn render_trunk(&self, line: &Line, up: Hsla, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        let history = Theme::blend(t.text3, 0.8, t.bg1);
        let base = if line.stack.base.is_empty() {
            line.snapshot.trunk_bookmark.clone()
        } else {
            line.stack.base.clone()
        };
        let tip = line
            .snapshot
            .bookmarks
            .iter()
            .find(|bookmark| bookmark.name == base && bookmark.is_local)
            .and_then(|bookmark| {
                line.snapshot
                    .nodes
                    .iter()
                    .find(|node| node.id == bookmark.target)
            });
        let mut facts = h_flex()
            .gap(px(8.))
            .min_w_0()
            .h(px(LINE_H))
            .child(trunk_label(base.clone(), cx));
        if let Some(node) = tip {
            facts = facts
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(t.mono.clone())
                        .text_size(px(TEXT_XS))
                        .text_color(t.text3)
                        .child(short_id(&node.change_id, 8).to_owned()),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(px(TEXT_S))
                        .text_color(t.text3)
                        .child(truncated(summary_of(&node.description).to_owned())),
                );
        }
        div()
            .relative()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.))
            .pl(px(GUTTER))
            .pr(px(16.))
            .pt(px(ROW_PAD_Y))
            .pb(px(ROW_PAD_Y + 6.))
            .child(track(Track {
                up: Some(up),
                down: None,
                pass: None,
                spur: None,
                tail: Some(history),
                radius: 8.,
            }))
            .child(at_station(16., 0.).child(node_mark(Mark::Base, history, 16.)))
            .child(facts.flex_1())
            .into_any_element()
    }

    /// The line's head: what the line is and how far it has landed, over
    /// the columns the rows fill.
    fn render_line_head(&self, line: &Line, cx: &Context<Self>) -> AnyElement {
        let t = theme(cx);
        let published = line.stack.pr_count > 0;
        let total = line.stack.segments.len();
        let (landed, _) = landed_of(line.landing);
        let label = |text: &'static str, width: f32| {
            div()
                .w(px(width))
                .flex_shrink_0()
                .text_size(px(TEXT_XS))
                .text_color(t.text3)
                .child(text)
        };
        let mut head = h_flex()
            .flex_shrink_0()
            .h(px(ROW_H))
            .gap(px(12.))
            .pl(px(16.))
            .pr(px(16.))
            .bg(t.recess)
            .border_b_1()
            .border_color(t.border2)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(8.))
                    .text_size(px(TEXT_S))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text2)
                            .child(if published {
                                "Landing order"
                            } else {
                                "Segments"
                            }),
                    )
                    .when(published, |el| {
                        el.child(self.landing_blocks(line, cx)).child(
                            div()
                                .flex_shrink_0()
                                .text_color(t.text3)
                                .tabular()
                                .child(format!("{landed} of {total} landed")),
                        )
                    })
                    .when(!published, |el| {
                        el.child(div().text_color(t.text3).tabular().child(total.to_string()))
                    }),
            );
        let words = line.columns.words;
        let mut gates = h_flex().flex_shrink_0().gap(px(4.));
        for (ix, (name, glyph, width)) in [
            ("In sync", IconName::Branch, GATE_W),
            ("Checks", IconName::Check, GATE_W),
            ("Review", IconName::Eye, REVIEW_W),
        ]
        .into_iter()
        .enumerate()
        {
            gates = gates.child(if words {
                label(name, width).into_any_element()
            } else {
                // No room for the word: the column's glyph, named on hover.
                h_flex()
                    .id(("gate-head", ix))
                    .w(px(GATE_NARROW))
                    .flex_shrink_0()
                    .tooltip(tooltip(name))
                    .child(icon(glyph, 12., t.text3))
                    .into_any_element()
            });
        }
        head = head.child(gates);
        if let Some(round) = line.columns.round {
            head = head.child(label(round, ROUND_W));
        }
        head.into_any_element()
    }

    /// One block per pull request, the way the diffstat counts lines:
    /// landed ones in the ok hue, the next in the stack's, the rest
    /// waiting.
    fn landing_blocks(&self, line: &Line, cx: &Context<Self>) -> gpui::Div {
        let t = theme(cx);
        let mut row = h_flex().flex_shrink_0().gap(px(1.5));
        for segment in &line.stack.segments {
            let status = line
                .landing
                .iter()
                .find(|item| Some(&item.bookmark) == segment.bookmark.as_ref())
                .map(|item| &item.status);
            let color = match status {
                Some(LandSegmentStatus::Merged { .. }) => t.ok,
                Some(LandSegmentStatus::Landing | LandSegmentStatus::Waiting) => line.hue,
                _ => t.border1,
            };
            row = row.child(div().size(px(7.)).rounded(px(1.5)).bg(color));
        }
        row
    }

    /// The whole line: its head, a row per pull request from the tip down,
    /// someone else's on spurs above the branch they rest on, and trunk.
    pub(super) fn render_line(
        &self,
        line: Line,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Vec<AnyElement>) {
        let t = theme(cx);
        let history = Theme::blend(t.text3, 0.8, t.bg1);
        let segments = &line.stack.segments;
        let merged = |segment: &StackSegment| {
            line.landing.iter().any(|item| {
                Some(&item.bookmark) == segment.bookmark.as_ref()
                    && matches!(item.status, LandSegmentStatus::Merged { .. })
            })
        };
        // The line below a station: history once it landed, the stack's
        // own until then.
        let below = |segment: &StackSegment| if merged(segment) { history } else { line.hue };
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, segment) in segments.iter().enumerate().rev() {
            // Each of someone else's pull requests goes over the branch of
            // the stack it rests on, directly or through another one.
            let mut bases: Vec<&str> = segment.bookmark.as_deref().into_iter().collect();
            let mut here: Vec<&PrSummary> = Vec::new();
            for other in &line.stack.others {
                if bases.contains(&other.base_branch.as_str()) {
                    bases.push(&other.head_branch);
                    here.push(other);
                }
            }
            let above = segments.get(index + 1).map(below);
            for (ix, other) in here.iter().enumerate().rev() {
                rows.push(self.render_other(
                    &line,
                    other,
                    above,
                    (ix == 0, ix + 1 < here.len()),
                    cx,
                ));
            }
            let up = above.or_else(|| {
                here.first().map(|other| {
                    other
                        .author
                        .as_deref()
                        .map_or(t.text3, |login| Theme::fade(t.identity(login), 0.85))
                })
            });
            rows.push(self.render_station(&line, segment, index, up, Some(below(segment)), cx));
        }
        let into = segments.first().map_or(line.hue, below);
        rows.push(self.render_trunk(&line, into, cx));
        (self.render_line_head(&line, cx), rows)
    }
}

/// The hue of the line a change rides, or the accent.
fn line_hue(snapshot: &RepoSnapshot, id: &str, t: &Theme) -> Hsla {
    crate::ui::line_of(snapshot, id, t).unwrap_or(t.accent)
}
