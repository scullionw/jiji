//! A single blocking window for jj and Git. The process owns only the
//! caller's inputs and must never restore tabs or start repository jobs.
use std::io;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, prelude::*, px, App, Context, Entity, Focusable, KeyDownEvent, TitlebarOptions, Window,
    WindowOptions,
};
use jiji_cli::Tool;
use jiji_core::jj::tool::{DirectoryDiff, Resolution, ThreeWay};

use crate::diff::model::Prepared;
use crate::diff::view::{self, DiffEvent, DiffSurface, ResolveOffer};
use crate::logic::split::{self, Selection, SplitPick};
use crate::shell::placement;
use crate::theme::{self, theme, Theme};
use crate::ui::{self, btn, h_flex, segmented, v_flex, InputEvent, Segment, TextInput};
use crate::{headless, script};

enum Session {
    Read,
    Split(DirectoryDiff),
    Merge(ThreeWay),
}

impl Session {
    fn open(tool: Tool) -> io::Result<(Self, Prepared)> {
        Ok(match tool {
            Tool::Diff { left, right } => {
                let pair = DirectoryDiff::open(&left, &right, false)?;
                (Self::Read, Prepared::new(pair.diff().clone()))
            }
            Tool::Split { left, right } => {
                let pair = DirectoryDiff::open(&left, &right, true)?;
                let prepared = Prepared::new(pair.diff().clone());
                (Self::Split(pair), prepared)
            }
            Tool::Merge {
                base,
                left,
                right,
                output,
                path,
            } => {
                let merge = ThreeWay::open([base, left, right], output, path.as_deref())?;
                let prepared = Prepared::new(merge.diff().clone());
                (Self::Merge(merge), prepared)
            }
        })
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Read => "Compare files",
            Self::Split(_) => "Select edits to keep",
            Self::Merge(_) => "Resolve conflict",
        }
    }
}

fn fail(err: impl std::fmt::Display) -> ! {
    eprintln!("jiji tool: {err}");
    std::process::exit(2);
}

// Once Accept starts publishing files, a window close or application quit
// must wait for the writer. Otherwise jj could remove its temporary trees
// halfway through the operation.
type Writer = Rc<std::cell::RefCell<Option<std::thread::JoinHandle<()>>>>;

fn close(writer: &Writer, cancel: i32) -> ! {
    if let Some(job) = writer.borrow_mut().take() {
        let _ = job.join();
        std::process::exit(2);
    }
    std::process::exit(cancel);
}

pub fn run(request: Tool) -> i32 {
    let (session, prepared) = match Session::open(request) {
        Ok(input) => input,
        Err(e) => fail(e),
    };
    let cancel = i32::from(!matches!(session, Session::Read));
    let headless = std::env::var("JIJI_HEADLESS").as_deref() == Ok("1");
    let steps = if headless {
        if !headless::SUPPORTED {
            fail(headless::HOW);
        }
        match script::parse(&std::env::var("JIJI_SCRIPT").unwrap_or_default()) {
            Ok(steps) if !steps.is_empty() => steps,
            _ => fail("JIJI_HEADLESS requires an editor script"),
        }
    } else {
        vec![]
    };
    let app = gpui_platform::application().with_assets(ui::icon::Assets);
    let app = if headless {
        app.with_windowing(gpui::WindowingRequest::Headless)
    } else {
        app
    };
    app.run(move |cx: &mut App| {
        ui::tooltip::init(cx);
        ui::input::bind_keys(cx);
        ui::focus::bind_keys(cx);
        view::bind_keys(cx);
        ui::motion::hold(cx);
        theme::set_theme(Theme::named(theme::DEFAULT_LIGHT, crate::mono_font(cx)), cx);
        let placed = placement::restore(None, &placement::screens(cx));
        let options = WindowOptions {
            #[cfg(target_os = "linux")]
            app_id: Some(jiji_forge::prefs::APP_ID.to_owned()),
            window_bounds: Some(placed.bounds),
            display_id: placed.display,
            window_min_size: Some(placement::MIN_SIZE),
            titlebar: Some(TitlebarOptions {
                title: Some(format!("Jiji · {}", session.title()).into()),
                ..Default::default()
            }),
            focus: !headless,
            show: !headless,
            ..Default::default()
        };
        let writer = Writer::default();
        let on_close = writer.clone();
        let on_quit = writer.clone();
        cx.on_window_closed(move |_, _| close(&on_close, cancel))
            .detach();
        cx.on_app_quit(move |_| {
            let quit = on_quit.clone();
            async move {
                close(&quit, cancel);
            }
        })
        .detach();
        let opening = cx.open_window(options, move |window, cx| {
            cx.new(|cx| Editor::new(session, prepared, writer, window, cx))
        });
        cx.spawn(async move |cx| {
            let window = opening.await.unwrap_or_else(|e| fail(e));
            cx.update(|cx| {
                if headless {
                    headless::pump_frames(window.into(), cx);
                    script::run(steps, window.into(), true, cx);
                } else {
                    cx.activate(true);
                }
            });
        })
        .detach();
    });
    cancel
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Regions,
    Left,
    Right,
    Base,
    Edit,
}

struct Editor {
    session: Arc<Session>,
    prepared: Prepared,
    view: Entity<DiffSurface>,
    picks: Rc<Selection>,
    split: bool,
    mode: Mode,
    raw: Option<Entity<TextInput>>,
    search: Entity<TextInput>,
    finding: bool,
    writer: Writer,
    busy: bool,
    warning: Option<String>,
}

impl Editor {
    fn new(
        session: Session,
        prepared: Prepared,
        writer: Writer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let picks = Rc::new(Selection::default());
        let view = cx.new(|cx| {
            let mut view = DiffSurface::new(false, cx);
            view.set_doc(&prepared, false, cx);
            if matches!(session, Session::Split(_)) {
                view.set_picks(Some(picks.clone()), cx);
            }
            view
        });
        window.focus(&view.focus_handle(cx), cx);
        cx.subscribe_in(&view, window, |this, _, event, _, cx| {
            if this.busy {
                return;
            }
            match *event {
                DiffEvent::Pick(index, part) => {
                    if let Some(file) = this.prepared.diff().files.get(index) {
                        part.toggle(Rc::make_mut(&mut this.picks), file);
                        this.update_picks(cx);
                    }
                }
                DiffEvent::Resolve(..) | DiffEvent::ConfirmSplit => this.accept(cx),
                DiffEvent::FindProgress => cx.notify(),
                _ => {}
            }
        })
        .detach();
        let search = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Find in comparison")
                .placeholder("Find in diff…")
        });
        cx.subscribe(&search, |this, search, event, cx| {
            match event {
                InputEvent::Change => {
                    let query = search.read(cx).text().to_owned();
                    this.view.update(cx, |s, cx| {
                        s.set_find(&query, cx);
                        s.reveal_match(cx);
                    });
                }
                InputEvent::Submit | InputEvent::SubmitBack => {
                    let direction = if matches!(event, InputEvent::Submit) {
                        1
                    } else {
                        -1
                    };
                    this.view.update(cx, |s, cx| s.find_step(direction, cx));
                }
                _ => {}
            }
            cx.notify();
        })
        .detach();
        let mut editor = Self {
            session: Arc::new(session),
            prepared,
            writer,
            view,
            picks,
            split: false,
            mode: Mode::Regions,
            raw: None,
            search,
            finding: false,
            busy: false,
            warning: None,
        };
        if let Session::Merge(merge) = editor.session.as_ref() {
            let mode = if merge.is_text() {
                Mode::Regions
            } else {
                Mode::Left
            };
            editor.change_mode(mode, window, cx);
        }
        editor
    }

    fn update_picks(&mut self, cx: &mut Context<Self>) {
        self.view
            .update(cx, |s, cx| s.set_picks(Some(self.picks.clone()), cx));
        self.warning = None;
        cx.notify();
    }

    fn find(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.finding = open;
        if open {
            self.search.update(cx, |i, cx| i.focus(window, cx));
            self.search.update(cx, |s, cx| s.select_all_text(cx));
        } else {
            window.focus(&self.view.focus_handle(cx), cx);
        }
        let query = if open {
            self.search.read(cx).text()
        } else {
            ""
        }
        .to_owned();
        self.view.update(cx, |s, cx| {
            s.set_find(&query, cx);
            s.reveal_match(cx);
        });
        cx.notify();
    }

    fn change_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let Session::Merge(merge) = self.session.as_ref() else {
            return;
        };
        self.mode = mode;
        self.warning = None;
        self.view.update(cx, |s, cx| {
            s.set_resolve(
                (mode == Mode::Regions).then_some(ResolveOffer {
                    external: true,
                    tool: None,
                    waiting: None,
                    disabled: false,
                }),
                cx,
            )
        });
        if mode == Mode::Edit {
            self.finding = false;
            if self.raw.is_none() {
                let input = cx.new(|cx| {
                    TextInput::new(window, cx)
                        .label("Merge result")
                        .multiline(5, 100)
                        .with_text(merge.initial_text().unwrap_or_default())
                });
                cx.subscribe(&input, |this, _, event, cx| match event {
                    InputEvent::Submit => this.accept(cx),
                    InputEvent::Change => {
                        this.warning = None;
                        cx.notify();
                    }
                    _ => {}
                })
                .detach();
                self.raw = Some(input);
            }
            self.raw
                .as_ref()
                .unwrap()
                .update(cx, |i, cx| i.focus(window, cx));
        } else {
            window.focus(&self.view.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn cancel(&self) {
        if !self.busy {
            std::process::exit(i32::from(!matches!(*self.session, Session::Read)));
        }
    }

    fn accept(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let mut selection = vec![];
        let mut resolution = Resolution::Base;
        match self.session.as_ref() {
            Session::Read => std::process::exit(0),
            Session::Split(_) => {
                if !split::split_summary(self.prepared.diff(), &self.picks).valid {
                    self.warning = Some("Select some edits and leave others unchecked.".into());
                    cx.notify();
                    return;
                }
                let Some(payload) =
                    split::split_payload(&self.prepared.diff().files, &self.picks, None)
                else {
                    self.warning = Some("The selected edits are no longer available.".into());
                    cx.notify();
                    return;
                };
                selection = payload;
            }
            Session::Merge(merge) => {
                resolution = match self.mode {
                    Mode::Left => Resolution::Left,
                    Mode::Base => Resolution::Base,
                    Mode::Right => Resolution::Right,
                    Mode::Regions => {
                        let picks = self.view.read(cx).region_choices(0);
                        if !merge.clean() && (picks.is_empty() || picks.iter().any(Option::is_none))
                        {
                            self.warning = Some("Choose a result for each region, a whole side, or edit the result.".into());
                            cx.notify();
                            return;
                        }
                        Resolution::Regions(picks.to_vec())
                    }
                    Mode::Edit => {
                        let text = self.raw.as_ref().unwrap().read(cx).text().to_owned();
                        if text.lines().any(|line| {
                            ["<<<<<<< Left", "||||||| Base", ">>>>>>> Right"].contains(&line)
                        }) {
                            self.warning = Some("Remove conflict markers before accepting.".into());
                            cx.notify();
                            return;
                        }
                        Resolution::Edited(text)
                    }
                };
            }
        }
        self.busy = true;
        cx.notify();
        let session = self.session.clone();
        *self.writer.borrow_mut() = Some(std::thread::spawn(move || {
            let result = match session.as_ref() {
                Session::Read => Ok(()),
                Session::Split(diff) => diff.accept(&selection),
                Session::Merge(merge) => merge.accept(&resolution),
            };
            if let Err(err) = result {
                fail(err);
            }
            std::process::exit(0);
        }));
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let mods = crate::shortcuts::primary(key.modifiers);
        if event.is_held || self.busy || mods.alt || mods.control {
            return;
        }
        match (key.key.as_str(), mods.platform) {
            // TextInput propagates Escape. Handle it once here so leaving a
            // field cannot also discard the tool session.
            ("escape", false) if self.finding => self.find(false, window, cx),
            ("escape", false) if self.mode == Mode::Edit => {
                self.change_mode(Mode::Regions, window, cx)
            }
            ("escape", false) | ("w" | "q", true) => self.cancel(),
            ("enter", true) => self.accept(cx),
            ("f", true) if self.mode != Mode::Edit => self.find(true, window, cx),
            ("i", true) if matches!(*self.session, Session::Split(_)) => self.invert(cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn invert(&mut self, cx: &mut Context<Self>) {
        self.picks = Rc::new(
            self.prepared
                .diff()
                .files
                .iter()
                .filter(|f| !self.picks.contains_key(&f.path))
                .map(|f| (f.path.clone(), SplitPick::All))
                .collect(),
        );
        self.update_picks(cx);
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use ui::focus::{FocusNext, FocusPrev};
        use ui::NodeExt;
        let t = theme(cx);
        let files = &self.prepared.diff().files;
        let read = matches!(*self.session, Session::Read);
        let editing = self.mode == Mode::Edit;
        let mut header = h_flex()
            .w_full()
            .h(px(48.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(t.border1)
            .bg(t.bg1)
            .gap(px(8.))
            .px(px(14.))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.session.title()),
            );
        let mut label = "Accept";
        let mut disabled = false;
        let info;
        match self.session.as_ref() {
            Session::Read => {
                info = match files.len() {
                    0 => "No differences".into(),
                    1 => "1 changed file".into(),
                    n => format!("{n} changed files"),
                };
                label = "Done";
            }
            Session::Split(_) => {
                let summary = split::split_summary(self.prepared.diff(), &self.picks);
                disabled = !summary.valid;
                label = "Keep selected";
                info = format!(
                    "jj diffedit removes unchecked edits. jj split keeps them in the second revision. · {} whole, {} partial of {} files",
                    summary.whole,
                    summary.partial,
                    files.len()
                );
                header = header
                    .child(
                        btn("remaining", "Select remaining")
                            .small()
                            .tooltip("Select untouched files and clear current picks (⌘I)")
                            .on_click(cx.listener(|this, _, _, cx| this.invert(cx))),
                    )
                    .child(
                        btn("none", "Clear")
                            .small()
                            .disabled(self.picks.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.picks = Rc::default();
                                this.update_picks(cx);
                            })),
                    );
            }
            Session::Merge(merge) => {
                let mut modes = vec![];
                if merge.is_text() {
                    modes.push(Segment::text(
                        Mode::Regions,
                        if merge.clean() {
                            "Auto merge"
                        } else {
                            "Regions"
                        },
                    ));
                }
                modes.extend([
                    Segment::text(Mode::Left, "Left"),
                    Segment::text(Mode::Base, "Base"),
                    Segment::text(Mode::Right, "Right"),
                ]);
                if merge.is_text() {
                    modes.push(Segment::text(Mode::Edit, "Edit result"));
                }
                header = header.child(segmented(
                    "mode",
                    "Resolution",
                    modes,
                    &self.mode,
                    cx,
                    cx.listener(|this, mode: &Mode, window, cx| {
                        this.change_mode(*mode, window, cx)
                    }),
                ));
                info = match self.mode {
                    Mode::Regions if merge.clean() => {
                        "Merged cleanly. Review the result against base.".into()
                    }
                    Mode::Regions => {
                        "Choose each region · 1 left, 2 right, 0 base, B both, N/P next or previous"
                            .into()
                    }
                    Mode::Left => {
                        "Use the entire left file, discarding all right-side changes.".into()
                    }
                    Mode::Right => {
                        "Use the entire right file, discarding all left-side changes.".into()
                    }
                    Mode::Base => {
                        "Use the entire base file, discarding changes on both sides.".into()
                    }
                    Mode::Edit => format!(
                        "{} · Resolve the markers in this independent draft.",
                        files[0].path
                    ),
                };
            }
        }
        header = header.child(div().flex_1()).when(!editing, |header| {
            header
                .child(
                    btn("tool-find", "Find")
                        .small()
                        .tooltip("Find in comparison (⌘F)")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.find(!this.finding, window, cx)),
                        ),
                )
                .child(segmented(
                    "layout",
                    "Diff layout",
                    vec![
                        Segment::text(false, "Unified"),
                        Segment::text(true, "Split"),
                    ],
                    &self.split,
                    cx,
                    cx.listener(|this, value: &bool, window, cx| {
                        this.split = *value;
                        this.view.update(cx, |s, cx| s.set_split(*value, cx));
                        window.focus(&this.view.focus_handle(cx), cx);
                        cx.notify();
                    }),
                ))
        });
        let mut root = v_flex()
            .size_full()
            .bg(t.bg0)
            .text_color(t.text1)
            .text_size(px(13.))
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrev, window, cx| window.focus_prev(cx))
            .on_key_down(cx.listener(Self::key))
            .child(header);
        if self.finding {
            let (idx, total) = self.view.read(cx).find_position();
            root =
                root.child(
                    h_flex()
                        .gap(px(10.))
                        .px(px(14.))
                        .py(px(6.))
                        .bg(t.bg1)
                        .child(
                            div()
                                .w(px(340.))
                                .child(ui::input::field(&self.search, window, cx)),
                        )
                        .child(format!("{} of {total}", (idx + 1).min(total)))
                        .child(btn("done-find", "Close find").small().on_click(
                            cx.listener(|this, _, window, cx| this.find(false, window, cx)),
                        )),
                );
        }
        let mut content = v_flex().min_h_0().flex_1().overflow_hidden();
        if editing {
            let rows = ((f32::from(window.viewport_size().height) - 154.) / 18.)
                .floor()
                .max(5.) as usize;
            let raw = self.raw.as_ref().unwrap();
            raw.update(cx, |input, cx| input.set_rows(Some(rows), cx));
            content = content
                .p(px(12.))
                .font_family(t.mono.clone())
                .child(ui::input::field(raw, window, cx));
        } else {
            content = content.child(self.view.clone());
        }
        let (message, color) = if self.busy {
            ("Saving…".to_owned(), t.text2)
        } else if let Some(warning) = &self.warning {
            (warning.clone(), t.danger)
        } else {
            (info, t.text2)
        };
        root.child(content).child(
            h_flex()
                .bg(t.bg1)
                .px(px(14.))
                .gap(px(8.))
                .h(px(52.))
                .flex_shrink_0()
                .border_t_1()
                .border_color(t.border1)
                .child(
                    div()
                        .id("tool-status")
                        .status(message.clone())
                        .text_color(color)
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(message),
                )
                .when(!read, |bar| {
                    bar.child(
                        btn("tool-cancel", "Cancel")
                            .tooltip(if editing || self.finding {
                                "Cancel and discard edits"
                            } else {
                                "Cancel and discard edits (Esc)"
                            })
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, _| this.cancel())),
                    )
                })
                .child(
                    btn("tool-ok", label)
                        .primary()
                        .disabled(disabled || self.busy)
                        .tooltip(format!("{label} (⌘↵)"))
                        .on_click(cx.listener(|this, _, _, cx| this.accept(cx))),
                ),
        )
    }
}
