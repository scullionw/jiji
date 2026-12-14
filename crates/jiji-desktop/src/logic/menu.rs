//! What the context menu offers for whatever sits under a right-click.
//! Pure: targets in, sections of items out — the same affordance rules the
//! change header and the palette use, so the routes never disagree.

use jiji_core::snapshot::{
    BookmarkState, DiffHunk, DiffLineKind, FileDiff, FileDiffContent, FileStatus, GraphNode,
    RepoSnapshot, SplitHunk,
};
use jiji_forge::{ChecksRollup, PrState, PrSummary};

use super::conflicts::merge_tool_label;
use super::inspect::{action_availability, find_node, CompareMode};
use super::merge::can_merge;
use super::split::{can_select_hunks, can_select_lines, hunk_coords, Part, Preselect};
use crate::app::{Section, UiIntent};
use crate::host::integrations::AppInfo;
use crate::ui::IconName;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardOp {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// What to do about a misspelled word, from its menu.
#[derive(Clone, Debug, PartialEq)]
pub enum SpellChoice {
    /// Put this in its place.
    Use(String),
    /// Stop flagging it in this field.
    Ignore,
    /// Add it to the user's dictionary.
    Learn,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuAction {
    Clipboard(ClipboardOp),
    Spell(SpellChoice),
    CopyText(String),
    ManageTags(String),
    NewChild(String),
    Edit(String),
    Duplicate(String),
    Revert(String),
    Intent(UiIntent),
    Palette,
    Refresh,
    ChooseRepo,
    Undo,
    Section(Section),
    OpenUrl(String),
    OpenInEditor {
        editor: String,
        path: String,
        line: Option<u32>,
    },
    RevealInFinder(String),
    OpenInTerminal(String),
    ResolveConflict {
        change_id: String,
        path: String,
    },
    InspectFile {
        change_id: String,
        path: String,
    },
    AnnotateFile {
        change_id: String,
        path: String,
    },
    RestoreFile {
        commit_id: String,
        path: String,
    },
    RestoreHunk {
        commit_id: String,
        path: String,
        hunk: SplitHunk,
    },
    RestoreOperation(String),
    RevertOperation(String),
    PushBookmark(String),
    TrackBookmark {
        name: String,
        remote: String,
    },
    UntrackBookmark {
        name: String,
        remote: String,
    },
    DeleteBookmark(String),
    Feedback(u64),
    RerunCi(u64),
    FetchPr {
        remote: String,
        number: u64,
        bookmark: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct MenuItem {
    pub id: &'static str,
    pub label: String,
    pub icon: Option<IconName>,
    pub shortcut: Option<&'static str>,
    pub danger: bool,
    pub disabled: bool,
    /// Set in bold: a spelling guess, apart from the commands.
    pub strong: bool,
    pub action: Option<MenuAction>,
    /// A submenu, when the item opens one instead of acting.
    pub children: Vec<MenuSection>,
}

pub type MenuSection = Vec<MenuItem>;

/// Bare keys in the focused graph. The menu and palette show the same bindings.
pub fn change_shortcut(id: &str) -> Option<&'static str> {
    Some(match id {
        "change.describe" => "D",
        "change.new" => "N",
        "change.merge" => "M",
        "change.edit" => "E",
        "change.bookmark" => "B",
        "change.rebase" => "R",
        "change.split" => "X",
        "change.squash" => "S",
        "change.abandon" => "A",
        "change.evolog" => "V",
        _ => return None,
    })
}

impl MenuItem {
    fn new(id: &'static str, label: impl Into<String>, icon: IconName, action: MenuAction) -> Self {
        Self {
            id,
            label: label.into(),
            icon: Some(icon),
            shortcut: change_shortcut(id),
            danger: false,
            disabled: false,
            strong: false,
            action: Some(action),
            children: Vec::new(),
        }
    }

    fn plain(id: &'static str, label: impl Into<String>, action: MenuAction) -> Self {
        Self {
            icon: None,
            ..Self::new(id, label, IconName::Dot, action)
        }
    }

    fn shortcut(mut self, keys: &'static str) -> Self {
        self.shortcut = Some(keys);
        self
    }

    fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    fn submenu(
        id: &'static str,
        label: impl Into<String>,
        icon: IconName,
        children: MenuSection,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            icon: Some(icon),
            shortcut: None,
            danger: false,
            disabled: false,
            strong: false,
            action: None,
            children: vec![children],
        }
    }
}

fn copy_item(id: &'static str, label: &str, text: impl Into<String>) -> MenuItem {
    MenuItem::new(id, label, IconName::Copy, MenuAction::CopyText(text.into()))
}

/// What sits under the pointer.
pub enum MenuTarget<'a> {
    /// A text field.
    Editable {
        has_selection: bool,
        read_only: bool,
        /// What a misspelled word under the pointer might have been, best
        /// first: present only on a misspelling.
        guesses: Option<&'a [String]>,
    },
    Change {
        node: &'a GraphNode,
        /// Whether "against trunk" / "against stack base" can apply.
        compare_trunk: bool,
        compare_base: bool,
        /// The bookmark this change heads a landable stack under.
        land_bookmark: Option<String>,
        shippable: bool,
    },
    Diff {
        file: &'a FileDiff,
        change_id: &'a str,
        /// The diff is the change's own and the change can be rewritten.
        mutable: bool,
        review: Option<&'a jiji_core::review::Status>,
        /// The line under the pointer: its old and new numbers.
        line: Option<(Option<u32>, Option<u32>)>,
        resolve_tool: Option<&'a str>,
    },
    Bookmark {
        bookmark: &'a BookmarkState,
        pr: Option<&'a PrSummary>,
        has_remotes: bool,
    },
    Pr {
        pr: &'a PrSummary,
        remote: Option<&'a str>,
        review_bookmark_taken: bool,
    },
    Operation {
        op_id: &'a str,
        is_current: bool,
    },
    Conflict {
        change_id: Option<&'a str>,
        path: &'a str,
        is_working_copy: bool,
        resolve_tool: Option<&'a str>,
    },
    Breadcrumb,
    Surface,
}

pub struct MenuContext<'a> {
    pub snapshot: Option<&'a RepoSnapshot>,
    /// Text selected on the surface (not in a field).
    pub selection: &'a str,
    pub target: MenuTarget<'a>,
    /// Editors in the order menus offer them.
    pub editors: &'a [AppInfo],
    pub can_undo: bool,
}

/// The local bookmark a fetched PR head lands on.
pub fn review_bookmark(number: u64) -> String {
    format!("pr/{number}")
}

/// Whether a local bookmark already has this name. A remote-only entry
/// does not: a local bookmark may share its name.
pub fn bookmark_taken(name: &str, bookmarks: &[BookmarkState]) -> bool {
    let name = name.trim();
    bookmarks
        .iter()
        .any(|bookmark| bookmark.is_local && bookmark.name == name)
}

pub fn can_rerun(pr: &PrSummary) -> bool {
    pr.state == PrState::Open
        && pr.checks == ChecksRollup::Failing
        && jiji_core::request::Project::parse(&pr.url).is_some_and(|url| {
            jiji_forge::ForgeProvider::for_host(&url.host)
                == Some(jiji_forge::ForgeProvider::GitHub)
        })
}

// ── Patch text ──

/// The hunk a rendered line belongs to, matched on whichever side the row
/// carries.
pub fn hunk_at(hunks: &[DiffHunk], line: (Option<u32>, Option<u32>)) -> Option<(usize, &DiffHunk)> {
    hunks.iter().enumerate().find(|(_, hunk)| {
        let coords = hunk_coords(hunk);
        let in_new = line
            .1
            .is_some_and(|no| no >= hunk.new_start && no < hunk.new_start + coords.new_lines);
        let in_old = line
            .0
            .is_some_and(|no| no >= hunk.old_start && no < hunk.old_start + coords.old_lines);
        in_new || in_old
    })
}

/// The clicked line's index into its hunk's rendered lines — the
/// coordinate `SplitHunk::lines` speaks. `None` when the click landed on a
/// context line (no change to pick) or outside the hunk.
pub fn line_index_at(hunk: &DiffHunk, line: (Option<u32>, Option<u32>)) -> Option<u32> {
    let (mut old_no, mut new_no) = (hunk.old_start, hunk.new_start);
    for (index, l) in hunk.lines.iter().enumerate() {
        let hit = (line.0 == Some(old_no) && l.kind != DiffLineKind::Added)
            || (line.1 == Some(new_no) && l.kind != DiffLineKind::Removed);
        if hit {
            return (l.kind != DiffLineKind::Context).then_some(index as u32);
        }
        old_no += u32::from(l.kind != DiffLineKind::Added);
        new_no += u32::from(l.kind != DiffLineKind::Removed);
    }
    None
}

/// One file's diff — or a single hunk of it — serialized as a unified
/// patch, for pasting into reviews and chats. Empty for non-text content.
pub fn unified_patch(file: &FileDiff, hunk: Option<&DiffHunk>) -> String {
    let FileDiffContent::Text { hunks, .. } = &file.content else {
        return String::new();
    };
    let old_name = if file.status == FileStatus::Added {
        "/dev/null".to_owned()
    } else {
        format!("a/{}", file.renamed_from.as_deref().unwrap_or(&file.path))
    };
    let new_name = if file.status == FileStatus::Removed {
        "/dev/null".to_owned()
    } else {
        format!("b/{}", file.path)
    };
    let mut out = format!("--- {old_name}\n+++ {new_name}\n");
    let one;
    let hunks: &[DiffHunk] = match hunk {
        Some(hunk) => {
            one = [hunk.clone()];
            &one
        }
        None => hunks,
    };
    for hunk in hunks {
        let coords = hunk_coords(hunk);
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_start, coords.old_lines, hunk.new_start, coords.new_lines
        ));
        for line in &hunk.lines {
            out.push(match line.kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Removed => '-',
                DiffLineKind::Added => '+',
            });
            for segment in &line.segments {
                out.push_str(&segment.text);
            }
            out.push('\n');
        }
    }
    out
}

// ── Menus ──

fn editor_items(
    editors: &[AppInfo],
    ids: (&'static str, &'static str),
    path: &str,
    line: Option<u32>,
) -> Vec<MenuItem> {
    let Some(first) = editors.first() else {
        return Vec::new();
    };
    let open = |editor: &AppInfo| MenuAction::OpenInEditor {
        editor: editor.id.to_owned(),
        path: path.to_owned(),
        line,
    };
    let mut items = vec![MenuItem::new(
        ids.0,
        format!("Open in {}", first.label),
        IconName::Code,
        open(first),
    )];
    if editors.len() > 1 {
        items.push(MenuItem::submenu(
            ids.1,
            "Open With",
            IconName::Code,
            editors
                .iter()
                .map(|editor| MenuItem::plain("open-with", editor.label, open(editor)))
                .collect(),
        ));
    }
    items
}

/// The most guesses a misspelling's menu offers.
const GUESSES: usize = 6;

fn editable_menu(
    has_selection: bool,
    read_only: bool,
    guesses: Option<&[String]>,
) -> Vec<MenuSection> {
    // A misspelling under the pointer leads with what it might have been,
    // then the ways to leave it be, as Mac text fields do.
    let mut spelling = Vec::new();
    if let Some(guesses) = guesses {
        spelling.push(if guesses.is_empty() {
            vec![MenuItem::plain(
                "spell.none",
                "No Guesses Found",
                MenuAction::Spell(SpellChoice::Ignore),
            )
            .disabled(true)]
        } else {
            guesses
                .iter()
                .take(GUESSES)
                .map(|guess| MenuItem {
                    strong: true,
                    ..MenuItem::plain(
                        "spell.guess",
                        guess.clone(),
                        MenuAction::Spell(SpellChoice::Use(guess.clone())),
                    )
                })
                .collect()
        });
        spelling.push(vec![
            MenuItem::plain(
                "spell.ignore",
                "Ignore Spelling",
                MenuAction::Spell(SpellChoice::Ignore),
            ),
            MenuItem::plain(
                "spell.learn",
                "Learn Spelling",
                MenuAction::Spell(SpellChoice::Learn),
            ),
        ]);
    }
    let copy = MenuItem::new(
        "edit.copy",
        "Copy",
        IconName::Copy,
        MenuAction::Clipboard(ClipboardOp::Copy),
    )
    .shortcut("⌘C")
    .disabled(!has_selection);
    let select_all = vec![MenuItem::new(
        "edit.selectAll",
        "Select All",
        IconName::TextSelect,
        MenuAction::Clipboard(ClipboardOp::SelectAll),
    )
    .shortcut("⌘A")];
    // Text to read offers what reading can do with it.
    if read_only {
        return vec![vec![copy], select_all];
    }
    spelling.extend([
        vec![
            MenuItem::new(
                "edit.cut",
                "Cut",
                IconName::Scissors,
                MenuAction::Clipboard(ClipboardOp::Cut),
            )
            .shortcut("⌘X")
            .disabled(!has_selection),
            copy,
            MenuItem::new(
                "edit.paste",
                "Paste",
                IconName::Clipboard,
                MenuAction::Clipboard(ClipboardOp::Paste),
            )
            .shortcut("⌘V"),
        ],
        select_all,
    ]);
    spelling
}

pub fn change_actions(snapshot: &RepoSnapshot, node: &GraphNode) -> MenuSection {
    let avail = action_availability(snapshot, node);
    let id = || node.id.clone();
    let intent = |intent: UiIntent| MenuAction::Intent(intent);
    let mut change = Vec::new();
    if avail.describe {
        change.push(MenuItem::new(
            "change.describe",
            if node.description.trim().is_empty() {
                "Describe Change…"
            } else {
                "Edit Description…"
            },
            IconName::Edit,
            intent(UiIntent::Describe),
        ));
    }
    change.push(MenuItem::new(
        "change.new",
        "New Child Change",
        IconName::Plus,
        MenuAction::NewChild(id()),
    ));
    // On any change, immutable ones too: neither rewrites anything. Not on
    // a row that stands for a rewritten commit, which nothing can build on.
    if can_merge(node) {
        change.push(MenuItem::new(
            "change.merge",
            "New Merge Change…",
            IconName::GitMerge,
            intent(UiIntent::Merge),
        ));
        change.push(MenuItem::new(
            "change.workspace",
            "New Workspace Here…",
            IconName::Workspaces,
            intent(UiIntent::NewWorkspace {
                revision: Some(id()),
            }),
        ));
    }
    if avail.edit {
        change.push(MenuItem::new(
            "change.edit",
            "Edit Change",
            IconName::AtSign,
            MenuAction::Edit(id()),
        ));
    }
    change.push(MenuItem::new(
        "change.duplicate",
        "Duplicate Change",
        IconName::Copy,
        MenuAction::Duplicate(id()),
    ));
    if !node.is_empty {
        change.push(MenuItem::new(
            "change.revert",
            "Revert Change",
            IconName::Undo,
            MenuAction::Revert(id()),
        ));
    }
    change.push(MenuItem::new(
        "change.bookmark",
        "Bookmark…",
        IconName::Bookmark,
        intent(UiIntent::Bookmark),
    ));
    if matches!(snapshot.backend.as_str(), "jj-lib" | "ssh") {
        if avail.rebase {
            change.push(MenuItem::new(
                "change.format",
                "Run Formatters…",
                IconName::Terminal,
                intent(UiIntent::Show(crate::app::Overlay::Formatters)),
            ));
        }
        change.push(MenuItem::new(
            "change.bisect",
            "Bisect from Here…",
            IconName::Search,
            intent(UiIntent::Show(crate::app::Overlay::Bisect)),
        ));
        change.push(MenuItem::new(
            "change.tags",
            "Manage Tags…",
            IconName::Tag,
            MenuAction::ManageTags(id()),
        ));
    }
    if avail.rebase {
        change.push(MenuItem::new(
            "change.rebase",
            "Rebase…",
            IconName::Rebase,
            intent(UiIntent::Rebase),
        ));
    }
    if avail.split {
        change.push(MenuItem::new(
            "change.split",
            "Split Change…",
            IconName::Split,
            intent(UiIntent::Split {
                into: false,
                pick: None,
            }),
        ));
    }
    if avail.squash {
        change.push(MenuItem::new(
            "change.squash",
            "Squash into Parent",
            IconName::Squash,
            intent(UiIntent::Squash),
        ));
    }
    if avail.split {
        change.push(MenuItem::new(
            "change.absorb",
            "Absorb into Ancestors…",
            IconName::Squash,
            intent(UiIntent::Absorb),
        ));
    }
    if avail.abandon {
        if matches!(snapshot.backend.as_str(), "jj-lib" | "ssh") {
            change.push(MenuItem::new(
                "change.hide",
                "Hide Change…",
                IconName::Eye,
                intent(UiIntent::Show(crate::app::Overlay::Hide)),
            ));
        }
        change.push(
            MenuItem::new(
                "change.abandon",
                "Abandon Change",
                IconName::Trash,
                intent(UiIntent::Abandon),
            )
            .danger(),
        );
    }

    change.push(MenuItem::new(
        "change.evolog",
        "Show Evolution",
        IconName::Operations,
        intent(UiIntent::Evolog),
    ));
    change
}

#[allow(clippy::too_many_arguments)]
fn change_menu(
    snapshot: &RepoSnapshot,
    node: &GraphNode,
    compare_trunk: bool,
    compare_base: bool,
    land_bookmark: Option<&str>,
    shippable: bool,
) -> Vec<MenuSection> {
    let change = change_actions(snapshot, node);
    let intent = MenuAction::Intent;
    let compare = |mode: Option<CompareMode>| intent(UiIntent::Compare(mode));
    let mut compare_children = vec![MenuItem::plain(
        "change.compare.parent",
        "Against Parent",
        compare(Some(CompareMode::Parent)),
    )];
    if compare_trunk {
        let trunk = if snapshot.trunk_bookmark.is_empty() {
            "trunk"
        } else {
            &snapshot.trunk_bookmark
        };
        compare_children.push(MenuItem::plain(
            "change.compare.trunk",
            format!("Against {trunk}"),
            compare(Some(CompareMode::Trunk)),
        ));
    }
    if compare_base {
        compare_children.push(MenuItem::plain(
            "change.compare.base",
            "Against Stack Base",
            compare(Some(CompareMode::Base)),
        ));
    }
    compare_children.push(MenuItem::plain(
        "change.compare.pick",
        "Against Any Change…",
        compare(None),
    ));
    let view = vec![MenuItem::submenu(
        "change.compare",
        "Compare",
        IconName::Compare,
        compare_children,
    )];

    let mut publish = Vec::new();
    if snapshot.gerrit.is_some() && !node.is_settled() {
        for (id, label, update) in [
            ("change.gerritUpload", "Upload to Gerrit…", false),
            ("change.gerritUpdate", "Update from Gerrit…", true),
        ] {
            publish.push(MenuItem::new(
                id,
                label,
                if update {
                    IconName::ArrowDown
                } else {
                    IconName::ArrowUp
                },
                intent(UiIntent::Show(crate::app::Overlay::Gerrit { update })),
            ));
        }
    }
    if !node.is_settled() && node.parent_count <= 1 && forge(snapshot).is_some() {
        publish.push(MenuItem::new(
            "change.publishSeries",
            "Preview a Request per Change…",
            IconName::Publish,
            intent(UiIntent::PublishSeries {
                change: node.id.clone(),
            }),
        ));
    }
    if let Some(bookmark) = land_bookmark {
        publish.push(MenuItem::new(
            "change.land",
            format!("Land {bookmark}…"),
            IconName::Publish,
            intent(UiIntent::Land {
                bookmark: bookmark.to_owned(),
            }),
        ));
    }
    if shippable {
        publish.push(MenuItem::new(
            "change.ship",
            "Ship to Trunk…",
            IconName::Publish,
            intent(UiIntent::Ship {
                head: node.id.clone(),
            }),
        ));
    }

    let mut copies = vec![
        copy_item(
            "change.copyChangeId",
            "Copy Change ID",
            node.change_id.clone(),
        ),
        copy_item(
            "change.copyCommitId",
            "Copy Commit ID",
            node.commit_id.clone(),
        ),
    ];
    if !node.description.trim().is_empty() {
        copies.push(copy_item(
            "change.copyDescription",
            "Copy Description",
            node.description.clone(),
        ));
    }
    [change, view, publish, copies]
        .into_iter()
        .filter(|section| !section.is_empty())
        .collect()
}

fn diff_menu(
    snapshot: &RepoSnapshot,
    file: &FileDiff,
    change_id: &str,
    mutable: bool,
    line: Option<(Option<u32>, Option<u32>)>,
    resolve_tool: Option<&str>,
    editors: &[AppInfo],
) -> Vec<MenuSection> {
    let abs_path = format!("{}/{}", snapshot.repo_path, file.path);
    let mut sections = Vec::new();
    if file.status != FileStatus::Removed {
        let jump = line.and_then(|(old, new)| new.or(old));
        let mut open = editor_items(
            editors,
            ("diff.openEditor", "diff.openWith"),
            &abs_path,
            jump,
        );
        if !open.is_empty() {
            open.push(MenuItem::new(
                "diff.reveal",
                if cfg!(target_os = "macos") {
                    "Reveal in Finder"
                } else {
                    "Show in file manager"
                },
                IconName::Folder,
                MenuAction::RevealInFinder(abs_path.clone()),
            ));
            sections.push(open);
        }
    }
    if let Some(tool) = resolve_tool {
        sections.push(vec![MenuItem::new(
            "diff.resolve",
            format!("Resolve in {}…", merge_tool_label(tool)),
            IconName::Conflicts,
            MenuAction::ResolveConflict {
                change_id: change_id.to_owned(),
                path: file.path.clone(),
            },
        )]);
    }
    let hunks: &[DiffHunk] = match &file.content {
        FileDiffContent::Text { hunks, .. } => hunks,
        _ => &[],
    };
    sections.push(vec![MenuItem::new(
        "diff.inspect",
        "File History and Preview",
        IconName::FileText,
        MenuAction::InspectFile {
            change_id: change_id.to_owned(),
            path: file.path.clone(),
        },
    )]);
    if file.status != FileStatus::Removed
        && matches!(
            file.content,
            FileDiffContent::Text { .. } | FileDiffContent::Omitted
        )
    {
        sections.push(vec![MenuItem::new(
            "diff.annotate",
            "Annotate File",
            IconName::Eye,
            MenuAction::AnnotateFile {
                change_id: change_id.to_owned(),
                path: file.path.clone(),
            },
        )]);
    }
    let mut copies = vec![
        copy_item("diff.copyPath", "Copy Path", file.path.clone()),
        copy_item("diff.copyAbsPath", "Copy Absolute Path", abs_path),
    ];
    let clicked_hunk = line.and_then(|line| hunk_at(hunks, line));
    if !hunks.is_empty() {
        if let Some((_, hunk)) = clicked_hunk {
            copies.push(copy_item(
                "diff.copyHunk",
                "Copy Hunk as Patch",
                unified_patch(file, Some(hunk)),
            ));
        }
        copies.push(copy_item(
            "diff.copyFilePatch",
            "Copy File as Patch",
            unified_patch(file, None),
        ));
    }
    sections.push(copies);

    let node = find_node(snapshot, change_id);
    if let (true, Some(node)) = (mutable, node) {
        let mut mutate = Vec::new();
        let mut parts = Vec::new();
        if let (Some((i, hunk)), Some(line), true) = (clicked_hunk, line, can_select_hunks(file)) {
            let restore = |hunk: SplitHunk| MenuAction::RestoreHunk {
                commit_id: node.commit_id.clone(),
                path: file.path.clone(),
                hunk,
            };
            if let Some(index) = line_index_at(hunk, line).filter(|_| can_select_lines(hunk)) {
                parts.push((
                    "diff.splitLine",
                    "diff.moveLine",
                    "Line",
                    Part::Line(i, index),
                ));
                mutate.push(
                    MenuItem::new(
                        "diff.restoreLine",
                        "Discard This Line",
                        IconName::Undo,
                        restore(SplitHunk {
                            lines: Some(vec![index]),
                            ..hunk_coords(hunk)
                        }),
                    )
                    .danger(),
                );
            }
            if hunks.len() > 1 {
                parts.push(("diff.splitHunk", "diff.moveHunk", "Hunk", Part::Hunk(i)));
                mutate.push(
                    MenuItem::new(
                        "diff.restoreHunk",
                        "Discard This Hunk",
                        IconName::Undo,
                        restore(hunk_coords(hunk)),
                    )
                    .danger(),
                );
            }
        }
        if action_availability(snapshot, node).split {
            let start = |into, part| {
                MenuAction::Intent(UiIntent::Split {
                    into,
                    pick: Some(Preselect {
                        commit_id: node.commit_id.clone(),
                        path: file.path.clone(),
                        part,
                    }),
                })
            };
            let file = MenuItem::new(
                "diff.moveFile",
                "Move File to Another Change…",
                IconName::Split,
                start(true, Part::File),
            );
            let item = if parts.is_empty() {
                file
            } else {
                let mut options = Vec::new();
                for (split, move_, name, part) in parts {
                    options.push(MenuItem::plain(
                        split,
                        format!("Split This {name}…"),
                        start(false, part),
                    ));
                    options.push(MenuItem::plain(
                        move_,
                        format!("Move This {name}…"),
                        start(true, part),
                    ));
                }
                options.push(file);
                MenuItem::submenu("diff.pick", "Split or Move", IconName::Split, options)
            };
            mutate.insert(0, item);
        }
        mutate.push(
            MenuItem::new(
                "diff.restoreFile",
                "Discard Changes to File",
                IconName::Undo,
                MenuAction::RestoreFile {
                    commit_id: node.commit_id.clone(),
                    path: file.path.clone(),
                },
            )
            .danger(),
        );
        sections.push(mutate);
    }
    sections
}

fn forge(snapshot: &RepoSnapshot) -> Option<jiji_forge::ForgeRepo> {
    jiji_forge::detect_forge_repo(
        snapshot
            .git_remotes
            .iter()
            .map(|r| (r.name.as_str(), r.url.as_str())),
    )
}

fn bookmark_menu(
    snapshot: Option<&RepoSnapshot>,
    bookmark: &BookmarkState,
    pr: Option<&PrSummary>,
    has_remotes: bool,
) -> Vec<MenuSection> {
    let mut sections = Vec::new();
    if let Some(pr) = pr {
        sections.push(vec![
            MenuItem::new(
                "bookmark.openPr",
                format!("Open PR #{} in Browser", pr.number),
                IconName::Branch,
                MenuAction::OpenUrl(pr.url.clone()),
            ),
            copy_item("bookmark.copyPrUrl", "Copy PR URL", pr.url.clone()),
        ]);
    }
    if let Some(snapshot) =
        snapshot.filter(|_| bookmark.is_local && !bookmark.is_trunk && !bookmark.is_merged)
    {
        if let Some(repo) = forge(snapshot) {
            let mut requests = vec![MenuItem::new(
                "bookmark.publish",
                format!("Preview Publish to {}…", repo.provider.name()),
                IconName::Publish,
                MenuAction::Intent(UiIntent::Publish {
                    bookmark: bookmark.name.clone(),
                }),
            )];
            if pr.is_none() && !snapshot.trunk_bookmark.is_empty() {
                if let Some(url) = repo.compose_url(&snapshot.trunk_bookmark, &bookmark.name) {
                    requests.push(MenuItem::new(
                        "bookmark.compose",
                        if repo.provider == jiji_forge::ForgeProvider::GitLab {
                            "New Merge Request in Browser…"
                        } else {
                            "New Pull Request in Browser…"
                        },
                        IconName::Branch,
                        MenuAction::OpenUrl(url),
                    ));
                }
            }
            sections.push(requests);
        }
    }
    let mut ops = Vec::new();
    if bookmark.is_local && has_remotes {
        ops.push(MenuItem::new(
            "bookmark.push",
            "Push Bookmark",
            IconName::Publish,
            MenuAction::PushBookmark(bookmark.name.clone()),
        ));
    }
    if let (false, Some(remote)) = (bookmark.is_local, &bookmark.remote) {
        let (name, remote) = (bookmark.name.clone(), remote.clone());
        ops.push(if bookmark.tracked {
            MenuItem::new(
                "bookmark.untrack",
                format!("Untrack {name}@{remote}"),
                IconName::Close,
                MenuAction::UntrackBookmark { name, remote },
            )
        } else {
            MenuItem::new(
                "bookmark.track",
                format!("Track {name}@{remote}"),
                IconName::Eye,
                MenuAction::TrackBookmark { name, remote },
            )
        });
    }
    ops.push(MenuItem::new(
        "bookmark.manage",
        "Manage in Bookmarks View",
        IconName::Bookmark,
        MenuAction::Section(Section::Bookmarks),
    ));
    sections.push(ops);
    sections.push(vec![copy_item(
        "bookmark.copyName",
        "Copy Bookmark Name",
        bookmark.name.clone(),
    )]);
    if bookmark.is_local && !bookmark.is_trunk {
        sections.push(vec![MenuItem::new(
            "bookmark.delete",
            "Delete Bookmark",
            IconName::Trash,
            MenuAction::DeleteBookmark(bookmark.name.clone()),
        )
        .danger()]);
    }
    sections
}

fn pr_menu(pr: &PrSummary, remote: Option<&str>, review_bookmark_taken: bool) -> Vec<MenuSection> {
    let mut sections = vec![vec![
        MenuItem::new(
            "pr.feedback",
            "Show Checks",
            IconName::Eye,
            MenuAction::Feedback(pr.number),
        ),
        MenuItem::new(
            "pr.open",
            format!("Open PR #{} in Browser", pr.number),
            IconName::Branch,
            MenuAction::OpenUrl(pr.url.clone()),
        ),
        copy_item("pr.copyUrl", "Copy PR URL", pr.url.clone()),
        copy_item("pr.copyNumber", "Copy PR Number", pr.number.to_string()),
    ]];
    let mut acts = Vec::new();
    if can_rerun(pr) {
        acts.push(MenuItem::new(
            "pr.rerunCi",
            "Re-run Failed CI",
            IconName::Refresh,
            MenuAction::RerunCi(pr.number),
        ));
    }
    if let (Some(remote), PrState::Open, false) = (remote, pr.state, review_bookmark_taken) {
        let bookmark = review_bookmark(pr.number);
        acts.push(MenuItem::new(
            "pr.fetch",
            format!("Fetch Head as {bookmark}"),
            IconName::ArrowDown,
            MenuAction::FetchPr {
                remote: remote.to_owned(),
                number: pr.number,
                bookmark,
            },
        ));
    }
    if !acts.is_empty() {
        sections.push(acts);
    }
    sections
}

fn operation_menu(op_id: &str, is_current: bool) -> Vec<MenuSection> {
    let mut acts = Vec::new();
    if !is_current {
        acts.push(MenuItem::new(
            "op.restore",
            "Restore Repo to This Operation",
            IconName::Restore,
            MenuAction::RestoreOperation(op_id.to_owned()),
        ));
    }
    acts.push(MenuItem::new(
        "op.revert",
        if is_current {
            "Undo This Operation"
        } else {
            "Back Out This Operation"
        },
        IconName::Undo,
        MenuAction::RevertOperation(op_id.to_owned()),
    ));
    vec![
        acts,
        vec![copy_item("op.copyId", "Copy Operation ID", op_id)],
    ]
}

fn conflict_menu(
    repo_path: &str,
    change_id: Option<&str>,
    path: &str,
    is_working_copy: bool,
    resolve_tool: Option<&str>,
    editors: &[AppInfo],
) -> Vec<MenuSection> {
    let mut sections = Vec::new();
    if let (Some(tool), Some(change_id)) = (resolve_tool, change_id) {
        sections.push(vec![MenuItem::new(
            "conflict.resolve",
            format!("Resolve in {}…", merge_tool_label(tool)),
            IconName::Conflicts,
            MenuAction::ResolveConflict {
                change_id: change_id.to_owned(),
                path: path.to_owned(),
            },
        )]);
    }
    // Only the working copy's conflicts are files on disk to open.
    let mut open = if is_working_copy {
        editor_items(
            editors,
            ("conflict.openEditor", "conflict.openWith"),
            &format!("{repo_path}/{path}"),
            None,
        )
    } else {
        Vec::new()
    };
    open.push(copy_item("conflict.copyPath", "Copy Path", path));
    sections.push(open);
    sections
}

fn surface_menu(ctx: &MenuContext, with_repo_section: bool) -> Vec<MenuSection> {
    let mut surface = vec![MenuItem::new(
        "app.palette",
        "Command Palette…",
        IconName::Command,
        MenuAction::Palette,
    )
    .shortcut("⌘K")];
    surface.push(match ctx.snapshot {
        Some(_) => MenuItem::new(
            "app.refresh",
            "Refresh",
            IconName::Refresh,
            MenuAction::Refresh,
        )
        .shortcut("⌘R"),
        None => MenuItem::new(
            "app.openRepo",
            "Open Repository…",
            IconName::Folder,
            MenuAction::ChooseRepo,
        )
        .shortcut("⌘O"),
    });
    if ctx.can_undo {
        surface.push(MenuItem::new(
            "app.undo",
            "Undo Last Operation",
            IconName::Undo,
            MenuAction::Undo,
        ));
    }
    let mut sections = vec![surface];
    if let (Some(snapshot), true) = (ctx.snapshot, with_repo_section) {
        let path = snapshot.repo_path.clone();
        let mut repo = vec![
            copy_item("app.copyRepoPath", "Copy Repository Path", path.clone()),
            MenuItem::new(
                "app.reveal",
                if cfg!(target_os = "macos") {
                    "Reveal in Finder"
                } else {
                    "Show in file manager"
                },
                IconName::Folder,
                MenuAction::RevealInFinder(path.clone()),
            ),
            MenuItem::new(
                "app.terminal",
                "Open in Terminal",
                IconName::Terminal,
                MenuAction::OpenInTerminal(path.clone()),
            ),
        ];
        if let Some(editor) = ctx.editors.first() {
            repo.push(MenuItem::new(
                "app.openRepoEditor",
                format!("Open Repo in {}", editor.label),
                IconName::Code,
                MenuAction::OpenInEditor {
                    editor: editor.id.to_owned(),
                    path,
                    line: None,
                },
            ));
        }
        sections.push(repo);
    }
    sections
}

fn breadcrumb_menu(ctx: &MenuContext) -> Vec<MenuSection> {
    let mut items = Vec::new();
    if ctx.can_undo {
        items.push(MenuItem::new(
            "breadcrumb.undo",
            "Undo Last Operation",
            IconName::Undo,
            MenuAction::Undo,
        ));
    }
    items.push(MenuItem::new(
        "breadcrumb.ops",
        "Show in Operations Timeline",
        IconName::Operations,
        MenuAction::Section(Section::Operations),
    ));
    if let Some(repo) = ctx.snapshot.and_then(forge) {
        items.push(MenuItem::new(
            "breadcrumb.forge",
            format!("Open Project on {}", repo.provider.name()),
            IconName::Branch,
            MenuAction::OpenUrl(repo.project_url()),
        ));
    }
    vec![items]
}

/// The menu for a right-click: a Copy for any selected text first, then
/// what the target itself offers, then (on bare surfaces) the app-level
/// items.
pub fn build_menu(ctx: &MenuContext) -> Vec<MenuSection> {
    if let MenuTarget::Editable {
        has_selection,
        read_only,
        guesses,
    } = ctx.target
    {
        return editable_menu(has_selection, read_only, guesses);
    }
    let mut sections = Vec::new();
    if !ctx.selection.trim().is_empty() {
        sections.push(vec![MenuItem::new(
            "copy.selection",
            "Copy",
            IconName::Copy,
            MenuAction::CopyText(ctx.selection.to_owned()),
        )
        .shortcut("⌘C")]);
    }
    match (&ctx.target, ctx.snapshot) {
        (
            MenuTarget::Change {
                node,
                compare_trunk,
                compare_base,
                land_bookmark,
                shippable,
            },
            Some(snapshot),
        ) => sections.extend(change_menu(
            snapshot,
            node,
            *compare_trunk,
            *compare_base,
            land_bookmark.as_deref(),
            *shippable,
        )),
        (
            MenuTarget::Diff {
                file,
                change_id,
                mutable,
                review,
                line,
                resolve_tool,
            },
            Some(snapshot),
        ) => {
            if let (Some(review), Some((old, new))) = (review, line) {
                if let Some(anchor) = review
                    .files
                    .iter()
                    .find(|f| f.path == file.path)
                    .and_then(|f| f.line_anchor(*old, *new))
                {
                    sections.push(vec![MenuItem::new(
                        "diff.lineNote",
                        "Add Local Note on Line…",
                        IconName::Edit,
                        MenuAction::Intent(UiIntent::ReviewLine {
                            commit: review.commit_id.clone(),
                            path: file.path.clone(),
                            anchor,
                        }),
                    )]);
                }
            }
            sections.extend(diff_menu(
                snapshot,
                file,
                change_id,
                *mutable,
                *line,
                *resolve_tool,
                ctx.editors,
            ))
        }
        (
            MenuTarget::Bookmark {
                bookmark,
                pr,
                has_remotes,
            },
            snapshot,
        ) => sections.extend(bookmark_menu(snapshot, bookmark, *pr, *has_remotes)),
        (
            MenuTarget::Pr {
                pr,
                remote,
                review_bookmark_taken,
            },
            _,
        ) => sections.extend(pr_menu(pr, *remote, *review_bookmark_taken)),
        (MenuTarget::Operation { op_id, is_current }, _) => {
            sections.extend(operation_menu(op_id, *is_current))
        }
        (
            MenuTarget::Conflict {
                change_id,
                path,
                is_working_copy,
                resolve_tool,
            },
            Some(snapshot),
        ) => sections.extend(conflict_menu(
            &snapshot.repo_path,
            *change_id,
            path,
            *is_working_copy,
            *resolve_tool,
            ctx.editors,
        )),
        (MenuTarget::Breadcrumb, _) => sections.extend(breadcrumb_menu(ctx)),
        (MenuTarget::Surface, _) => sections.extend(surface_menu(ctx, true)),
        _ => {}
    }
    if ctx
        .snapshot
        .is_some_and(|s| jiji_core::remote::is_remote(&s.repo_path))
    {
        filter_remote(&mut sections);
    }
    sections
}

fn filter_remote(sections: &mut Vec<MenuSection>) {
    use MenuAction::*;
    for section in sections.iter_mut() {
        section.retain_mut(|row| {
            if !row.children.is_empty() {
                filter_remote(&mut row.children);
                return !row.children.is_empty();
            }
            match &row.action {
                Some(
                    OpenInEditor { .. }
                    | RevealInFinder(_)
                    | OpenInTerminal(_)
                    | ResolveConflict { .. }
                    | PushBookmark(_)
                    | FetchPr { .. }
                    | Section(crate::app::Section::Publish | crate::app::Section::Workspaces),
                ) => false,
                Some(Intent(intent)) => !intent.needs_local(),
                _ => true,
            }
        });
    }
    sections.retain(|section| !section.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_core::snapshot::{DiffLine, NodeKind};
    use crate::testing::snapshot;

    fn ids(sections: &[MenuSection]) -> Vec<&'static str> {
        sections.iter().flatten().map(|item| item.id).collect()
    }

    fn text_file() -> FileDiff {
        use DiffLineKind::*;
        let hunk = |start: u32| DiffHunk {
            old_start: start,
            new_start: start,
            context: None,
            lines: vec![
                DiffLine::plain(Context, "keep"),
                DiffLine::plain(Removed, "old"),
                DiffLine::plain(Added, "new"),
                DiffLine::plain(Added, "extra"),
            ],
        };
        FileDiff {
            path: "src/a.rs".into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: vec![hunk(10), hunk(40)],
                truncated: false,
            },
        }
    }

    #[test]
    fn immutable_changes_offer_no_rewrites() {
        let snapshot = snapshot();
        let base = snapshot
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Immutable)
            .unwrap();
        let menu = build_menu(&MenuContext {
            snapshot: Some(&snapshot),
            selection: "",
            target: MenuTarget::Change {
                node: base,
                compare_trunk: false,
                compare_base: false,
                land_bookmark: None,
                shippable: false,
            },
            editors: &[],
            can_undo: false,
        });
        let ids = ids(&menu);
        assert!(ids.contains(&"change.new") && ids.contains(&"change.bookmark"));
        for rewrite in [
            "change.describe",
            "change.rebase",
            "change.abandon",
            "change.absorb",
        ] {
            assert!(
                !ids.contains(&rewrite),
                "{rewrite} offered on an immutable change"
            );
        }
        assert!(ids.contains(&"change.copyChangeId"));
    }

    #[test]
    fn a_mutable_change_gets_its_verbs_and_a_selection_copies_first() {
        let snapshot = snapshot();
        let node = snapshot
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Mutable && !n.is_empty)
            .unwrap();
        let menu = build_menu(&MenuContext {
            snapshot: Some(&snapshot),
            selection: "picked text",
            target: MenuTarget::Change {
                node,
                compare_trunk: true,
                compare_base: false,
                land_bookmark: Some("feat".into()),
                shippable: true,
            },
            editors: &[],
            can_undo: false,
        });
        assert_eq!(menu[0][0].id, "copy.selection");
        let ids = ids(&menu);
        for id in [
            "change.describe",
            "change.rebase",
            "change.abandon",
            "change.land",
            "change.ship",
        ] {
            assert!(ids.contains(&id), "{id} missing");
        }
        let compare = menu
            .iter()
            .flatten()
            .find(|item| item.id == "change.compare")
            .unwrap();
        let children: Vec<&str> = compare.children[0].iter().map(|i| i.id).collect();
        assert_eq!(
            children,
            [
                "change.compare.parent",
                "change.compare.trunk",
                "change.compare.pick"
            ]
        );
    }

    #[test]
    fn a_changed_line_can_be_discarded_alone() {
        let snapshot = snapshot();
        let node = snapshot
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Mutable && !n.is_empty)
            .unwrap();
        let file = text_file();
        let menu = |line| {
            build_menu(&MenuContext {
                snapshot: Some(&snapshot),
                selection: "",
                target: MenuTarget::Diff {
                    file: &file,
                    change_id: &node.id,
                    mutable: true,
                    review: None,
                    line,
                    resolve_tool: None,
                },
                editors: &[],
                can_undo: false,
            })
        };
        // The added line 11 of the first hunk.
        let on_added = menu(Some((None, Some(11))));
        let restore = on_added
            .iter()
            .flatten()
            .find(|item| item.id == "diff.restoreLine")
            .unwrap();
        assert_eq!(
            restore.action,
            Some(MenuAction::RestoreHunk {
                commit_id: node.commit_id.clone(),
                path: "src/a.rs".into(),
                hunk: SplitHunk {
                    old_start: 10,
                    new_start: 10,
                    old_lines: 2,
                    new_lines: 3,
                    lines: Some(vec![2]),
                },
            })
        );
        // A context line picks no single line, but still its hunk.
        let on_context = ids(&menu(Some((Some(10), Some(10)))));
        assert!(!on_context.contains(&"diff.restoreLine"));
        assert!(on_context.contains(&"diff.restoreHunk") && on_context.contains(&"diff.copyHunk"));
        // A header click has no line: file-level items only.
        let on_header = ids(&menu(None));
        assert!(
            !on_header.contains(&"diff.restoreHunk") && on_header.contains(&"diff.restoreFile")
        );
    }

    #[test]
    fn patches_serialize_with_git_headers() {
        let file = text_file();
        let FileDiffContent::Text { hunks, .. } = &file.content else {
            unreachable!()
        };
        let one = unified_patch(&file, Some(&hunks[1]));
        assert_eq!(
            one,
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -40,2 +40,3 @@\n keep\n-old\n+new\n+extra\n"
        );
        assert_eq!(unified_patch(&file, None).matches("@@ -").count(), 2);
        let mut added = text_file();
        added.status = FileStatus::Added;
        assert!(unified_patch(&added, None).starts_with("--- /dev/null\n+++ b/src/a.rs\n"));
        assert_eq!(line_index_at(&hunks[0], (Some(11), None)), Some(1));
        assert_eq!(hunk_at(hunks, (None, Some(41))).unwrap().1.old_start, 40);
        assert!(hunk_at(hunks, (None, Some(99))).is_none());
    }

    #[test]
    fn text_fields_get_the_clipboard_menu() {
        let menu = build_menu(&MenuContext {
            snapshot: None,
            selection: "ignored",
            target: MenuTarget::Editable {
                has_selection: false,
                read_only: false,
                guesses: None,
            },
            editors: &[],
            can_undo: false,
        });
        assert_eq!(
            ids(&menu),
            ["edit.cut", "edit.copy", "edit.paste", "edit.selectAll"]
        );
        assert!(menu[0][0].disabled && menu[0][1].disabled && !menu[0][2].disabled);
    }

    #[test]
    fn the_bare_surface_offers_app_and_repo_items() {
        let snapshot = snapshot();
        let editors = [AppInfo {
            id: "zed",
            label: "Zed",
        }];
        let menu = build_menu(&MenuContext {
            snapshot: Some(&snapshot),
            selection: "",
            target: MenuTarget::Surface,
            editors: &editors,
            can_undo: true,
        });
        assert_eq!(
            ids(&menu),
            [
                "app.palette",
                "app.refresh",
                "app.undo",
                "app.copyRepoPath",
                "app.reveal",
                "app.terminal",
                "app.openRepoEditor"
            ]
        );
    }

    // ── Ported from the Tauri app's menu.test.ts, and diff.test.ts's
    // hunk lookup and patch text, which live here now ──

    use jiji_forge::ReviewDecision;

    fn change(id: &str, kind: NodeKind, parents: &[&str]) -> GraphNode {
        GraphNode {
            id: id.into(),
            change_id: id.into(),
            commit_id: format!("c{id}"),
            description: format!("change {id}"),
            author: "test".into(),
            timestamp: "2026-06-10T12:00:00Z".into(),
            kind,
            parents: parents.iter().map(|p| (*p).to_owned()).collect(),
            elided_parents: vec![],
            bookmarks: vec![],
            tags: vec![],
            is_empty: false,
            has_conflict: false,
            is_divergent: false,
            held: false,
            old_copies_held: false,
            remote_bookmarks: vec![],
            parent_count: parents.len() as u32,
        }
    }

    fn repo(nodes: Vec<GraphNode>) -> RepoSnapshot {
        RepoSnapshot {
            repo_path: "/tmp/repo".into(),
            trunk_bookmark: "main".into(),
            nodes,
            ..snapshot()
        }
    }

    fn menu(snapshot: Option<&RepoSnapshot>, target: MenuTarget) -> Vec<MenuSection> {
        build_menu(&MenuContext {
            snapshot,
            selection: "",
            target,
            editors: &[],
            can_undo: false,
        })
    }

    fn sections(menu: &[MenuSection]) -> Vec<Vec<&'static str>> {
        menu.iter()
            .map(|section| section.iter().map(|item| item.id).collect())
            .collect()
    }

    fn find<'a>(menu: &'a [MenuSection], id: &str) -> Option<&'a MenuItem> {
        menu.iter().flatten().find_map(|item| {
            if item.id == id {
                Some(item)
            } else {
                find(&item.children, id)
            }
        })
    }

    fn change_target(node: &GraphNode) -> MenuTarget<'_> {
        MenuTarget::Change {
            node,
            compare_trunk: false,
            compare_base: false,
            land_bookmark: None,
            shippable: false,
        }
    }

    /// One hunk at line 1: a context line, then an added one.
    fn lib_rs() -> FileDiff {
        use DiffLineKind::*;
        FileDiff {
            path: "src/lib.rs".into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: vec![DiffHunk {
                    old_start: 1,
                    new_start: 1,
                    context: None,
                    lines: vec![DiffLine::plain(Context, "a"), DiffLine::plain(Added, "b")],
                }],
                truncated: false,
            },
        }
    }

    fn diff_target<'a>(
        file: &'a FileDiff,
        mutable: bool,
        line: Option<(Option<u32>, Option<u32>)>,
    ) -> MenuTarget<'a> {
        MenuTarget::Diff {
            file,
            change_id: "aaaa",
            mutable,
            review: None,
            line,
            resolve_tool: None,
        }
    }

    fn field(has_selection: bool, read_only: bool) -> MenuTarget<'static> {
        MenuTarget::Editable {
            has_selection,
            read_only,
            guesses: None,
        }
    }

    #[test]
    fn a_text_field_offers_editing_and_nothing_else() {
        let menu = menu(None, field(true, false));
        assert_eq!(
            sections(&menu),
            [
                vec!["edit.cut", "edit.copy", "edit.paste"],
                vec!["edit.selectAll"]
            ]
        );
        assert!(menu.iter().flatten().all(|item| !item.disabled));
    }

    #[test]
    fn cut_and_copy_need_a_selection_and_text_to_read_offers_reading() {
        let none = menu(None, field(false, false));
        assert!(find(&none, "edit.cut").unwrap().disabled);
        assert!(find(&none, "edit.copy").unwrap().disabled);
        assert!(!find(&none, "edit.paste").unwrap().disabled);
        // Better than the old menu's greyed Cut and Paste: text that
        // cannot change offers only what reading does.
        let read_only = menu(None, field(true, true));
        assert_eq!(
            sections(&read_only),
            [vec!["edit.copy"], vec!["edit.selectAll"]]
        );
    }

    #[test]
    fn a_mutable_change_offers_its_whole_command_set_and_its_ids() {
        let target = change("aaaa", NodeKind::Mutable, &["bbbb"]);
        let snapshot = repo(vec![target.clone(), change("bbbb", NodeKind::Mutable, &[])]);
        let menu = menu(Some(&snapshot), change_target(&target));
        assert_eq!(
            sections(&menu),
            [
                vec![
                    "change.describe",
                    "change.new",
                    "change.merge",
                    "change.workspace",
                    "change.edit",
                    "change.duplicate",
                    "change.revert",
                    "change.bookmark",
                    "change.rebase",
                    "change.split",
                    "change.squash",
                    "change.absorb",
                    "change.abandon",
                    "change.evolog",
                ],
                vec!["change.compare"],
                vec!["change.publishSeries"],
                vec![
                    "change.copyChangeId",
                    "change.copyCommitId",
                    "change.copyDescription"
                ],
            ]
        );
        assert!(find(&menu, "change.abandon").unwrap().danger);
        assert_eq!(
            find(&menu, "change.copyChangeId").unwrap().action,
            Some(MenuAction::CopyText("aaaa".into()))
        );
        // The merge opens its panel on this change: right under the plain
        // new change, whose longer form it is.
        let merge = find(&menu, "change.merge").unwrap();
        assert_eq!(merge.label, "New Merge Change…");
        assert_eq!(merge.action, Some(MenuAction::Intent(UiIntent::Merge)));
    }

    #[test]
    fn a_row_that_stands_for_a_rewritten_commit_is_offered_no_merge() {
        // A remote bookmark still on the version a change had before it
        // was amended: the row goes by its commit id and is no copy of a
        // divergent change. Nothing can be built on it.
        let mut stale = change("0a1b2c3d", NodeKind::Immutable, &[]);
        stale.change_id = "aaaa".into();
        let current = change("aaaa", NodeKind::Mutable, &[]);
        let snapshot = repo(vec![current.clone(), stale.clone()]);
        let on_stale = menu(Some(&snapshot), change_target(&stale));
        assert!(find(&on_stale, "change.merge").is_none());
        let on_current = menu(Some(&snapshot), change_target(&current));
        assert!(find(&on_current, "change.merge").is_some());
        // One copy of a divergent change goes by its commit id too, and
        // is a commit like any other.
        let mut copy = change("0d1e2f3a", NodeKind::Mutable, &[]);
        copy.change_id = "cccc".into();
        copy.is_divergent = true;
        let snapshot = repo(vec![copy.clone()]);
        let on_copy = menu(Some(&snapshot), change_target(&copy));
        assert!(find(&on_copy, "change.merge").is_some());
    }

    #[test]
    fn an_immutable_change_offers_only_what_rewrites_nothing() {
        let target = change("base", NodeKind::Immutable, &[]);
        let snapshot = repo(vec![target.clone()]);
        let menu = menu(Some(&snapshot), change_target(&target));
        assert_eq!(
            sections(&menu)[0],
            [
                "change.new",
                "change.merge",
                "change.workspace",
                "change.duplicate",
                "change.revert",
                "change.bookmark",
                "change.evolog",
            ]
        );
    }

    #[test]
    fn the_compare_submenu_offers_what_resolves_and_names_trunk() {
        let target = change("aaaa", NodeKind::Mutable, &[]);
        let snapshot = repo(vec![target.clone()]);
        let menu = menu(
            Some(&snapshot),
            MenuTarget::Change {
                node: &target,
                compare_trunk: true,
                compare_base: false,
                land_bookmark: None,
                shippable: false,
            },
        );
        let compare = find(&menu, "change.compare").unwrap();
        assert_eq!(
            sections(&compare.children),
            [vec![
                "change.compare.parent",
                "change.compare.trunk",
                "change.compare.pick"
            ]]
        );
        assert_eq!(
            find(&menu, "change.compare.trunk").unwrap().label,
            "Against main"
        );
    }

    #[test]
    fn a_stack_head_offers_land_and_ship() {
        let target = change("aaaa", NodeKind::Mutable, &[]);
        let snapshot = repo(vec![target.clone()]);
        let menu = menu(
            Some(&snapshot),
            MenuTarget::Change {
                node: &target,
                compare_trunk: false,
                compare_base: false,
                land_bookmark: Some("feature".into()),
                shippable: true,
            },
        );
        assert_eq!(find(&menu, "change.land").unwrap().label, "Land feature…");
        assert_eq!(
            find(&menu, "change.ship").unwrap().action,
            Some(MenuAction::Intent(UiIntent::Ship {
                head: "aaaa".into()
            }))
        );
    }

    #[test]
    fn an_empty_change_offers_no_absorb_or_revert() {
        let mut target = change("aaaa", NodeKind::Mutable, &[]);
        target.is_empty = true;
        let snapshot = repo(vec![target.clone()]);
        let menu = menu(Some(&snapshot), change_target(&target));
        assert!(find(&menu, "change.absorb").is_none());
        assert!(find(&menu, "change.revert").is_none());
    }

    const EDITORS: [AppInfo; 2] = [
        AppInfo {
            id: "zed",
            label: "Zed",
        },
        AppInfo {
            id: "vscode",
            label: "VS Code",
        },
    ];

    fn with_editors(snapshot: &RepoSnapshot, target: MenuTarget) -> Vec<MenuSection> {
        build_menu(&MenuContext {
            snapshot: Some(snapshot),
            selection: "",
            target,
            editors: &EDITORS,
            can_undo: false,
        })
    }

    #[test]
    fn a_diff_line_opens_its_file_there_in_each_editor() {
        let snapshot = repo(vec![change("aaaa", NodeKind::WorkingCopy, &[])]);
        let file = lib_rs();
        let menu = with_editors(
            &snapshot,
            diff_target(&file, true, Some((Some(1), Some(1)))),
        );
        assert_eq!(
            find(&menu, "diff.openEditor").unwrap().action,
            Some(MenuAction::OpenInEditor {
                editor: "zed".into(),
                path: "/tmp/repo/src/lib.rs".into(),
                line: Some(1),
            })
        );
        let with: Vec<&str> = find(&menu, "diff.openWith").unwrap().children[0]
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(with, ["Zed", "VS Code"]);
        // Beyond the old menu: Finder sits with the editors.
        assert!(find(&menu, "diff.reveal").is_some());
    }

    #[test]
    fn a_removed_line_opens_at_its_old_number_and_a_removed_file_not_at_all() {
        let snapshot = repo(vec![change("aaaa", NodeKind::Mutable, &[])]);
        let file = lib_rs();
        let deleted = with_editors(&snapshot, diff_target(&file, true, Some((Some(5), None))));
        assert!(matches!(
            find(&deleted, "diff.openEditor").unwrap().action,
            Some(MenuAction::OpenInEditor { line: Some(5), .. })
        ));
        let mut removed = lib_rs();
        removed.status = FileStatus::Removed;
        let gone = with_editors(
            &snapshot,
            diff_target(&removed, true, Some((Some(1), Some(1)))),
        );
        assert!(find(&gone, "diff.openEditor").is_none());
        assert!(find(&gone, "diff.copyPath").is_some());
    }

    #[test]
    fn a_mutable_change_s_diff_offers_patches_a_move_and_a_discard() {
        let snapshot = repo(vec![change("aaaa", NodeKind::Mutable, &[])]);
        let file = lib_rs();
        let menu = menu(
            Some(&snapshot),
            diff_target(&file, true, Some((Some(1), Some(1)))),
        );
        let FileDiffContent::Text { hunks, .. } = &file.content else {
            unreachable!()
        };
        assert_eq!(
            find(&menu, "diff.copyHunk").unwrap().action,
            Some(MenuAction::CopyText(unified_patch(&file, Some(&hunks[0]))))
        );
        assert!(find(&menu, "diff.copyFilePatch").is_some());
        assert_eq!(
            find(&menu, "diff.moveFile").unwrap().action,
            Some(MenuAction::Intent(UiIntent::Split {
                into: true,
                pick: Some(Preselect {
                    commit_id: "caaaa".into(),
                    path: "src/lib.rs".into(),
                    part: Part::File
                })
            }))
        );
        let discard = find(&menu, "diff.restoreFile").unwrap();
        assert!(discard.danger);
        assert_eq!(
            discard.action,
            Some(MenuAction::RestoreFile {
                commit_id: "caaaa".into(),
                path: "src/lib.rs".into()
            })
        );
    }

    #[test]
    fn a_hunk_or_line_discard_is_offered_only_where_its_coordinates_hold() {
        use DiffLineKind::*;
        let snapshot = repo(vec![change("aaaa", NodeKind::Mutable, &[])]);
        let hunks = vec![
            DiffHunk {
                old_start: 1,
                new_start: 1,
                context: None,
                lines: vec![DiffLine::plain(Context, "a"), DiffLine::plain(Added, "b")],
            },
            DiffHunk {
                old_start: 10,
                new_start: 11,
                context: None,
                lines: vec![
                    DiffLine::plain(Context, "c"),
                    DiffLine::plain(Removed, "d"),
                    DiffLine::plain(Added, "e"),
                ],
            },
        ];
        let two = FileDiff {
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: hunks.clone(),
                truncated: false,
            },
            ..lib_rs()
        };
        // The second hunk's added row: that hunk's coordinates, which the
        // backend checks again before discarding, and the row itself.
        let menu = menu(
            Some(&snapshot),
            diff_target(&two, true, Some((None, Some(12)))),
        );
        let coords = SplitHunk {
            old_start: 10,
            new_start: 11,
            old_lines: 2,
            new_lines: 2,
            lines: None,
        };
        for (id, into, part) in [
            ("diff.splitLine", false, Part::Line(1, 2)),
            ("diff.moveHunk", true, Part::Hunk(1)),
        ] {
            assert_eq!(
                find(&menu, id).unwrap().action,
                Some(MenuAction::Intent(UiIntent::Split {
                    into,
                    pick: Some(Preselect {
                        commit_id: "caaaa".into(),
                        path: "src/lib.rs".into(),
                        part
                    })
                }))
            );
        }
        let discard = find(&menu, "diff.restoreHunk").unwrap();
        assert!(discard.danger);
        assert_eq!(
            discard.action,
            Some(MenuAction::RestoreHunk {
                commit_id: "caaaa".into(),
                path: "src/lib.rs".into(),
                hunk: coords.clone(),
            })
        );
        let one_line = find(&menu, "diff.restoreLine").unwrap();
        assert!(one_line.danger);
        assert_eq!(
            one_line.action,
            Some(MenuAction::RestoreHunk {
                commit_id: "caaaa".into(),
                path: "src/lib.rs".into(),
                hunk: SplitHunk {
                    lines: Some(vec![2]),
                    ..coords
                },
            })
        );
        // A hunk of one changed line has no line to pick apart from it; a
        // context row picks none, though its hunk is still offered.
        let first = self::menu(
            Some(&snapshot),
            diff_target(&two, true, Some((None, Some(2)))),
        );
        assert!(find(&first, "diff.restoreHunk").is_some());
        assert!(find(&first, "diff.restoreLine").is_none());
        let context = self::menu(
            Some(&snapshot),
            diff_target(&two, true, Some((Some(10), Some(11)))),
        );
        assert!(find(&context, "diff.restoreHunk").is_some());
        assert!(find(&context, "diff.restoreLine").is_none());
        // A single hunk can still offer an individual changed line.
        let single_replacement = FileDiff {
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: vec![hunks[1].clone()],
                truncated: false,
            },
            ..lib_rs()
        };
        let one_hunk = self::menu(
            Some(&snapshot),
            diff_target(&single_replacement, true, Some((None, Some(12)))),
        );
        assert_eq!(
            find(&one_hunk, "diff.restoreLine").unwrap().action,
            one_line.action
        );
        assert!(find(&one_hunk, "diff.restoreHunk").is_none());
        // A single changed line is already covered by Discard Changes to File.
        let single = lib_rs();
        let whole = self::menu(
            Some(&snapshot),
            diff_target(&single, true, Some((Some(1), Some(1)))),
        );
        assert!(find(&whole, "diff.restoreHunk").is_none());
        let truncated = FileDiff {
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks,
                truncated: true,
            },
            ..lib_rs()
        };
        let cut = self::menu(
            Some(&snapshot),
            diff_target(&truncated, true, Some((None, Some(12)))),
        );
        assert!(find(&cut, "diff.restoreHunk").is_none());
        let off_row = self::menu(Some(&snapshot), diff_target(&two, true, None));
        assert!(find(&off_row, "diff.restoreHunk").is_none());
    }

    #[test]
    fn an_immutable_change_s_diff_is_read_only_and_off_row_copies_no_hunk() {
        let snapshot = repo(vec![change("aaaa", NodeKind::Immutable, &[])]);
        let file = lib_rs();
        let menu = menu(Some(&snapshot), diff_target(&file, false, None));
        assert!(find(&menu, "diff.restoreFile").is_none());
        assert!(find(&menu, "diff.moveFile").is_none());
        assert!(find(&menu, "diff.copyHunk").is_none());
        assert!(find(&menu, "diff.copyFilePatch").is_some());
    }

    #[test]
    fn a_conflicted_file_offers_its_merge_tool() {
        let snapshot = repo(vec![change("aaaa", NodeKind::Mutable, &[])]);
        let file = FileDiff {
            has_conflict: true,
            ..lib_rs()
        };
        let menu = menu(
            Some(&snapshot),
            MenuTarget::Diff {
                file: &file,
                change_id: "aaaa",
                mutable: true,
                review: None,
                line: Some((Some(1), Some(1))),
                resolve_tool: Some("meld"),
            },
        );
        assert_eq!(
            find(&menu, "diff.resolve").unwrap().action,
            Some(MenuAction::ResolveConflict {
                change_id: "aaaa".into(),
                path: "src/lib.rs".into()
            })
        );
    }

    #[test]
    fn annotate_is_offered_on_line_shaped_files_the_change_still_has() {
        let snapshot = repo(vec![change("aaaa", NodeKind::Mutable, &[])]);
        let file = lib_rs();
        let on = |file: &FileDiff, mutable| {
            find(
                &menu(Some(&snapshot), diff_target(file, mutable, None)),
                "diff.annotate",
            )
            .map(|item| item.action.clone())
        };
        assert_eq!(
            on(&file, true),
            Some(Some(MenuAction::AnnotateFile {
                change_id: "aaaa".into(),
                path: "src/lib.rs".into()
            }))
        );
        // A reading verb: immutable changes have it too.
        assert!(on(&file, false).is_some());
        // Text whose diff ran past what renders still annotates.
        let omitted = FileDiff {
            content: FileDiffContent::Omitted,
            ..lib_rs()
        };
        assert!(on(&omitted, true).is_some());
        // Gone from the change's tree, or not made of lines.
        let removed = FileDiff {
            status: FileStatus::Removed,
            ..lib_rs()
        };
        assert!(on(&removed, true).is_none());
        let binary = FileDiff {
            content: FileDiffContent::Binary {
                old_size: Some(1),
                new_size: Some(2),
            },
            ..lib_rs()
        };
        assert!(on(&binary, true).is_none());
    }

    fn bookmark(edit: impl FnOnce(&mut BookmarkState)) -> BookmarkState {
        let mut bookmark = BookmarkState {
            name: "feature".into(),
            target: "aaaa".into(),
            remote: None,
            sync: jiji_core::snapshot::SyncState::LocalOnly,
            is_trunk: false,
            is_local: true,
            tracked: false,
            is_merged: false,
            target_description: String::new(),
            target_author: String::new(),
            target_timestamp: String::new(),
            remote_has_unmerged: false,
        };
        edit(&mut bookmark);
        bookmark
    }

    fn pull(checks: ChecksRollup) -> PrSummary {
        PrSummary {
            number: 7,
            title: "a change".into(),
            url: "https://github.com/o/r/pull/7".into(),
            state: PrState::Open,
            is_draft: false,
            head_branch: "feature".into(),
            head_commit: "abc".into(),
            head_owner: Some("o".into()),
            base_branch: "main".into(),
            body: None,
            review: ReviewDecision::None,
            checks,
            merge_commit: None,
            stack: None,
            author: None,
        }
    }

    fn bookmark_menu_of(
        bookmark: &BookmarkState,
        pr: Option<&PrSummary>,
        remotes: bool,
    ) -> Vec<MenuSection> {
        menu(
            None,
            MenuTarget::Bookmark {
                bookmark,
                pr,
                has_remotes: remotes,
            },
        )
    }

    #[test]
    fn hosted_menu_targets_the_detected_project_and_hides_unsupported_writes() {
        let mut snapshot = snapshot();
        snapshot.trunk_bookmark = "stable".into();
        snapshot.git_remotes = vec![jiji_core::snapshot::GitRemote {
            name: "origin".into(),
            url: "git@gitlab.com:org/sub/repo.git".into(),
            push_url: None,
        }];
        let local = bookmark(|b| b.name = "fix/me".into());
        let items = menu(
            Some(&snapshot),
            MenuTarget::Bookmark {
                bookmark: &local,
                pr: None,
                has_remotes: true,
            },
        );
        assert!(find(&items, "bookmark.publish").is_some());
        assert!(
            matches!(&find(&items, "bookmark.compose").unwrap().action, Some(MenuAction::OpenUrl(url))
            if url.starts_with("https://gitlab.com/org/sub/repo/-/merge_requests/new?") && url.contains("fix%2Fme") && url.ends_with("stable"))
        );
        let mut pr = pull(ChecksRollup::Failing);
        assert!(can_rerun(&pr));
        pr.url = "https://gitlab.com/org/sub/repo/-/merge_requests/7".into();
        assert!(!can_rerun(&pr));
    }

    #[test]
    fn a_local_bookmark_pushes_is_managed_copied_and_deleted() {
        let local = bookmark(|_| {});
        assert_eq!(
            sections(&bookmark_menu_of(&local, None, true)),
            [
                vec!["bookmark.push", "bookmark.manage"],
                vec!["bookmark.copyName"],
                vec!["bookmark.delete"]
            ]
        );
    }

    #[test]
    fn a_remote_bookmark_tracks_instead_and_trunk_never_deletes() {
        let remote = bookmark(|b| {
            b.is_local = false;
            b.remote = Some("origin".into());
        });
        let menu = bookmark_menu_of(&remote, None, true);
        assert!(find(&menu, "bookmark.track").is_some());
        assert!(find(&menu, "bookmark.push").is_none());
        assert!(find(&menu, "bookmark.delete").is_none());
        let trunk = bookmark(|b| b.is_trunk = true);
        let menu = bookmark_menu_of(&trunk, None, false);
        assert!(find(&menu, "bookmark.delete").is_none());
        assert!(find(&menu, "bookmark.push").is_none());
    }

    #[test]
    fn a_bookmark_with_a_pull_request_leads_with_it() {
        let pr = pull(ChecksRollup::Passing);
        let local = bookmark(|_| {});
        assert_eq!(
            sections(&bookmark_menu_of(&local, Some(&pr), true))[0],
            ["bookmark.openPr", "bookmark.copyPrUrl"]
        );
    }

    #[test]
    fn a_pr_badge_opens_and_copies_and_reruns_or_fetches_where_that_applies() {
        let failing = pull(ChecksRollup::Failing);
        let menu = menu(
            None,
            MenuTarget::Pr {
                pr: &failing,
                remote: Some("origin"),
                review_bookmark_taken: false,
            },
        );
        assert_eq!(
            sections(&menu),
            [
                vec!["pr.feedback", "pr.open", "pr.copyUrl", "pr.copyNumber"],
                vec!["pr.rerunCi", "pr.fetch"]
            ]
        );
        assert_eq!(
            find(&menu, "pr.fetch").unwrap().action,
            Some(MenuAction::FetchPr {
                remote: "origin".into(),
                number: 7,
                bookmark: "pr/7".into()
            })
        );
        let passing = pull(ChecksRollup::Passing);
        let quiet = self::menu(
            None,
            MenuTarget::Pr {
                pr: &passing,
                remote: None,
                review_bookmark_taken: false,
            },
        );
        assert!(find(&quiet, "pr.rerunCi").is_none());
        assert!(find(&quiet, "pr.fetch").is_none());
    }

    #[test]
    fn a_past_operation_restores_or_backs_out_and_the_current_one_undoes() {
        let past = menu(
            None,
            MenuTarget::Operation {
                op_id: "op1",
                is_current: false,
            },
        );
        assert_eq!(
            sections(&past),
            [vec!["op.restore", "op.revert"], vec!["op.copyId"]]
        );
        let current = menu(
            None,
            MenuTarget::Operation {
                op_id: "op2",
                is_current: true,
            },
        );
        assert!(find(&current, "op.restore").is_none());
        assert_eq!(
            find(&current, "op.revert").unwrap().label,
            "Undo This Operation"
        );
    }

    #[test]
    fn a_conflict_row_resolves_and_opens_only_the_working_copy_s_file() {
        let snapshot = repo(vec![]);
        let conflict = |change_id, wc, tool| {
            build_menu(&MenuContext {
                snapshot: Some(&snapshot),
                selection: "",
                target: MenuTarget::Conflict {
                    change_id: Some(change_id),
                    path: "src/x.rs",
                    is_working_copy: wc,
                    resolve_tool: tool,
                },
                editors: &EDITORS[..1],
                can_undo: false,
            })
        };
        let here = conflict("aaaa", true, Some("meld"));
        assert!(find(&here, "conflict.resolve").is_some());
        assert!(matches!(
            &find(&here, "conflict.openEditor").unwrap().action,
            Some(MenuAction::OpenInEditor { path, .. }) if path == "/tmp/repo/src/x.rs"
        ));
        let elsewhere = conflict("bbbb", false, None);
        assert!(find(&elsewhere, "conflict.openEditor").is_none());
        assert!(find(&elsewhere, "conflict.resolve").is_none());
        assert!(find(&elsewhere, "conflict.copyPath").is_some());
    }

    #[test]
    fn the_breadcrumb_undoes_and_leads_to_the_timeline() {
        let menu = build_menu(&MenuContext {
            snapshot: None,
            selection: "",
            target: MenuTarget::Breadcrumb,
            editors: &[],
            can_undo: true,
        });
        assert_eq!(sections(&menu), [vec!["breadcrumb.undo", "breadcrumb.ops"]]);
    }

    #[test]
    fn before_a_repo_is_open_the_surface_offers_opening_one() {
        let menu = menu(None, MenuTarget::Surface);
        assert_eq!(sections(&menu), [vec!["app.palette", "app.openRepo"]]);
    }

    #[test]
    fn selected_text_leads_any_menu_but_a_field_s_with_copy() {
        let snapshot = repo(vec![]);
        let menu = build_menu(&MenuContext {
            snapshot: Some(&snapshot),
            selection: "some diff text",
            target: MenuTarget::Surface,
            editors: &[],
            can_undo: false,
        });
        assert_eq!(sections(&menu)[0], ["copy.selection"]);
        assert_eq!(
            find(&menu, "copy.selection").unwrap().action,
            Some(MenuAction::CopyText("some diff text".into()))
        );
    }

    fn hunks_at_1_and_10() -> Vec<DiffHunk> {
        use DiffLineKind::*;
        vec![
            DiffHunk {
                old_start: 1,
                new_start: 1,
                context: None,
                lines: vec![DiffLine::plain(Context, "x"), DiffLine::plain(Added, "x")],
            },
            DiffHunk {
                old_start: 10,
                new_start: 11,
                context: None,
                lines: vec![DiffLine::plain(Removed, "x"), DiffLine::plain(Context, "x")],
            },
        ]
    }

    #[test]
    fn a_line_finds_the_hunk_covering_it_on_either_side_or_none() {
        let hunks = hunks_at_1_and_10();
        assert_eq!(hunk_at(&hunks, (None, Some(2))), Some((0, &hunks[0])));
        assert_eq!(hunk_at(&hunks, (Some(10), None)), Some((1, &hunks[1])));
        assert_eq!(hunk_at(&hunks, (Some(5), Some(5))), None);
    }

    #[test]
    fn a_changed_row_resolves_to_its_index_and_a_context_row_to_none() {
        use DiffLineKind::*;
        // Old 10, new 12: context, removed 10 and 11, added 13, context.
        let hunk = DiffHunk {
            old_start: 10,
            new_start: 12,
            context: None,
            lines: vec![
                DiffLine::plain(Context, "x"),
                DiffLine::plain(Removed, "x"),
                DiffLine::plain(Removed, "x"),
                DiffLine::plain(Added, "x"),
                DiffLine::plain(Context, "x"),
            ],
        };
        assert_eq!(line_index_at(&hunk, (Some(11), None)), Some(1));
        assert_eq!(line_index_at(&hunk, (Some(12), None)), Some(2));
        assert_eq!(line_index_at(&hunk, (None, Some(13))), Some(3));
        assert_eq!(line_index_at(&hunk, (Some(10), Some(12))), None);
        assert_eq!(line_index_at(&hunk, (None, Some(99))), None);
    }

    fn keep_before_after() -> FileDiff {
        use DiffLineKind::*;
        FileDiff {
            path: "src/a.ts".into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: vec![
                    DiffHunk {
                        old_start: 3,
                        new_start: 3,
                        context: None,
                        lines: vec![
                            DiffLine::plain(Context, "keep"),
                            DiffLine::plain(Removed, "before"),
                            DiffLine::plain(Added, "after"),
                        ],
                    },
                    DiffHunk {
                        old_start: 10,
                        new_start: 10,
                        context: None,
                        lines: vec![DiffLine::plain(Added, "tail")],
                    },
                ],
                truncated: false,
            },
        }
    }

    #[test]
    fn a_patch_carries_git_s_headers_and_prefixes() {
        let mut file = keep_before_after();
        let FileDiffContent::Text { hunks, .. } = &mut file.content else {
            unreachable!()
        };
        hunks.truncate(1);
        assert_eq!(
            unified_patch(&file, None),
            "--- a/src/a.ts\n+++ b/src/a.ts\n@@ -3,2 +3,2 @@\n keep\n-before\n+after\n"
        );
    }

    #[test]
    fn a_patch_of_one_hunk_and_of_added_or_removed_files() {
        let file = keep_before_after();
        let FileDiffContent::Text { hunks, .. } = &file.content else {
            unreachable!()
        };
        assert!(unified_patch(&file, Some(&hunks[1])).contains("@@ -10,0 +10,1 @@"));
        let added = FileDiff {
            status: FileStatus::Added,
            ..keep_before_after()
        };
        assert!(unified_patch(&added, None).contains("--- /dev/null"));
        let removed = FileDiff {
            status: FileStatus::Removed,
            ..keep_before_after()
        };
        assert!(unified_patch(&removed, None).contains("+++ /dev/null"));
    }

    #[test]
    fn a_rename_s_patch_names_its_source_and_non_text_has_none() {
        let renamed = FileDiff {
            renamed_from: Some("src/old.ts".into()),
            ..keep_before_after()
        };
        assert!(unified_patch(&renamed, None).contains("--- a/src/old.ts"));
        let binary = FileDiff {
            content: FileDiffContent::Binary {
                old_size: Some(100),
                new_size: Some(200),
            },
            ..keep_before_after()
        };
        assert_eq!(unified_patch(&binary, None), "");
    }

    #[test]
    fn a_review_bookmark_is_pr_n_unless_a_local_one_has_the_name() {
        assert_eq!(review_bookmark(213), "pr/213");
        let bookmarks = [
            bookmark(|b| b.name = "pr/213".into()),
            bookmark(|b| {
                b.name = "remote-only".into();
                b.is_local = false;
            }),
        ];
        assert!(bookmark_taken("pr/213", &bookmarks));
        assert!(bookmark_taken(" pr/213 ", &bookmarks));
        // A remote-only entry leaves the name free locally.
        assert!(!bookmark_taken("remote-only", &bookmarks));
        assert!(!bookmark_taken("pr/7", &bookmarks));
        assert!(!bookmark_taken("pr/7", &[]));
    }
}
