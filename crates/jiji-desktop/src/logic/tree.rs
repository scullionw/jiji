//! Shaping for the diff pane's file tree: paths become a directory tree,
//! runs of single-child directories compact into one row, and the tree
//! flattens against a set of collapsed paths.

use std::collections::{BTreeMap, HashSet};

use jiji_core::snapshot::FileStatus;

use super::text::file_title;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRow {
    /// Full repo-relative prefix, no trailing slash — unique among rows
    /// and the collapse key.
    pub path: String,
    /// What the row shows: one segment, or a compacted run like
    /// "src/lib/components" when every level between holds nothing else.
    pub label: String,
    pub depth: usize,
    /// Aggregates over every file underneath, for the collapsed summary.
    pub file_count: usize,
    pub added: u32,
    pub removed: u32,
    pub has_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    /// Where a rename or a copy came from.
    pub renamed_from: Option<String>,
    pub name: String,
    pub depth: usize,
    /// Position in the diff's file order — the scroll target.
    pub index: usize,
    pub status: FileStatus,
    pub has_conflict: bool,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRow {
    Dir(DirRow),
    File(FileRow),
}

impl TreeRow {
    pub fn depth(&self) -> usize {
        match self {
            TreeRow::Dir(dir) => dir.depth,
            TreeRow::File(file) => file.depth,
        }
    }

    /// The row's key: a directory's prefix or a file's path.
    pub fn path(&self) -> &str {
        match self {
            TreeRow::Dir(dir) => &dir.path,
            TreeRow::File(file) => &file.path,
        }
    }
}

impl FileRow {
    /// What the row says on hover: its whole path — a rename's both — and
    /// the counts its diffstat stands for.
    pub fn title(&self) -> String {
        let title = file_title(&self.path, self.renamed_from.as_deref());
        if self.added + self.removed == 0 {
            return title;
        }
        format!("{title} · +{} −{}", self.added, self.removed)
    }
}

/// One file as the tree needs it.
#[derive(Clone, Copy)]
pub struct TreeFile<'a> {
    pub path: &'a str,
    pub renamed_from: Option<&'a str>,
    pub status: FileStatus,
    pub has_conflict: bool,
    pub added: u32,
    pub removed: u32,
}

#[derive(Default)]
struct DirNode<'a> {
    path: &'a str,
    dirs: BTreeMap<&'a str, DirNode<'a>>,
    files: Vec<FileRow>,
}

/// Every row of the tree, depth-first, fully expanded. Directories come
/// before files at each level, both alphabetical — the file-browser
/// convention, which may differ from the diff's own file order; `index`
/// keeps each file pointed at its section regardless.
pub fn indexed_tree<'a>(files: impl Iterator<Item = (usize, TreeFile<'a>)>) -> Vec<TreeRow> {
    let mut root = DirNode::default();
    let mut rows = Vec::with_capacity(files.size_hint().0);
    for (index, file) in files {
        let mut segments = file.path.split('/');
        let name = segments.next_back().unwrap_or_default();
        let mut node = &mut root;
        let mut prefix = 0;
        for segment in segments {
            prefix += segment.len();
            let path = &file.path[..prefix];
            prefix += 1;
            node = node.dirs.entry(segment).or_insert_with(|| DirNode {
                path,
                ..DirNode::default()
            });
        }
        node.files.push(FileRow {
            path: file.path.to_owned(),
            renamed_from: file.renamed_from.map(str::to_owned),
            name: name.to_owned(),
            depth: 0,
            index,
            status: file.status,
            has_conflict: file.has_conflict,
            added: file.added,
            removed: file.removed,
        });
    }
    walk(root, 0, &mut rows);
    rows
}

/// (file count, added, removed, has conflict) of everything under `node`.
fn walk(mut node: DirNode, depth: usize, out: &mut Vec<TreeRow>) -> (usize, u32, u32, bool) {
    let mut total = (0, 0, 0, false);
    for (label, mut dir) in node.dirs {
        // Compact pass-through levels: a chain of directories with a
        // single child each renders as one row, so depth is spent on real
        // branching.
        let start = dir.path.len() - label.len();
        while dir.dirs.len() == 1 && dir.files.is_empty() {
            dir = dir.dirs.pop_first().unwrap().1;
        }
        let at = out.len();
        out.push(TreeRow::Dir(DirRow {
            path: dir.path.to_owned(),
            label: dir.path[start..].to_owned(),
            depth,
            file_count: 0,
            added: 0,
            removed: 0,
            has_conflict: false,
        }));
        let sub = walk(dir, depth + 1, out);
        if let TreeRow::Dir(row) = &mut out[at] {
            row.file_count = sub.0;
            row.added = sub.1;
            row.removed = sub.2;
            row.has_conflict = sub.3;
        }
        total = (
            total.0 + sub.0,
            total.1 + sub.1,
            total.2 + sub.2,
            total.3 || sub.3,
        );
    }
    // Most filenames are ASCII. Compare those without allocating two
    // lowercase strings per comparison. Preserve Unicode ordering otherwise.
    node.files.sort_by(|a, b| {
        let order = if a.name.is_ascii() && b.name.is_ascii() {
            let lower = |c: u8| c.to_ascii_lowercase();
            a.name.bytes().map(lower).cmp(b.name.bytes().map(lower))
        } else {
            a.name.to_lowercase().cmp(&b.name.to_lowercase())
        };
        order.then_with(|| a.name.cmp(&b.name))
    });
    for mut file in node.files {
        total = (
            total.0 + 1,
            total.1 + file.added,
            total.2 + file.removed,
            total.3 || file.has_conflict,
        );
        file.depth = depth;
        out.push(TreeRow::File(file));
    }
    total
}

/// The rows on screen: a collapsed directory keeps its own row and drops
/// everything underneath.
pub fn visible_tree_rows<'a>(rows: &'a [TreeRow], collapsed: &HashSet<String>) -> Vec<&'a TreeRow> {
    visible_tree_indices(rows, collapsed)
        .map(|ix| &rows[ix])
        .collect()
}

/// Indices keep the windowed list tied to the same snapshot used to measure it.
pub fn visible_tree_indices<'a>(
    rows: &'a [TreeRow],
    collapsed: &'a HashSet<String>,
) -> impl Iterator<Item = usize> + 'a {
    // Depth of the shallowest collapsed row whose subtree we are inside;
    // rows at or below it are hidden until the walk surfaces again.
    let mut hide_below = usize::MAX;
    rows.iter().enumerate().filter_map(move |(ix, row)| {
        if row.depth() >= hide_below {
            return None;
        }
        hide_below = match row {
            TreeRow::Dir(dir) if collapsed.contains(&dir.path) => dir.depth + 1,
            _ => usize::MAX,
        };
        Some(ix)
    })
}

/// Which row highlights for the file the diff is scrolled to: the file
/// itself, or — when an ancestor is collapsed — the shallowest collapsed
/// ancestor, which is the row standing in for it on screen.
pub fn active_row_key<'a>(
    rows: &'a [TreeRow],
    collapsed: &HashSet<String>,
    path: &'a str,
) -> &'a str {
    if collapsed.is_empty() {
        return path;
    }
    for row in rows {
        if let TreeRow::Dir(dir) = row {
            if collapsed.contains(&dir.path)
                && path.starts_with(dir.path.as_str())
                && path.as_bytes().get(dir.path.len()) == Some(&b'/')
            {
                return &dir.path;
            }
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_tree_rows(files: &[TreeFile]) -> Vec<TreeRow> {
        indexed_tree(files.iter().copied().enumerate())
    }

    fn file(path: &str, added: u32) -> TreeFile<'_> {
        TreeFile {
            path,
            renamed_from: None,
            status: FileStatus::Modified,
            has_conflict: false,
            added,
            removed: 0,
        }
    }

    fn labels(rows: &[&TreeRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                TreeRow::Dir(dir) => format!("{}{}/", "  ".repeat(dir.depth), dir.label),
                TreeRow::File(file) => format!("{}{}", "  ".repeat(file.depth), file.name),
            })
            .collect()
    }

    #[test]
    fn single_child_directories_compact_and_dirs_sort_before_files() {
        let files = [
            file("README.md", 1),
            file("src/lib/components/diff/find.ts", 2),
            file("src/lib/components/diff/tree.ts", 3),
            file("src/lib/api.ts", 4),
        ];
        let rows = build_tree_rows(&files);
        let all: Vec<&TreeRow> = rows.iter().collect();
        assert_eq!(
            labels(&all),
            [
                "src/lib/",
                "  components/diff/",
                "    find.ts",
                "    tree.ts",
                "  api.ts",
                "README.md",
            ]
        );
        let TreeRow::Dir(top) = &rows[0] else {
            panic!("dir row");
        };
        assert_eq!((top.file_count, top.added), (3, 9));
        // Files keep pointing at their section in the diff's own order.
        let TreeRow::File(api) = &rows[4] else {
            panic!("file row");
        };
        assert_eq!(api.index, 3);
    }

    #[test]
    fn a_renamed_file_names_where_it_came_from_on_hover() {
        let files = [
            TreeFile {
                path: "src/diff/measure.ts",
                renamed_from: Some("src/diff/rowHeight.ts"),
                status: FileStatus::Renamed,
                has_conflict: false,
                added: 1,
                removed: 2,
            },
            file("src/diff/plain.ts", 0),
        ];
        let rows = build_tree_rows(&files);
        let titles: Vec<String> = rows
            .iter()
            .filter_map(|row| match row {
                TreeRow::File(file) => Some(file.title()),
                TreeRow::Dir(_) => None,
            })
            .collect();
        assert_eq!(
            titles,
            [
                "src/diff/rowHeight.ts → src/diff/measure.ts · +1 −2",
                "src/diff/plain.ts"
            ]
        );
    }

    #[test]
    fn collapsing_hides_a_subtree_and_stands_in_for_its_files() {
        let files = [file("a/b/x.rs", 1), file("a/y.rs", 1), file("z.rs", 1)];
        let rows = build_tree_rows(&files);
        let collapsed = HashSet::from(["a".to_owned()]);
        let visible = visible_tree_rows(&rows, &collapsed);
        assert_eq!(labels(&visible), ["a/", "z.rs"]);
        assert_eq!(active_row_key(&rows, &collapsed, "a/b/x.rs"), "a");
        assert_eq!(active_row_key(&rows, &collapsed, "z.rs"), "z.rs");
        // A sibling whose name merely starts with the collapsed prefix is
        // not inside it.
        assert_eq!(active_row_key(&rows, &collapsed, "ab.rs"), "ab.rs");
    }

    // ── Ported from the Tauri app's tree.test.ts ──

    fn shape_of(rows: &[TreeRow]) -> Vec<String> {
        labels(&rows.iter().collect::<Vec<_>>())
    }

    fn tree(paths: &[&str]) -> Vec<TreeRow> {
        let files: Vec<TreeFile> = paths.iter().map(|path| file(path, 0)).collect();
        build_tree_rows(&files)
    }

    #[test]
    fn files_nest_under_their_folders_folders_first_both_sorted() {
        assert_eq!(
            shape_of(&tree(&[
                "zebra.md",
                "src/main.rs",
                "src/lib.rs",
                "alpha.md"
            ])),
            ["src/", "  lib.rs", "  main.rs", "alpha.md", "zebra.md"]
        );
    }

    #[test]
    fn each_file_keeps_its_place_in_the_diff_s_order() {
        let rows = tree(&["b.ts", "a.ts"]);
        let order: Vec<(&str, usize)> = rows
            .iter()
            .filter_map(|row| match row {
                TreeRow::File(file) => Some((file.name.as_str(), file.index)),
                TreeRow::Dir(_) => None,
            })
            .collect();
        assert_eq!(order, [("a.ts", 1), ("b.ts", 0)]);
    }

    #[test]
    fn a_chain_of_lone_folders_is_one_row() {
        let rows = tree(&[
            "src/lib/components/Button.svelte",
            "src/lib/components/Icon.svelte",
        ]);
        assert_eq!(
            shape_of(&rows),
            ["src/lib/components/", "  Button.svelte", "  Icon.svelte"]
        );
        let TreeRow::Dir(top) = &rows[0] else {
            panic!("a folder row");
        };
        assert_eq!((top.path.as_str(), top.depth), ("src/lib/components", 0));
    }

    #[test]
    fn compaction_stops_where_the_tree_branches_or_holds_a_file() {
        assert_eq!(
            shape_of(&tree(&[
                "src/app/one.ts",
                "src/util/two.ts",
                "pkg/mod.rs",
                "pkg/deep/three.rs",
            ])),
            [
                "pkg/",
                "  deep/",
                "    three.rs",
                "  mod.rs",
                "src/",
                "  app/",
                "    one.ts",
                "  util/",
                "    two.ts",
            ]
        );
    }

    #[test]
    fn a_folder_row_sums_what_is_under_it() {
        let rows = build_tree_rows(&[
            TreeFile {
                removed: 1,
                ..file("src/a.ts", 3)
            },
            TreeFile {
                has_conflict: true,
                ..file("src/deep/b.ts", 2)
            },
            file("root.md", 1),
        ]);
        let src = rows
            .iter()
            .find_map(|row| match row {
                TreeRow::Dir(dir) if dir.path == "src" => Some(dir),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (src.file_count, src.added, src.removed, src.has_conflict),
            (2, 5, 1, true)
        );
    }

    /// `a/` holding `b/two.ts` and `one.ts`, `c/three.ts`, and `root.md`.
    fn nested() -> Vec<TreeRow> {
        tree(&["a/one.ts", "a/b/two.ts", "c/three.ts", "root.md"])
    }

    fn visible(rows: &[TreeRow], collapsed: &[&str]) -> Vec<String> {
        let collapsed: HashSet<String> = collapsed.iter().map(|path| (*path).to_owned()).collect();
        labels(&visible_tree_rows(rows, &collapsed))
    }

    #[test]
    fn folding_a_folder_hides_what_is_under_it_and_nothing_else() {
        let rows = nested();
        assert_eq!(visible(&rows, &[]), shape_of(&rows));
        assert_eq!(
            visible(&rows, &["a"]),
            ["a/", "c/", "  three.ts", "root.md"]
        );
        // A folded folder inside a folded one stays hidden with it.
        assert_eq!(
            visible(&rows, &["a", "a/b"]),
            ["a/", "c/", "  three.ts", "root.md"]
        );
        // Folding a nested folder keeps its siblings.
        assert_eq!(
            visible(&rows, &["a/b"]),
            ["a/", "  b/", "  one.ts", "c/", "  three.ts", "root.md"]
        );
    }

    #[test]
    fn the_row_standing_for_the_file_read_is_it_or_its_folded_folder() {
        let rows = tree(&["a/b/two.ts", "root.md"]);
        let none = HashSet::new();
        let folded = HashSet::from(["a/b".to_owned()]);
        assert_eq!(active_row_key(&rows, &none, "a/b/two.ts"), "a/b/two.ts");
        // "a/b" is one compacted row, known by its whole path.
        assert_eq!(active_row_key(&rows, &folded, "a/b/two.ts"), "a/b");
        assert_eq!(active_row_key(&rows, &folded, "root.md"), "root.md");
    }
}
