//! Mutable work across open and pinned repositories. Opening the overview
//! never starts watchers, scans a checkout, looks up a token or fetches.
use super::dialog;
use crate::app::{app, UiIntent};
use crate::theme::{theme, Theme, TEXT_S, TEXT_XS};
use crate::ui::{
    btn, focus::Trap, h_flex, icon, icon_btn, input::field, popover, scrollbar, selectable,
    truncated, v_flex, vertical_only, wrapped, IconName, InputEvent, NodeExt as _, ScrollY as _,
    TextInput,
};
use gpui::{
    div, prelude::*, px, AnyElement, AnyView, App, ClipboardItem, Context, Entity, FontWeight,
    Role, ScrollHandle, ScrollStrategy, SharedString, UniformListScrollHandle, Window,
};
use jiji_core::{
    overview::{Lane, Work},
    snapshot::SnapshotView,
    RepoSnapshot,
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

mod reviews;

struct Project {
    name: String,
    path: String,
    operation: String,
    lanes: Vec<(Lane, String)>,
    truncated: bool,
    error: Option<String>,
}
impl Project {
    fn read(snapshot: &RepoSnapshot) -> Self {
        let prefix = format!("{} {}", snapshot.repo_name, snapshot.repo_path).to_lowercase();
        let lanes = jiji_core::overview::lanes(snapshot)
            .into_iter()
            .map(|lane| {
                let search = format!("{prefix} {}", lane.search_text());
                (lane, search)
            })
            .collect();
        Self {
            name: snapshot.repo_name.clone(),
            path: snapshot.repo_path.clone(),
            operation: jiji_core::overview::recorded_operation(snapshot)
                .unwrap_or_default()
                .to_owned(),
            lanes,
            truncated: snapshot.truncated,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    project: usize,
    lane: usize,
    depth: Option<usize>,
}

struct Overview {
    owner: gpui::Entity<crate::app::AppModel>,
    input: Entity<TextInput>,
    projects: Vec<Project>,
    rows: Vec<Row>,
    expanded: HashSet<(usize, usize)>,
    active: usize,
    attention: bool,
    scanning: bool,
    extra: usize,
    epoch: u64,
    selection: u64,
    files: Option<Result<Arc<Vec<String>>, String>>,
    reviews: Option<reviews::Stack>,
    _keys: gpui::Subscription,
    trap: Trap,
    scroll: UniformListScrollHandle,
    detail: ScrollHandle,
    paths: UniformListScrollHandle,
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Overview>| {
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Filter workstreams")
                .placeholder("Filter by repository, workspace, change, bookmark or status…")
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::Change => {
                this.active = 0;
                this.rows.clear();
                this.filter(cx);
            }
            InputEvent::Submit => {
                if let Some(stack) = &this.reviews {
                    this.open_review(stack.current, cx);
                } else {
                    this.open(None, cx);
                }
            }
            _ => {}
        })
        .detach();
        let target = window.window_handle();
        let panel = cx.weak_entity();
        // TextInput normally owns the cursor keys. Empty filters leave
        // horizontal movement free to traverse the tree.
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != target
                || app(window, cx).read(cx).overlay != Some(crate::app::Overlay::Overview)
            {
                return;
            }
            let stroke = &event.keystroke;
            if crate::shortcuts::matches(cx, "find", stroke) {
                let _ = panel.update(cx, |this, cx| {
                    this.input.update(cx, |field, cx| {
                        field.focus(window, cx);
                        field.select_all_text(cx);
                    });
                    cx.stop_propagation();
                    window.prevent_default();
                });
                return;
            }
            let toggle = crate::shortcuts::matches(cx, "review", stroke);
            let back = !stroke.modifiers.modified() && stroke.key == "escape";
            if toggle || back {
                let _ = panel.update(cx, |this, cx| {
                    // A bare letter remapped in the workbench must still
                    // type into the filter.
                    if toggle
                        && !stroke.modifiers.platform
                        && !stroke.modifiers.control
                        && this.input.read(cx).is_focused(window)
                    {
                        return;
                    }
                    if this.reviews.is_some() {
                        this.reviews = None;
                    } else if toggle {
                        this.review_stack(cx);
                    } else {
                        return;
                    }
                    this.input.update(cx, |field, cx| field.focus(window, cx));
                    cx.notify();
                    cx.stop_propagation();
                    window.prevent_default();
                });
                return;
            }
            if stroke.modifiers.modified()
                || !matches!(stroke.key.as_str(), "right" | "left" | "up" | "down")
            {
                return;
            }
            let _ = panel.update(cx, |this, cx| {
                if !this.input.read(cx).is_focused(window) {
                    return;
                }
                match stroke.key.as_str() {
                    "up" | "down" if this.reviews.is_some() => {
                        this.step_review(stroke.key == "down", cx)
                    }
                    "left" | "right" if this.input.read(cx).is_empty() => {
                        this.branch(stroke.key == "right", cx)
                    }
                    "up" if this.active > 0 => this.select(this.active - 1, cx),
                    "down" if this.active + 1 < this.rows.len() => this.select(this.active + 1, cx),
                    _ => return,
                }
                cx.stop_propagation();
                window.prevent_default();
            });
        });
        let mut view = Overview {
            owner: app(window, cx),
            _keys: keys,
            input,
            projects: Vec::new(),
            rows: Vec::new(),
            expanded: HashSet::new(),
            active: 0,
            attention: false,
            scanning: false,
            extra: 0,
            epoch: 0,
            selection: 0,
            files: None,
            reviews: None,
            trap: Trap::new(cx),
            scroll: UniformListScrollHandle::new(),
            detail: ScrollHandle::new(),
            paths: UniformListScrollHandle::new(),
        };
        view.load(cx);
        view
    })
    .into()
}

impl Overview {
    fn load(&mut self, cx: &mut Context<Self>) {
        let model = self.owner.clone();
        let model = model.read(cx);
        let host = model.host.clone();
        let recent: HashMap<_, _> = model
            .recent_repos
            .iter()
            .map(|r| (&r.path, r.project.as_ref().unwrap_or(&r.path)))
            .collect();
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        // SSH transports and Metro lifetimes belong to their owner.
        // Permanent local checkouts can also be inspected here.
        let mut others = Vec::new();
        for entity in crate::app::all(cx) {
            if entity == self.owner {
                continue;
            }
            let m = entity.read(cx);
            others.extend(
                m.tabs
                    .iter()
                    .filter_map(|tab| tab.path.as_ref())
                    .filter(|p| !m.is_demo(p) && !jiji_core::remote::is_remote(p))
                    .cloned(),
            );
        }
        for path in model
            .tab()
            .path
            .iter()
            .chain(model.tabs.iter().filter_map(|t| t.path.as_ref()))
            .chain(others.iter())
            .chain(
                model
                    .recent_repos
                    .iter()
                    .filter(|r| r.pinned)
                    .map(|r| &r.path),
            )
        {
            if seen.insert(recent.get(path).copied().unwrap_or(path)) {
                paths.push(path.clone());
            }
        }
        self.scanning = true;
        self.epoch += 1;
        let epoch = self.epoch;
        let extra = self.extra;
        self.projects.clear();
        self.expanded.clear();
        self.rows.clear();
        self.active = 0;
        self.files = None;
        self.reviews = None;
        self.selection += 1;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut loaded = HashSet::new();
            for path in paths {
                if loaded.contains(&path) {
                    continue;
                }
                let host = host.clone();
                let (project, others) = cx
                    .background_spawn(async move {
                        let root = Path::new(&path);
                        let read = host.backend_for(root).graph_snapshot(
                            root,
                            Some(&SnapshotView::Workstreams),
                            extra,
                            false,
                        );
                        match read {
                            Ok(s) => {
                                let aliases = s
                                    .workspaces
                                    .iter()
                                    .filter_map(|ws| ws.path.clone())
                                    .collect::<Vec<_>>();
                                (Project::read(&s), aliases)
                            }
                            Err(e) => (
                                Project {
                                    name: super::welcome::short_path(&path),
                                    path,
                                    operation: String::new(),
                                    lanes: Vec::new(),
                                    truncated: false,
                                    error: Some(e.to_string()),
                                },
                                vec![],
                            ),
                        }
                    })
                    .await;
                loaded.extend(others);
                let keep = this.update(cx, |view, cx| {
                    if view.epoch != epoch {
                        return false;
                    }
                    view.projects.push(project);
                    view.filter(cx);
                    true
                });
                if !matches!(keep, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |view, cx| {
                if view.epoch == epoch {
                    view.scanning = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        let last = self.rows.get(self.active).copied();
        let query = self.input.read(cx).text().to_lowercase();
        self.rows.clear();
        for (project, p) in self.projects.iter().enumerate() {
            for (lane, (l, search)) in p.lanes.iter().enumerate() {
                if self.attention && l.attention.is_empty() && l.behind == 0 {
                    continue;
                }
                if !query.split_whitespace().all(|q| search.contains(q)) {
                    continue;
                }
                self.rows.push(Row {
                    project,
                    lane,
                    depth: None,
                });
                if self.expanded.contains(&(project, lane)) {
                    for depth in 0..l.changes.len() {
                        self.rows.push(Row {
                            project,
                            lane,
                            depth: Some(depth),
                        });
                    }
                }
            }
        }
        self.active = self.active.min(self.rows.len().saturating_sub(1));
        if self.rows.get(self.active).copied() != last || last.is_none() {
            self.select(self.active, cx);
        }
        cx.notify();
    }

    fn selected(&self) -> Option<(&Project, &Lane, &Work, usize)> {
        let row = self.rows.get(self.active)?;
        let project = &self.projects[row.project];
        let lane = &project.lanes[row.lane].0;
        let depth = row.depth.unwrap_or(0);
        Some((project, lane, &lane.changes[depth], depth))
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.active = index;
        self.selection += 1;
        self.files = None;
        self.reviews = None;
        self.paths = UniformListScrollHandle::new();
        self.detail.set_offset(Default::default());
        cx.notify();
        let Some((project, _, node, _)) = self.selected() else {
            return;
        };
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        let (path, op, id) = (
            project.path.clone(),
            project.operation.clone(),
            node.id.clone(),
        );
        let host = self.owner.read(cx).host.clone();
        let selection = self.selection;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(36))
                .await;
            if !this
                .read_with(cx, |view, _| view.selection == selection)
                .unwrap_or(false)
            {
                return;
            }
            let files = cx
                .background_spawn(async move {
                    let paths = || -> Result<Vec<String>, jiji_core::BackendError> {
                        let path = Path::new(&path);
                        if let Some(session) = host
                            .backend_for(path)
                            .paged_diff(path, &op, None, &id, false)?
                        {
                            let session = session.resolve_renames()?;
                            Ok((0..session.file_count())
                                .filter_map(|i| session.path(i).map(str::to_owned))
                                .collect())
                        } else {
                            Ok(host
                                .backend_for(path)
                                .change_detail(path, &id)?
                                .files
                                .into_iter()
                                .map(|f| f.path)
                                .collect())
                        }
                    };
                    paths().map(Arc::new).map_err(|e| e.to_string())
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.selection == selection {
                    view.files = Some(files);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
impl Overview {
    fn open(&self, intent: Option<UiIntent>, cx: &mut Context<Self>) {
        let Some((_, _, node, depth)) = self.selected() else {
            return;
        };
        self.open_at(depth, node.id.clone(), intent, cx);
    }

    fn open_at(&self, depth: usize, id: String, intent: Option<UiIntent>, cx: &mut Context<Self>) {
        let Some((p, lane, _, _)) = self.selected() else {
            return;
        };
        let path = lane
            .workspaces
            .iter()
            .filter(|w| w.path.is_some())
            .min_by_key(|w| (w.depth.abs_diff(depth), w.path.as_ref() != Some(&p.path)))
            .and_then(|w| w.path.as_ref())
            .unwrap_or(&p.path);
        self.owner.update(cx, |m, cx| {
            m.close_overlay(cx);
            m.open_target(path, id, intent, cx);
        });
    }
    fn plan(&self, rebase: bool, cx: &mut Context<Self>) {
        let Some((_, lane, _, _)) = self.selected() else {
            return;
        };
        let intent = if self.rows[self.active].depth.is_none() && lane.changes.len() > 1 {
            UiIntent::OverviewLane {
                changes: lane.changes.iter().map(|n| n.id.clone()).collect(),
                rebase,
            }
        } else if rebase {
            UiIntent::Rebase
        } else {
            UiIntent::Abandon
        };
        self.open(Some(intent), cx);
    }

    fn branch(&mut self, right: bool, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(self.active).copied() else {
            return;
        };
        let key = (row.project, row.lane);
        if right && row.depth.is_none() {
            self.expanded.insert(key);
            self.filter(cx);
            self.select(self.active + 1, cx);
        } else if !right {
            let lane = self.active - row.depth.map_or(0, |d| d + 1);
            self.expanded.remove(&key);
            self.active = lane;
            self.filter(cx);
            self.select(lane, cx);
        }
    }
    fn key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.modified() {
            return;
        }
        match key.key.as_str() {
            "up" | "down" if self.reviews.is_some() => self.step_review(key.key == "down", cx),
            "up" if self.active > 0 => self.select(self.active - 1, cx),
            "down" if self.active + 1 < self.rows.len() => self.select(self.active + 1, cx),
            "right" | "left"
                if !self.input.read(cx).is_focused(window) || self.input.read(cx).is_empty() =>
            {
                self.branch(key.key == "right", cx)
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        let row = self.rows[index];
        let project = &self.projects[row.project];
        let lane = &project.lanes[row.lane].0;
        let is_change = row.depth.is_some();
        let node = &lane.changes[row.depth.unwrap_or(0)];
        let (title, info, issues, glyph) = if is_change {
            let title = if node.title.is_empty() {
                "No description".to_owned()
            } else {
                node.title.clone()
            };
            let meta = format!(
                "{}  {}  {}",
                node.id,
                node.bookmarks.join(", "),
                crate::ui::from_now(&node.timestamp)
            );
            (title, meta, &node.attention, IconName::Dot)
        } else {
            let mut info = vec![
                project.name.clone(),
                format!(
                    "{} {}",
                    lane.changes.len(),
                    if lane.changes.len() == 1 {
                        "change"
                    } else {
                        "changes"
                    }
                ),
            ];
            info.extend(lane.workspaces.iter().map(|w| format!("{}@", w.name)));
            if lane.behind > 0 {
                info.push(format!("{} behind", lane.behind));
            }
            let glyph = if self.expanded.contains(&(row.project, row.lane)) {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            (
                lane.title.clone(),
                info.join("  ·  "),
                &lane.attention,
                glyph,
            )
        };
        let warning = issues.join(", ");
        let color = if issues.contains(&"conflict") {
            t.danger
        } else {
            t.warn
        };
        let active = index == self.active;
        h_flex()
            .id(("lane", index))
            .role(Role::Button)
            .aria_label(format!("{title}, {info}, {warning}"))
            .h(px(55.))
            .w_full()
            .gap(px(7.))
            .pl(px(if is_change { 28. } else { 10. }))
            .pr(px(13.))
            .border_l_2()
            .border_color(if active {
                t.accent
            } else {
                Theme::fade(t.accent, 0.)
            })
            .cursor_pointer()
            .when(active, |el| el.bg(t.accent_dim))
            .when(!active, |el| el.hover(|s| s.bg(t.bg_hover)))
            .child(icon(
                glyph,
                14.,
                if active { t.accent_strong } else { t.text3 },
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .gap(px(5.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(truncated(title)),
                            )
                            .when(!issues.is_empty(), |el| {
                                el.child(
                                    div()
                                        .max_w(px(151.))
                                        .min_w_0()
                                        .text_size(px(TEXT_XS))
                                        .text_color(color)
                                        .child(truncated(warning)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(TEXT_XS))
                            .text_color(t.text2)
                            .child(truncated(info)),
                    ),
            )
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                this.select(index, cx);
                if event.click_count() > 1 {
                    this.open(None, cx);
                } else if !is_change {
                    this.branch(!this.expanded.contains(&(row.project, row.lane)), cx);
                }
            }))
            .into_any_element()
    }

    fn details(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        let Some((p, lane, node, _)) = self.selected() else {
            return div()
                .p(px(16.))
                .text_color(t.text2)
                .child("Select a workstream to inspect its changes.")
                .into_any_element();
        };
        if let Some(stack) = &self.reviews {
            return self.review_details(stack, lane, cx);
        }
        let title = if node.title.is_empty() {
            "No description".to_owned()
        } else {
            node.title.clone()
        };
        let mut info = v_flex()
            .gap(px(8.))
            .p(px(13.))
            .flex_shrink_0()
            .child(div().text_color(t.text2).child(wrapped(
                if self.owner.read(cx).is_demo(&p.path) {
                    "Metro Demo  ·  temporary".to_owned()
                } else {
                    super::welcome::short_path(&p.path)
                },
            )))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(wrapped(title)),
            )
            .child(
                h_flex()
                    .gap(px(7.))
                    .child(div().font_family(t.mono.clone()).child(selectable(
                        "overview-id",
                        format!("{}  {}", node.change_id, node.commit_id),
                    )))
                    .child(
                        div()
                            .text_color(t.text2)
                            .child(crate::ui::from_now(&node.timestamp)),
                    ),
            );
        if !lane.base.is_empty() {
            let base = lane
                .base
                .iter()
                .map(|n| {
                    if n.commit_id.chars().all(|ch| ch == '0') {
                        return "root()".to_owned();
                    }
                    let label = if n.bookmarks.is_empty() {
                        n.commit_id.clone()
                    } else {
                        n.bookmarks.join(", ")
                    };
                    format!("{label} ({})", crate::ui::from_now(&n.timestamp))
                })
                .collect::<Vec<_>>()
                .join(", ");
            info = info.child(
                div()
                    .text_color(t.text2)
                    .child(wrapped(format!("Base  {base}"))),
            );
        }
        let bookmarks = lane.bookmarks();
        if !bookmarks.is_empty() {
            info = info.child(div().child(wrapped(format!("Bookmarks  {bookmarks}"))));
        }
        for ws in &lane.workspaces {
            let where_at = if ws.depth == 0 {
                "head".to_string()
            } else {
                format!("{} below head", ws.depth)
            };
            let label = format!("{}@  ·  {where_at}", ws.name);
            if let Some(path) = ws.path.clone() {
                info = info.child(
                    h_flex()
                        .gap(px(5.))
                        .child(icon(IconName::Folder, 13., t.text2))
                        .child(
                            btn(
                                SharedString::from(format!("overview-ws-{}", ws.name)),
                                label,
                            )
                            .small()
                            .ghost()
                            .tooltip(path.clone())
                            .on_click(move |_, window, cx| {
                                app(window, cx).update(cx, |m, cx| {
                                    m.close_overlay(cx);
                                    m.open_workspace(&path, cx);
                                })
                            }),
                        ),
                );
            } else {
                info = info.child(label);
            }
        }
        let count = match &self.files {
            Some(Ok(f)) => format!(
                "{} changed {}",
                f.len(),
                if f.len() == 1 { "file" } else { "files" }
            ),
            Some(Err(_)) => "File list unavailable".into(),
            None => "Reading paths…".into(),
        };
        let mut files = h_flex()
            .border_t_1()
            .border_color(t.border2)
            .h(px(34.))
            .flex_shrink_0()
            .px(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(t.text2)
                    .child(truncated(count)),
            )
            .child(
                btn("overview-reviews", "Review stack")
                    .small()
                    .tooltip(format!(
                        "Check local decisions and notes across this stack ({})",
                        crate::shortcuts::display(cx, "⌘⇧R")
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.review_stack(cx))),
            );
        let mut right = v_flex().size_full().min_h_0().child(
            v_flex()
                .relative()
                .min_h_0()
                .max_h(gpui::relative(0.60))
                .child(
                    v_flex()
                        .id("overview-detail")
                        .min_h_0()
                        .scroll_y()
                        .track_scroll(&self.detail)
                        .child(info),
                )
                .child(scrollbar("overview-meta-scroll", &self.detail)),
        );
        match &self.files {
            Some(Ok(list)) if !list.is_empty() => {
                let source = list.clone();
                files = files.child(
                    icon_btn("overview-copy", IconName::Copy)
                        .tooltip("Copy all paths")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(source.join("\n")))
                        }),
                );
                right = right.child(files);
                let paths = list.clone();
                let list = vertical_only(gpui::uniform_list(
                    "overview-paths",
                    paths.len(),
                    cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                        let t = theme(cx);
                        range
                            .map(|ix| {
                                let path = paths[ix].clone();
                                div()
                                    .id(("overview-file", ix))
                                    .role(Role::Button)
                                    .aria_label(path.clone())
                                    .w_full()
                                    .px(px(12.))
                                    .h(px(26.))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(t.bg_hover))
                                    .font_family(t.mono.clone())
                                    .text_size(px(TEXT_XS))
                                    .child(truncated(path.clone()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open(Some(UiIntent::File(path.clone())), cx)
                                    }))
                                    .into_any_element()
                            })
                            .collect::<Vec<_>>()
                    }),
                ))
                .track_scroll(&self.paths)
                .size_full();
                right = right.child(div().relative().min_h_0().flex_1().child(list).child(
                    scrollbar("overview-files-scroll", &self.paths.0.borrow().base_handle),
                ));
            }
            Some(Err(error)) => {
                right = right.child(files).child(
                    div()
                        .p(px(10.))
                        .text_color(t.danger)
                        .child(wrapped(error.clone())),
                )
            }
            _ => right = right.child(files),
        }
        right.into_any_element()
    }
}

impl Render for Overview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let more = self.projects.iter().any(|p| p.truncated);
        let n = self.rows.iter().filter(|r| r.depth.is_none()).count();
        let label = if self.scanning {
            "Reading recorded work…".into()
        } else {
            format!(
                "{n} {} in {} {}",
                if n == 1 { "workstream" } else { "workstreams" },
                self.projects.len(),
                if self.projects.len() == 1 {
                    "repository"
                } else {
                    "repositories"
                }
            )
        };
        let head = dialog::heading("Repository overview", cx)
            .child(
                btn("overview-attention", "Needs attention")
                    .small()
                    .armed(self.attention)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.attention = !this.attention;
                        this.filter(cx);
                    })),
            )
            .when(more, |head| {
                head.child(
                    btn("overview-more", "Load more")
                        .small()
                        .disabled(self.scanning)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.extra += 1000;
                            this.load(cx);
                        })),
                )
            })
            .child(
                icon_btn("overview-reload", IconName::Refresh)
                    .disabled(self.scanning)
                    .tooltip("Refresh recorded work")
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .child(
                icon_btn("overview-close", IconName::Close)
                    .tooltip("Close · Esc")
                    .on_click(|_, window, cx| dialog::close(window, cx)),
            );
        let mut list = v_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .size_full()
            .border_r_1()
            .border_color(t.border2);
        if self.rows.is_empty() {
            let message = if self.scanning {
                "Reading…"
            } else if self.projects.is_empty() {
                "Open or pin a repository to see its workstreams."
            } else {
                "No matching workstreams."
            };
            list = list.child(div().p(px(16.)).text_color(t.text2).child(wrapped(message)));
        } else {
            list = list
                .child(
                    vertical_only(gpui::uniform_list(
                        "overview-rows",
                        self.rows.len(),
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range.map(|i| this.row(i, cx)).collect::<Vec<_>>()
                        }),
                    ))
                    .track_scroll(&self.scroll)
                    .size_full(),
                )
                .child(scrollbar(
                    "overview-scroll",
                    &self.scroll.0.borrow().base_handle,
                ));
        }
        let viewport = window.viewport_size();
        let mut panel = popover(cx)
            .id("overview")
            .role(Role::Dialog)
            .aria_label("Repository overview")
            .a11y(|node| node.set_modal())
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .w(px((f32::from(viewport.width) - 68.).min(984.)))
            .h(viewport.height * 0.81)
            .overflow_hidden()
            .flex()
            .flex_col()
            .text_size(px(TEXT_S))
            .on_key_down(cx.listener(Self::key))
            .child(head)
            .child(
                div()
                    .p(px(10.))
                    .border_b_1()
                    .border_color(t.border2)
                    .child(field(&self.input, window, cx).w_full()),
            );
        if let Some((name, error)) = self
            .projects
            .iter()
            .find_map(|p| p.error.as_ref().map(|e| (&p.name, e)))
        {
            panel = panel.child(
                div()
                    .px(px(12.))
                    .text_color(t.danger)
                    .child(truncated(format!("{name}  ·  {error}"))),
            );
        }
        panel = panel
            .child(
                h_flex().items_start().flex_1().min_h_0().child(list).child(
                    div()
                        .w(gpui::relative(0.43))
                        .h_full()
                        .min_w_0()
                        .child(self.details(cx)),
                ),
            )
            .child({
                let bar = h_flex()
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(t.border2)
                    .px(px(12.))
                    .h(px(46.))
                    .gap(px(8.));
                if let Some(stack) = &self.reviews {
                    bar.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(t.text2)
                            .child(truncated(
                                "↑ ↓ Select a change    Enter Open review    Esc Back to files",
                            )),
                    )
                    .child(
                        btn("overview-open-review", "Open review")
                            .primary()
                            .disabled(!stack.ready())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(stack) = &this.reviews {
                                    this.open_review(stack.current, cx)
                                }
                            })),
                    )
                } else {
                    bar.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(t.text2)
                            .child(truncated(label)),
                    )
                    .child(
                        btn("overview-abandon", "Abandon…")
                            .ghost()
                            .disabled(self.rows.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.plan(false, cx))),
                    )
                    .child(
                        btn("overview-rebase", "Rebase…")
                            .disabled(self.rows.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.plan(true, cx))),
                    )
                    .child(
                        btn(
                            "overview-toggle",
                            if self
                                .rows
                                .get(self.active)
                                .is_some_and(|r| self.expanded.contains(&(r.project, r.lane)))
                            {
                                "Collapse"
                            } else {
                                "Expand"
                            },
                        )
                        .disabled(self.rows.is_empty())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(row) = this.rows.get(this.active) {
                                this.branch(!this.expanded.contains(&(row.project, row.lane)), cx);
                            }
                        })),
                    )
                    .child(
                        btn("overview-show", "Show in graph")
                            .primary()
                            .disabled(self.rows.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.open(None, cx))),
                    )
                }
            });
        dialog::show(panel, &self.trap, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{scratch, install, jj_repo, press};
    use gpui::TestAppContext;

    #[gpui::test]
    fn a_closed_pin_is_read_without_snapshotting_and_opens_through_a_hidden_lens(
        cx: &mut TestAppContext,
    ) {
        use jiji_core::RepoBackend as _;
        let dir = scratch("overview-pin");
        let metro = jj_repo(&dir, "metro");
        let other = jj_repo(&dir, "other");
        let path = Path::new(&metro);
        std::fs::write(path.join("schedule"), "first\n").unwrap();
        let model = install(&dir, cx);
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        model.update(cx, |m, cx| m.open_workspace(&metro, cx));
        cx.run_until_parked();
        let hidden = SnapshotView::Custom {
            revset: "none()".into(),
        };
        model.update(cx, |m, cx| {
            m.toggle_pin(&metro, cx);
            m.store.set_repo_view(&metro, &hidden);
            m.close_active_tab(cx);
        });
        cx.run_until_parked();
        model.update(cx, |m, cx| m.open_workspace(&other, cx));
        cx.run_until_parked();
        let backend = jiji_core::JjBackend::default();
        let before = backend.open(path).unwrap();
        std::fs::write(path.join("not-recorded"), "still editing").unwrap();
        press(keys, "cmd-shift-o", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Overview>())
            .unwrap()
            .unwrap();
        panel.read_with(cx, |v, _| assert_eq!(v.projects.len(), 2));
        cx.simulate_input(keys, "metro");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(80));
        cx.run_until_parked();
        panel.read_with(cx, |view, _| {
            assert_eq!(view.rows.len(), 1);
            assert_eq!(
                view.files.as_ref().unwrap().as_ref().unwrap().as_slice(),
                ["schedule"]
            );
        });
        assert_eq!(
            before.operations[0].id,
            backend.open(path).unwrap().operations[0].id
        );
        press(keys, "enter", cx);
        model.read_with(cx, |m, _| {
            assert_eq!(m.repo_path().unwrap(), metro);
            assert_eq!(m.ui().selected_node.as_ref(), Some(&before.working_copy));
            assert_eq!(m.store.preferred_view(&metro), Some(hidden));
        });
    }

    #[gpui::test]
    fn arrows_enter_a_lane_select_its_changes_and_collapse_it(cx: &mut TestAppContext) {
        let dir = scratch("overview-keys");
        let model = install(&dir, cx);
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.try_demo(cx));
        cx.run_until_parked();
        let keys = window.into();
        press(keys, "cmd-shift-o", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Overview>())
            .unwrap()
            .unwrap();
        press(keys, "right down", cx);
        let depth = |cx: &TestAppContext| panel.read_with(cx, |p, _| p.rows[p.active].depth);
        assert_eq!(depth(cx), Some(1));
        press(keys, "left", cx);
        assert_eq!(depth(cx), None);
        press(keys, "down enter", cx);
        model.read_with(cx, |m, _| {
            assert_ne!(
                m.ui().selected_node.as_ref(),
                Some(&m.snapshot().unwrap().working_copy)
            )
        });
    }
}
