//! The welcome screen: an empty tab. Open a repository, pick a recent one,
//! or install the terminal launcher.

use gpui::{
    canvas, div, fill, point, prelude::*, px, quad, BorderStyle, Bounds, Context, Entity,
    FontWeight, Hsla, PathBuilder, Pixels, Point, Render, Role, ScrollHandle, Window,
};

use crate::app::{app, AppModel, Section};
use crate::logic::palette::cli_notice;
use crate::store::RecentRepo;
use crate::theme::{
    theme, Theme, RADIUS_L, RADIUS_M, RADIUS_S, STATUSBAR_H, TEXT_L, TEXT_M, TEXT_S, TEXT_XL,
    TEXT_XS, TITLEBAR_H,
};
use crate::ui::focus::FocusRow;
use crate::ui::ScrollY as _;
use crate::ui::{
    btn, h_flex, icon, kbd, ring, scrollbar, tooltip, truncated, v_flex, wrapped, IconName,
    NodeExt as _, Tabbable as _, Tabular as _,
};

/// Keep the most recent group first and put the default workspace before
/// its siblings. Pins and ordinary recents have independent ordering.
fn grouped(repos: Vec<RecentRepo>) -> Vec<(bool, RecentRepo)> {
    let mut indices = std::collections::HashMap::new();
    let mut groups: Vec<Vec<RecentRepo>> = Vec::new();
    for repo in repos {
        let key = (
            repo.pinned,
            repo.project.clone().unwrap_or_else(|| repo.path.clone()),
        );
        let index = *indices.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(repo);
    }
    groups
        .into_iter()
        .flat_map(|mut group| {
            group.sort_by_key(|r| r.project.as_ref() != Some(&r.path));
            group.into_iter().enumerate().map(|(i, r)| (i > 0, r))
        })
        .collect()
}

pub struct WelcomeView {
    app: Entity<AppModel>,
    scroll: ScrollHandle,
}

impl WelcomeView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app = app(window, cx);
        cx.observe(&app, |_, _, cx| cx.notify()).detach();
        Self {
            app,
            scroll: ScrollHandle::new(),
        }
    }

    /// Keep both offline paths visible even after a failed open. With
    /// recents, move the explanations into tooltips to leave the list room.
    fn examples(
        &self,
        first_visit: bool,
        opening: bool,
        cx: &gpui::App,
    ) -> (gpui::AnyElement, gpui::AnyElement) {
        let t = theme(cx);
        let model = self.app.read(cx);
        let demo = if model.preparing_demo {
            "Preparing…"
        } else if model.demo.is_some() {
            "Resume Demo"
        } else {
            "Try Demo"
        };
        let example = |id: &'static str,
                       section: Section,
                       label: &'static str,
                       detail: &'static str,
                       disabled: bool,
                       action: fn(&mut AppModel, &mut Context<AppModel>)| {
            let app = self.app.clone();
            let run = move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut gpui::App| {
                app.update(cx, action);
            };
            if !first_visit {
                return btn(id, label)
                    .ghost()
                    .icon(section.glyph())
                    .tooltip(detail)
                    .disabled(disabled)
                    .on_click(run)
                    .into_any_element();
            }
            let hue = section.hue(&t);
            h_flex()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::Button)
                .aria_label(label)
                .aria_description(detail)
                .gap(px(12.))
                .p(px(12.))
                .rounded(px(RADIUS_M))
                .when_else(
                    disabled,
                    |row| row.opacity(0.5).a11y(|node| node.set_disabled()),
                    |row| {
                        row.tabbable(cx)
                            .cursor_pointer()
                            .hover(|style| style.bg(t.bg_hover))
                            .on_click(run)
                    },
                )
                .child(
                    h_flex()
                        .size(px(30.))
                        .justify_center()
                        .rounded(px(RADIUS_M))
                        .bg(Theme::blend(hue, 0.1, t.bg1))
                        .child(icon(section.glyph(), 17., hue)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .gap(px(2.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                        .child(
                            div()
                                .text_size(px(TEXT_S))
                                .text_color(t.text2)
                                .child(detail),
                        ),
                )
                .child(icon(IconName::ArrowRight, 15., t.text3))
                .into_any_element()
        };
        let hands_on = example(
            "open-demo",
            Section::Workbench,
            demo,
            if model.demo.is_some() {
                "Continue where you left off. Metro disappears when you close this window."
            } else {
                "Split a change and undo it in Metro, a temporary jj repository."
            },
            opening || model.preparing_demo,
            AppModel::try_demo,
        );
        let walkthrough = example(
            "welcome-walk",
            Section::Publish,
            "Walk through landing a stack",
            "Follow two simulated pull requests from a failing check to a merge on main.",
            opening,
            AppModel::show_walkthrough,
        );
        (hands_on, walkthrough)
    }
}

pub(super) fn short_path(path: &str) -> String {
    use std::path::Path;
    if let Some(home) = std::env::home_dir() {
        if let Ok(rest) = Path::new(path).strip_prefix(home) {
            return Path::new("~").join(rest).display().to_string();
        }
    }
    path.to_owned()
}

/// A small horizontal version of the graph. Its tracks pass behind the
/// app mark and use the current palette, including during a theme change.
fn transit_map(t: &Theme) -> impl IntoElement {
    const W: f32 = 624.;
    const H: f32 = 128.;
    let (bg, grid, trunk) = (t.bg1, t.border1, Theme::blend(t.text3, 0.65, t.bg1));
    let (working, landed, other, wc) = (t.lane(0), t.lane(1), t.lane(4), t.working_copy);
    let tracks = canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, (), window, _| {
            let o = bounds.origin;
            let at = |x: f32, y: f32| -> Point<Pixels> { point(o.x + px(x), o.y + px(y)) };
            let disc =
                |x: f32, y: f32, r: f32| Bounds::from_corners(at(x - r, y - r), at(x + r, y + r));
            for i in 1..39 {
                for j in 1..8 {
                    let center = disc(i as f32 * 16., j as f32 * 16., 0.8);
                    window.paint_quad(fill(center, grid).corner_radii(px(1.)));
                }
            }
            let track = |window: &mut Window, color: Hsla, points: &[(f32, f32)]| {
                let mut line = PathBuilder::stroke(px(3.));
                line.move_to(at(points[0].0, points[0].1));
                for pair in points.windows(2) {
                    let [(x, y), (end, level)] = [pair[0], pair[1]];
                    let mid = (x + end) / 2.;
                    if y == level {
                        line.line_to(at(end, level));
                    } else {
                        line.cubic_bezier_to(at(end, level), at(mid, y), at(mid, level));
                    }
                }
                if let Ok(path) = line.build() {
                    window.paint_path(path, color);
                }
            };
            let station = |window: &mut Window, color: Hsla, x: f32, y: f32| {
                window.paint_quad(quad(
                    disc(x, y, 6.),
                    px(6.),
                    bg,
                    px(2.5),
                    color,
                    BorderStyle::Solid,
                ));
            };
            track(window, trunk, &[(32., 96.), (592., 96.)]);
            track(
                window,
                landed,
                &[(80., 96.), (144., 64.), (384., 64.), (448., 96.)],
            );
            track(window, working, &[(160., 96.), (224., 32.), (496., 32.)]);
            track(window, other, &[(432., 96.), (496., 64.), (544., 64.)]);
            for x in [80., 160., 432., 544.] {
                let mut mark = PathBuilder::fill();
                mark.move_to(at(x, 89.));
                mark.line_to(at(x + 7., 96.));
                mark.line_to(at(x, 103.));
                mark.line_to(at(x - 7., 96.));
                mark.close();
                if let Ok(path) = mark.build() {
                    window.paint_path(path, trunk);
                }
            }
            for x in [144., 240., 384.] {
                station(window, landed, x, 64.);
            }
            for x in [224., 416.] {
                station(window, working, x, 32.);
            }
            for x in [496., 544.] {
                station(window, other, x, 64.);
            }
            window.paint_quad(quad(
                disc(496., 32., 8.),
                px(8.),
                bg,
                px(2.5),
                wc,
                BorderStyle::Solid,
            ));
            window.paint_quad(fill(disc(496., 32., 4.), wc).corner_radii(px(4.)));
        },
    )
    .absolute()
    .size_full();
    h_flex()
        .relative()
        .w(px(W))
        .h(px(H))
        .flex_shrink_0()
        .justify_center()
        .child(tracks)
        .child(emblem(t, 80.))
}

fn emblem(t: &Theme, size: f32) -> gpui::Div {
    h_flex()
        .size(px(size))
        .justify_center()
        .rounded(px(size * 0.24))
        .bg(t.accent)
        .child(icon(IconName::Logo, size * 0.76, t.accent_contrast))
}

/// "just now", "5m ago", "3h ago", "2d ago" for a unix-ms instant.
fn from_now(at_ms: u64) -> String {
    let minutes = crate::store::now_ms().saturating_sub(at_ms) / 60_000;
    match minutes {
        0 => "just now".into(),
        1..=59 => format!("{minutes}m ago"),
        60..=1439 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}

impl Render for WelcomeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        // The stage sits in the middle of the pane; a scroller cannot ask
        // for that itself, so the pane's height is stated.
        let pane_height = f32::from(window.viewport_size().height) - TITLEBAR_H - STATUSBAR_H - 2.;
        let model = self.app.read(cx);
        let tab = model.tab();
        let opening = tab.opening.is_some();
        let recorded = tab.opening_preview.as_deref();
        // A restored tab already names its repository. Keep the same
        // opening view while checking it, without flashing the welcome
        // screen and recent repositories for a frame.
        if recorded.is_some() || (opening && tab.path.is_some() && model.ui().error.is_none()) {
            let name = recorded
                .map(|s| s.repo_name.clone())
                .unwrap_or_else(|| crate::app::tab_label(tab.name.as_deref(), tab.path.as_deref()));
            // Keep this distinct from the active graph. The working copy
            // and Git refs may both have moved since the recorded operation.
            let mut preview = v_flex()
                .size_full()
                .p(px(22.))
                .gap(px(6.))
                .overflow_hidden()
                .text_size(px(TEXT_M))
                .text_color(t.text1)
                .child(
                    div()
                        .text_size(px(TEXT_L))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(name),
                )
                .child(
                    div()
                        .id("opening-recorded")
                        .status("Checking working copy")
                        .pb(px(10.))
                        .text_color(t.text2)
                        .child(if recorded.is_some() {
                            "Last recorded changes · Checking working copy…"
                        } else {
                            "Checking working copy…"
                        }),
                );
            let Some(recorded) = recorded else {
                return preview;
            };
            for node in recorded.nodes.iter().take(22) {
                let selected = node.id == recorded.working_copy;
                let title = node
                    .description
                    .lines()
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("No description yet");
                preview = preview.child(
                    h_flex()
                        .h(px(25.))
                        .gap(px(10.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .w(px(14.))
                                .text_color(if selected { t.accent } else { t.text3 })
                                .child(if selected { "@" } else { "●" }),
                        )
                        .child(
                            div()
                                .font_family(t.mono.clone())
                                .text_color(t.accent_strong)
                                .child(node.change_id.clone()),
                        )
                        .child(div().min_w_0().flex_1().child(truncated(title.to_owned())))
                        .child(
                            div()
                                .text_color(t.text2)
                                .child(truncated(node.bookmarks.join(", "))),
                        ),
                );
            }
            return preview;
        }
        let error = model.ui().error.as_ref().map(|e| e.message.clone());
        let recents = model.recent_repos.clone();
        let cli = &model.cli;
        // The one-time offer to install the terminal launcher. A foreign
        // `jiji` where the launcher would go means installing would
        // clobber it — no offer. After an install from this card,
        // `just_installed` keeps it up as the confirmation of where the
        // command landed.
        let cli_offer = cli.status.clone().filter(|status| {
            !cli.dismissed && status.conflict.is_none() && (!status.installed || cli.just_installed)
        });
        let installing = cli.installing;

        let code = |text: &'static str| {
            div()
                .font_family(t.mono.clone())
                .text_size(px(TEXT_XS))
                .text_color(t.text1)
                .child(text)
        };

        let open_app = self.app.clone();
        let clone_app = self.app.clone();
        let remote_app = self.app.clone();
        let actions = h_flex()
            .gap(px(10.))
            .justify_center()
            .child(
                btn(
                    "open-repo",
                    if opening {
                        "Opening…"
                    } else {
                        "Open Repository…"
                    },
                )
                .primary()
                .large()
                .icon(IconName::Folder)
                .disabled(opening)
                .tooltip(format!(
                    "Open repository ({})",
                    crate::shortcuts::display(cx, "⌘O")
                ))
                .trailing(
                    kbd(crate::shortcuts::display(cx, "⌘O"), cx)
                        .ml(px(6.))
                        .text_color(t.accent_contrast)
                        .border_color(Theme::fade(t.accent_contrast, 0.35)),
                )
                .on_click(move |_, _, cx| open_app.update(cx, |m, cx| m.choose_repo(cx))),
            )
            .child(
                btn("open-clone", "Clone…")
                    .large()
                    .icon(IconName::ArrowDown)
                    .disabled(opening)
                    .tooltip("Clone a Git repository and set up jj")
                    .on_click(move |_, _, cx| clone_app.update(cx, |m, cx| m.show_clone(cx))),
            )
            .child(
                btn("open-remote", "SSH…")
                    .large()
                    .icon(IconName::Terminal)
                    .disabled(opening)
                    .tooltip("Open a remote repository over SSH")
                    .on_click(move |_, _, cx| remote_app.update(cx, |m, cx| m.show_remote(cx))),
            );
        let first_visit = recents.is_empty();
        let (hands_on, walkthrough) = self.examples(first_visit, opening, cx);
        // Leave the recent list close to the top on shorter windows.
        let compact = !first_visit && (recents.len() >= 4 || pane_height < 670.);
        let wordmark = div()
            .id("welcome-title")
            .role(Role::Heading)
            .aria_label("Jiji")
            .aria_level(1)
            .text_size(px(if compact { TEXT_XL + 4. } else { TEXT_XL + 14. }))
            .font_weight(FontWeight::BOLD)
            .line_height(gpui::relative(1.15))
            .child("Jiji");
        let intro = if compact {
            h_flex()
                .gap(px(12.))
                .child(emblem(&t, 40.))
                .child(wordmark)
                .child(div().flex_1())
                .child(actions)
        } else {
            v_flex()
                .items_center()
                .gap(px(6.))
                .child(transit_map(&t))
                .child(wordmark)
                .child(
                    div()
                        .text_size(px(TEXT_L))
                        .text_color(t.text2)
                        .child("Split, review and land changes with Jujutsu"),
                )
                .child(actions.mt(px(18.)))
        };
        let hint = h_flex()
            .gap(px(6.))
            .when(!compact, |el| el.justify_center())
            .text_size(px(TEXT_S))
            .text_color(t.text3)
            .child("Drop a Git or jj folder here to open it.");
        let mut intro = v_flex()
            .id("welcome-intro")
            .relative()
            .gap(px(12.))
            .child(intro);
        let examples = if first_visit {
            intro = intro.child(hint);
            Some(
                v_flex()
                    .id("welcome-examples")
                    .relative()
                    .border_t_1()
                    .border_color(t.border2)
                    .pt(px(8.))
                    .child(hands_on)
                    .child(walkthrough),
            )
        } else {
            intro = intro.child(
                hint.child(div().flex_1())
                    .child(hands_on)
                    .child(walkthrough),
            );
            None
        };
        if let Some(error) = error {
            intro = intro.child(
                div()
                    .id("welcome-error")
                    .alert(error.clone())
                    .text_size(px(TEXT_S))
                    .text_color(t.danger)
                    .child(wrapped(error)),
            );
        }
        let intro_focus = FocusRow::new("welcome-intro", window, cx);
        let mut stage = v_flex()
            .w(px(672.))
            .max_w_full()
            .gap(px(20.))
            .px(px(24.))
            .pt(px(24.))
            .pb(px(if pane_height < 670. || compact {
                24.
            } else {
                52.
            }))
            .child(intro_focus.row(intro, &self.scroll, window, cx));

        if let Some(examples) = examples {
            let focus = FocusRow::new("welcome-examples", window, cx);
            stage = stage.child(focus.row(examples, &self.scroll, window, cx));
        }

        if !first_visit {
            // A plain list: rows reach a little past the column on both
            // sides, so their text keeps the column's edge.
            let mut list = v_flex().mx(px(-10.));
            let accent = t.accent;
            let any_pinned = recents.iter().any(|r| r.pinned);
            let mut after_pins = false;
            for (ix, (sibling, repo)) in grouped(recents).into_iter().enumerate() {
                if any_pinned && !repo.pinned && !after_pins {
                    after_pins = true;
                    list = list.child(
                        div()
                            .mx(px(10.))
                            .mt(px(12.))
                            .pt(px(8.))
                            .border_t_1()
                            .border_color(t.border2)
                            .text_color(t.text2)
                            .text_size(px(TEXT_S))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Recent repositories"),
                    );
                }
                let group = format!("recent-{ix}");
                let open_app = self.app.clone();
                let forget_app = self.app.clone();
                let pin_app = self.app.clone();
                let pin_path = repo.path.clone();
                let action = if repo.pinned { "Unpin" } else { "Pin" };
                let (open_path, forget_path) = (repo.path.clone(), repo.path.clone());
                let focus = FocusRow::new(("welcome-recent", ix), window, cx);
                let row = h_flex()
                    .id(("recent", ix))
                    .relative()
                    .role(Role::Button)
                    .aria_label(format!("Open {}", repo.name))
                    .aria_description(repo.path.clone())
                    .tooltip(tooltip(repo.path.clone()))
                    .tabbable(cx)
                    .group(group.clone())
                    .h(px(50.))
                    .pl(px(if sibling { 35. } else { 10. }))
                    .pr(px(4.))
                    .gap(px(12.))
                    .rounded(px(RADIUS_M))
                    .cursor_pointer()
                    .hover(|style| style.bg(t.bg_hover))
                    .on_click(move |_, _, cx| {
                        let path = open_path.clone();
                        open_app.update(cx, |m, cx| m.open_repo_at(path, cx))
                    })
                    .child(crate::ui::monogram(
                        &repo.name,
                        &crate::ui::initials(&repo.name)
                            .chars()
                            .take(1)
                            .collect::<String>(),
                        30.,
                        false,
                        cx,
                    ))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(1.))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(truncated(repo.name.clone())),
                            )
                            .child(
                                div()
                                    .font_family(t.mono.clone())
                                    .text_size(px(TEXT_XS))
                                    .text_color(t.text3)
                                    .child(truncated(short_path(&repo.path))),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(TEXT_XS))
                            .text_color(t.text3)
                            .tabular()
                            .child(from_now(repo.last_opened_at)),
                    )
                    .child(
                        div()
                            .id(("pin", ix))
                            .role(Role::Button)
                            .aria_label(format!("{action} {}", repo.name))
                            .tabbable_styled(move |style| style.opacity(1.).shadow(ring(accent)))
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(22.))
                            .rounded(px(RADIUS_S))
                            .when(!repo.pinned, |b| {
                                b.opacity(0.55)
                                    .group_hover(group.clone(), |s| s.opacity(1.))
                            })
                            .hover(|s| s.bg(t.bg_hover))
                            .tooltip(tooltip(format!("{action} repository")))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                pin_app.update(cx, |m, cx| m.toggle_pin(&pin_path, cx));
                            })
                            .child(icon(
                                IconName::Pin,
                                14.,
                                if repo.pinned { accent } else { t.text2 },
                            )),
                    )
                    .child(
                        div()
                            .id(("forget", ix))
                            .role(Role::Button)
                            .aria_label(format!("Remove {} from recent repositories", repo.name))
                            .tabbable_styled(move |style| style.opacity(1.).shadow(ring(accent)))
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(22.))
                            .rounded(px(RADIUS_S))
                            .opacity(0.)
                            .group_hover(group, |style| style.opacity(1.))
                            .hover(|style| style.bg(t.bg_hover))
                            .tooltip(tooltip("Remove from recent repositories"))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                forget_app
                                    .update(cx, |m, cx| m.forget_recent_repo(&forget_path, cx))
                            })
                            .child(icon(IconName::Close, 11., t.text3)),
                    );
                list = list.child(focus.stop(row, &self.scroll, window, cx));
            }
            let overview_app = self.app.clone();
            stage = stage.child(
                v_flex()
                    .child(
                        h_flex()
                            .pb(px(8.))
                            .mb(px(4.))
                            .border_b_1()
                            .border_color(t.border2)
                            .text_size(px(TEXT_S))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text2)
                            .child(if any_pinned {
                                "Pinned repositories"
                            } else {
                                "Recent repositories"
                            })
                            .child(div().flex_1())
                            .child(
                                btn("recent-overview", "Overview")
                                    .small()
                                    .ghost()
                                    .tooltip(format!(
                                        "Open and pinned repositories ({})",
                                        crate::shortcuts::display(cx, "⌘⇧O")
                                    ))
                                    .on_click(move |_, _, cx| {
                                        overview_app.update(cx, |m, cx| m.show_overview(cx))
                                    }),
                            ),
                    )
                    .child(list),
            );
        }

        if let Some(status) = cli_offer {
            let mut card = h_flex()
                .gap(px(12.))
                .p(px(12.))
                .rounded(px(RADIUS_L))
                .border_1()
                .border_color(t.border2)
                .bg(t.gutter_surface);
            let badge = |glyph, color| {
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size(px(28.))
                    .rounded(px(RADIUS_M))
                    .bg(t.bg3)
                    .child(icon(glyph, 15., color))
            };
            let title = |text: gpui::AnyElement| {
                div()
                    .text_size(px(TEXT_S))
                    .font_weight(FontWeight::MEDIUM)
                    .child(text)
            };
            let body = |children: Vec<gpui::AnyElement>| {
                h_flex()
                    .flex_wrap()
                    .gap(px(3.))
                    .text_size(px(TEXT_S))
                    .text_color(t.text2)
                    .children(children)
            };
            if status.installed {
                // With another `jiji` about, the one a terminal runs may be
                // that one: the command is installed, not surely ready.
                let notice = cli_notice(&status);
                let path = status.path.unwrap_or_default();
                let (glyph, color, state) = match notice {
                    Some(_) => (IconName::CircleAlert, t.warn, "command is installed"),
                    None => (IconName::Check, t.ok, "command is ready"),
                };
                let text = v_flex().flex_1().min_w_0().gap(px(2.)).child(title(
                    h_flex()
                        .gap(px(3.))
                        .child("The")
                        .child(code("jiji"))
                        .child(state)
                        .into_any_element(),
                ));
                card = card.child(badge(glyph, color)).child(match notice {
                    Some(notice) => text.child(
                        div()
                            .id("cli-notice")
                            .debug_selector(|| "cli-notice".into())
                            .text_size(px(TEXT_S))
                            .text_color(t.text2)
                            .child(wrapped(format!("Installed at {path}. {notice}"))),
                    ),
                    None => text.child(body(vec![
                        format!("Installed at {path} — run").into_any_element(),
                        code("jiji").into_any_element(),
                        "inside any repository to open it here.".into_any_element(),
                    ])),
                });
            } else {
                let dismiss_app = self.app.clone();
                let install_app = self.app.clone();
                card = card
                    .child(badge(IconName::Terminal, t.accent_strong))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(title(
                                "Open repositories from your terminal".into_any_element(),
                            ))
                            .child(body(vec![
                                "Run".into_any_element(),
                                code("jiji .").into_any_element(),
                                "in a repository to open it here.".into_any_element(),
                            ])),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap(px(6.))
                            .child(btn("cli-not-now", "Not now").ghost().on_click(
                                move |_, _, cx| {
                                    dismiss_app.update(cx, |m, cx| m.dismiss_cli_offer(cx))
                                },
                            ))
                            .child(
                                btn(
                                    "cli-install-offer",
                                    if installing {
                                        "Installing…"
                                    } else {
                                        "Install"
                                    },
                                )
                                .disabled(installing)
                                .on_click(move |_, _, cx| {
                                    install_app.update(cx, |m, cx| {
                                        let task = m.install_cli(false, cx);
                                        m.report(None, task, cx);
                                    })
                                }),
                            ),
                    );
            }
            let focus = FocusRow::new("welcome-cli", window, cx);
            stage = stage.child(focus.row(
                v_flex().id("welcome-cli").relative().child(card),
                &self.scroll,
                window,
                cx,
            ));
        }

        div()
            .relative()
            .size_full()
            .text_size(px(TEXT_M))
            .child(
                div()
                    .id("welcome-scroll")
                    .size_full()
                    .scroll_y()
                    .track_scroll(&self.scroll)
                    .child(
                        v_flex()
                            .min_h(px(pane_height.max(0.)))
                            .items_center()
                            .justify_center()
                            .child(stage),
                    ),
            )
            .child(scrollbar("welcome-scrollbar", &self.scroll))
    }
}

#[cfg(test)]
mod grouping {
    use super::*;

    #[test]
    fn keep_siblings_together_and_respect_pin_boundaries() {
        let entry = |path: &str, root: &str, pinned| RecentRepo {
            path: path.into(),
            name: path.into(),
            project: Some(root.into()),
            pinned,
            last_opened_at: 0,
        };
        let rows = grouped(vec![
            entry("review", "metro", true),
            entry("fix", "metro", false),
            entry("solo", "solo", false),
            entry("metro", "metro", false),
        ]);
        let names: Vec<_> = rows
            .iter()
            .map(|(child, r)| (*child, r.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                (false, "review"),
                (false, "metro"),
                (true, "fix"),
                (false, "solo")
            ]
        );
    }
}
