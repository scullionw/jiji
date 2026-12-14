//! Blocking editor handoffs. The caller owns these paths. Read both snapshots
//! before showing the window and verify them again before publishing an edit.
//! No repository discovery, user settings, or working-copy snapshotting here.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use jj_lib::diff_presentation::FileContent;
use jj_lib::files::{merge_hunks, FileMergeHunkLevel, MergeOptions, MergeResult};
use jj_lib::merge::SameChange;

use super::*;

const MAX_BYTES: usize = 256 << 20;
const MAX_FILES: usize = 50_000;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    data: Vec<u8>,
    mode: &'static str,
}

impl Entry {
    fn read(path: &Path, remaining: &mut usize) -> io::Result<Self> {
        let meta = path.symlink_metadata()?;
        let (data, mode) = if meta.is_symlink() {
            let target = fs::read_link(path)?;
            let target = target
                .to_str()
                .ok_or_else(|| invalid("Unsupported symlink target"))?;
            (target.as_bytes().to_vec(), "120000")
        } else if meta.is_file() {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            let mut data = Vec::new();
            fs::File::open(path)?
                .take(*remaining as u64 + 1)
                .read_to_end(&mut data)?;
            (data, if executable { "100755" } else { "100644" })
        } else {
            return Err(invalid(format!("Unsupported input {}", path.display())));
        };
        *remaining = remaining
            .checked_sub(data.len())
            .ok_or_else(|| invalid("Tool inputs exceed 256 MiB"))?;
        Ok(Self { data, mode })
    }

    fn text(&self) -> bool {
        self.mode != "120000" && !self.data.contains(&0) && std::str::from_utf8(&self.data).is_ok()
    }

    fn write_new(&self, path: &Path) -> io::Result<()> {
        if self.mode == "120000" {
            #[cfg(unix)]
            return std::os::unix::fs::symlink(
                std::str::from_utf8(&self.data).map_err(io::Error::other)?,
                path,
            );
            #[cfg(not(unix))]
            return Err(invalid("This platform cannot restore a symlink"));
        }
        let mut file = fs::File::create_new(path)?;
        file.write_all(&self.data)?;
        #[cfg(unix)]
        if self.mode == "100755" {
            use std::os::unix::fs::PermissionsExt;
            let mode = file.metadata()?.permissions().mode();
            file.set_permissions(fs::Permissions::from_mode(mode | ((mode & 0o444) >> 2)))?;
        }
        file.flush()
    }
}

fn part(entry: Option<&Entry>) -> GitDiffPart {
    GitDiffPart {
        mode: entry.map(|e| e.mode),
        hash: String::new(),
        content: FileContent {
            is_binary: entry.is_some_and(|e| !e.text()),
            contents: entry.map(|e| e.data.as_slice()).unwrap_or_default().into(),
        },
    }
}

fn file(
    path: &str,
    a: Option<&Entry>,
    b: Option<&Entry>,
    budget: &mut DiffBudget,
) -> io::Result<FileDiff> {
    let repo_path = RepoPath::from_internal_string(path).map_err(io::Error::other)?;
    // Keep a per-file limit. The total bounds the standalone tool's document,
    // which must fit in memory along with both original trees.
    let content = diff_parts(
        repo_path,
        None,
        part(a),
        part(b),
        LineCompareMode::Exact,
        budget,
        None,
    )
    .map_err(io::Error::other)?;
    Ok(FileDiff {
        path: path.to_owned(),
        status: if a.is_none() {
            FileStatus::Added
        } else if b.is_none() {
            FileStatus::Removed
        } else {
            FileStatus::Modified
        },
        renamed_from: None,
        has_conflict: false,
        content,
    })
}

type Tree = BTreeMap<String, Entry>;

fn tree(root: &Path, remaining: &mut usize) -> io::Result<Tree> {
    let mut pending = vec![String::new()];
    let mut tree = Tree::new();
    let mut visited = 0;
    while let Some(prefix) = pending.pop() {
        let folder = root.join(prefix.trim_end_matches('/'));
        if !folder.symlink_metadata()?.is_dir() {
            return Err(invalid("Expected a directory, not a symlink"));
        }
        for item in fs::read_dir(&folder)? {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| invalid("Expected UTF-8 file names"))?;
            if [".git", ".jj"].iter().any(|p| name.eq_ignore_ascii_case(p)) {
                return Err(invalid("Expected tool inputs, found repository metadata"));
            }
            visited += 1;
            if visited > MAX_FILES {
                return Err(invalid("Tool input exceeds 50,000 entries per side"));
            }
            let path = format!("{prefix}{name}");
            if item.file_type()?.is_dir() {
                pending.push(format!("{path}/"));
            } else {
                tree.insert(path, Entry::read(&item.path(), remaining)?);
            }
        }
    }
    Ok(tree)
}

fn read_trees(left: &Path, right: &Path) -> io::Result<(Tree, Tree)> {
    let mut remaining = MAX_BYTES;
    Ok((tree(left, &mut remaining)?, tree(right, &mut remaining)?))
}

/// The exact temporary trees passed by jj. Split never treats arbitrary
/// user-supplied selections as paths to write.
pub struct DirectoryDiff {
    roots: [PathBuf; 2],
    before: Tree,
    after: Tree,
    diff: Arc<ChangeDiff>,
    editable: bool,
}

impl DirectoryDiff {
    pub fn diff(&self) -> &Arc<ChangeDiff> {
        &self.diff
    }

    pub fn open(left: &Path, right: &Path, editable: bool) -> io::Result<Self> {
        // In single-file difftool mode Git names an absent side with
        // the null device. Do not open it or report an empty modification.
        let absent = |path: &Path| {
            path == Path::new("/dev/null")
                || (cfg!(windows) && path.as_os_str().eq_ignore_ascii_case("NUL"))
        };
        let directory =
            |p: &Path| -> io::Result<bool> { Ok(!absent(p) && p.symlink_metadata()?.is_dir()) };
        let dirs = directory(left)? && directory(right)?;
        if editable && !dirs {
            return Err(invalid("Split needs two temporary directories"));
        }
        let mut roots = [left.to_owned(), right.to_owned()];
        let (before, after) = if dirs {
            roots = [left.canonicalize()?, right.canonicalize()?];
            if roots[0].starts_with(&roots[1]) || roots[1].starts_with(&roots[0]) {
                return Err(invalid("Expected disjoint temporary directories"));
            }
            read_trees(&roots[0], &roots[1])?
        } else {
            if absent(left) && absent(right) {
                return Err(invalid("A comparison needs at least one file"));
            }
            let name = if absent(right) { left } else { right }
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| invalid("Invalid file name"))?;
            let mut remaining = MAX_BYTES;
            let mut read = |path: &Path| -> io::Result<Tree> {
                if absent(path) {
                    return Ok(Tree::new());
                }
                Ok(Tree::from([(
                    name.to_owned(),
                    Entry::read(path, &mut remaining)?,
                )]))
            };
            (read(left)?, read(right)?)
        };
        let mut budget = DiffBudget::new(false);
        budget.lines = 100_000;
        let mut files = Vec::new();
        for path in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            if before.get(path) == after.get(path)
                || (editable && path == "JJ-INSTRUCTIONS" && !before.contains_key(path))
            {
                continue;
            }
            files.push(file(path, before.get(path), after.get(path), &mut budget)?);
        }
        let diff = Arc::new(ChangeDiff {
            id: "tool".into(),
            from: None,
            files,
            truncated: false,
        });
        Ok(Self {
            roots,
            before,
            after,
            diff,
            editable,
        })
    }

    pub fn accept(&self, selected: &[SplitSelection]) -> io::Result<()> {
        if !self.editable || selected.is_empty() {
            return Err(invalid("Choose at least one change to split"));
        }
        let mut selections: BTreeMap<_, _> = selected.iter().map(|s| (&s.path, &s.hunks)).collect();
        if selections.len() != selected.len() {
            return Err(invalid("Duplicate split selection"));
        }
        let mut updates = Vec::new();
        for f in &self.diff.files {
            let left = self.before.get(&f.path);
            let right = self.after.get(&f.path);
            let value = match selections.remove(&f.path) {
                Some(None) => continue,
                None => left.cloned(),
                Some(Some(hunks)) => {
                    if hunks.is_empty() || left.into_iter().chain(right).any(|e| !e.text()) {
                        return Err(invalid("Invalid partial selection"));
                    }
                    let splice = hunks::splice_hunks(
                        left.map_or(&[], |e| e.data.as_slice()),
                        right.map_or(&[], |e| e.data.as_slice()),
                        hunks,
                        &f.path,
                        true,
                    )
                    .map_err(io::Error::other)?;
                    if splice.all {
                        continue;
                    }
                    Some(Entry {
                        data: splice.content,
                        mode: left.or(right).unwrap().mode,
                    })
                }
            };
            updates.push((f.path.as_str(), value));
        }
        if !selections.is_empty() || updates.is_empty() {
            return Err(invalid("Select changes to keep on each side of the split"));
        }
        let [left, right] = &self.roots;
        let stage = tempfile::Builder::new().prefix(".jiji-split-").tempdir_in(
            right
                .parent()
                .ok_or_else(|| invalid("Cannot split the filesystem root"))?,
        )?;
        for (i, (_, value)) in updates.iter().enumerate() {
            if let Some(value) = value {
                value.write_new(&stage.path().join(format!("new-{i}")))?;
            }
        }
        let (old, new) = read_trees(left, right)?;
        if old != self.before || new != self.after {
            return Err(invalid("Split inputs changed while the window was open"));
        }
        // Refuse file↔directory substitutions including symlink ancestors.
        // Never create a path through a link from either input.
        for (name, _) in &updates {
            let path = right.join(name);
            for parent in path
                .ancestors()
                .skip(1)
                .take_while(|p| *p != right)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                match parent.symlink_metadata() {
                    Ok(meta) if !meta.is_dir() => {
                        return Err(invalid("File and directory overlap"));
                    }
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
            if !new.contains_key(*name) && path.symlink_metadata().is_ok() {
                return Err(invalid("Conflicting destination in split"));
            }
        }
        let mut changed = Vec::new();
        let applied = (|| -> io::Result<()> {
            for (i, (name, value)) in updates.iter().enumerate() {
                let dest = right.join(name);
                let backup = if new.contains_key(*name) {
                    let backup = stage.path().join(format!("old-{i}"));
                    fs::rename(&dest, &backup)?;
                    Some(backup)
                } else {
                    fs::create_dir_all(dest.parent().unwrap())?;
                    None
                };
                changed.push((dest.clone(), backup, false));
                if value.is_some() {
                    // The temporary tree must be on the same filesystem.
                    // A concurrent creation must never be overwritten.
                    fs::hard_link(stage.path().join(format!("new-{i}")), dest)?;
                    changed.last_mut().unwrap().2 = true;
                }
            }
            Ok(())
        })();
        if let Err(error) = applied {
            let mut failed = false;
            for (dest, backup, written) in changed.into_iter().rev() {
                if written {
                    failed |= fs::remove_file(&dest).is_err();
                }
                if let Some(backup) = backup {
                    failed |= fs::hard_link(backup, &dest).is_err();
                }
            }
            if failed {
                return Err(io::Error::other(format!(
                    "{error}. Recovery copies are in {}",
                    stage.keep().display()
                )));
            }
            return Err(error);
        }
        Ok(())
    }
}

/// A region selection is complete only when every unresolved hunk has
/// one choice. A whole side can also resolve a binary conflict.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Resolution {
    Left,
    Right,
    Base,
    Regions(Vec<Option<RegionChoice>>),
    Edited(String),
}

pub struct ThreeWay {
    inputs: [PathBuf; 3],
    output: PathBuf,
    entries: [Entry; 3],
    original: Option<Entry>,
    merge: Option<MergeResult>,
    diff: Arc<ChangeDiff>,
}

fn read_merge(inputs: &[PathBuf; 3], output: &Path) -> io::Result<([Entry; 3], Option<Entry>)> {
    let mut remaining = MAX_BYTES;
    let mut read = |path: &Path| {
        let entry = Entry::read(path, &mut remaining)?;
        if entry.mode == "120000" {
            return Err(invalid("Merge paths cannot be symlinks"));
        }
        Ok(entry)
    };
    let [base, left, right] = inputs;
    let sides = [read(base)?, read(left)?, read(right)?];
    let original = match read(output) {
        Ok(entry) => Some(entry),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok((sides, original))
}

impl ThreeWay {
    pub fn diff(&self) -> &Arc<ChangeDiff> {
        &self.diff
    }

    pub fn open(inputs: [PathBuf; 3], output: PathBuf, path: Option<&str>) -> io::Result<Self> {
        let (entries, original) = read_merge(&inputs, &output)?;
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dest = parent.canonicalize()?.join(
            output
                .file_name()
                .ok_or_else(|| invalid("Missing file name"))?,
        );
        for input in &inputs {
            if input.canonicalize()? == dest {
                return Err(invalid("Merge output must be separate from the inputs"));
            }
        }
        let path = path
            .filter(|p| !p.is_empty())
            .or_else(|| output.file_name()?.to_str())
            .ok_or_else(|| invalid("Invalid merge path"))?;
        let [base, left, right] = &entries;
        let merge = entries
            .iter()
            .all(|e| e.data.len() <= MAX_DIFF_FILE_BYTES && e.text())
            .then(|| {
                let sides = Merge::from_removes_adds([&base.data], [&left.data, &right.data]);
                merge_hunks(
                    &sides,
                    &MergeOptions {
                        hunk_level: FileMergeHunkLevel::Line,
                        same_change: SameChange::Accept,
                    },
                )
            });
        let mut budget = DiffBudget::new(false);
        let mut preview = if let Some(MergeResult::Conflict(hunks)) = &merge {
            FileDiff {
                path: path.to_owned(),
                status: FileStatus::Modified,
                renamed_from: None,
                has_conflict: true,
                content: conflict_sections(
                    hunks,
                    |i| Some(if i == 0 { "Left" } else { "Right" }.into()),
                    || Some("tool".into()),
                    &mut budget,
                )
                .ok_or_else(|| invalid("Invalid conflict regions"))?,
            }
        } else if let Some(MergeResult::Resolved(result)) = &merge {
            let result = Entry {
                data: result.to_vec(),
                mode: left.mode,
            };
            file(path, Some(base), Some(&result), &mut budget)?
        } else {
            file(path, Some(left), Some(right), &mut budget)?
        };
        preview.has_conflict = !matches!(merge, Some(MergeResult::Resolved(_)));
        let diff = Arc::new(ChangeDiff {
            id: "merge".into(),
            from: None,
            files: vec![preview],
            truncated: false,
        });
        Ok(Self {
            inputs,
            output: dest,
            entries,
            original,
            merge,
            diff,
        })
    }

    pub fn clean(&self) -> bool {
        matches!(self.merge, Some(MergeResult::Resolved(_)))
    }

    pub fn is_text(&self) -> bool {
        self.merge.is_some()
    }

    pub fn initial_text(&self) -> Option<String> {
        let mut text = Vec::new();
        match self.merge.as_ref()? {
            MergeResult::Resolved(value) => text.extend_from_slice(value),
            MergeResult::Conflict(hunks) => {
                for hunk in hunks {
                    if let Some(value) = hunk.as_resolved() {
                        text.extend_from_slice(value);
                    } else if let [left, base, right] = hunk.as_slice() {
                        for (marker, data) in [
                            ("<<<<<<< Left\n", left),
                            ("||||||| Base\n", base),
                            ("=======\n", right),
                        ] {
                            text.extend_from_slice(marker.as_bytes());
                            text.extend_from_slice(data);
                            if !data.is_empty() && !data.ends_with(b"\n") {
                                text.push(b'\n');
                            }
                        }
                        text.extend_from_slice(b">>>>>>> Right\n");
                    }
                }
            }
        }
        String::from_utf8(text).ok()
    }

    fn result(&self, resolution: &Resolution) -> io::Result<Vec<u8>> {
        let choices = match resolution {
            Resolution::Left => return Ok(self.entries[1].data.clone()),
            Resolution::Right => return Ok(self.entries[2].data.clone()),
            Resolution::Base => return Ok(self.entries[0].data.clone()),
            Resolution::Edited(text) => {
                if !self.is_text()
                    || text.contains('\0')
                    || text
                        .lines()
                        .any(|l| ["<<<<<<< Left", "||||||| Base", ">>>>>>> Right"].contains(&l))
                {
                    return Err(invalid(
                        "Remove conflict markers before accepting the result",
                    ));
                }
                return Ok(text.as_bytes().to_vec());
            }
            Resolution::Regions(choices) => choices,
        };
        let hunks = match &self.merge {
            Some(MergeResult::Conflict(hunks)) => hunks,
            Some(MergeResult::Resolved(bytes)) if choices.is_empty() => return Ok(bytes.to_vec()),
            _ => return Err(invalid("Choose a complete side of this conflict")),
        };
        let mut data = Vec::new();
        let mut picks = choices.iter();
        for hunk in hunks {
            if let Some(resolved) = hunk.as_resolved() {
                data.extend_from_slice(resolved);
            } else {
                let [left, base, right] = hunk.as_slice() else {
                    return Err(invalid("Not a three-way conflict"));
                };
                match picks.next().copied().flatten() {
                    Some(RegionChoice::Side(0)) => data.extend_from_slice(left),
                    Some(RegionChoice::Side(1)) => data.extend_from_slice(right),
                    Some(RegionChoice::Base) => data.extend_from_slice(base),
                    Some(RegionChoice::Both) => {
                        data.extend_from_slice(left);
                        if !left.is_empty() && !left.ends_with(b"\n") && !right.is_empty() {
                            data.push(b'\n');
                        }
                        data.extend_from_slice(right);
                    }
                    _ => return Err(invalid("Choose a result for each region")),
                }
            }
        }
        if picks.next().is_some() {
            return Err(invalid("Wrong number of conflict choices"));
        }
        Ok(data)
    }

    pub fn accept(&self, resolution: &Resolution) -> io::Result<()> {
        let bytes = self.result(resolution)?;
        let mut staged = tempfile::NamedTempFile::new_in(self.output.parent().unwrap())?;
        staged.write_all(&bytes)?;
        staged.flush()?;
        let (sides, old) = read_merge(&self.inputs, &self.output)?;
        if self.entries != sides || self.original != old {
            return Err(invalid(
                "Merge inputs or output changed while the window was open",
            ));
        }
        if old.is_some() {
            staged
                .as_file()
                .set_permissions(self.output.symlink_metadata()?.permissions())?;
            staged.persist(&self.output).map_err(|e| e.error)?;
        } else {
            staged
                .persist_noclobber(&self.output)
                .map_err(|e| e.error)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn a_git_null_device_means_an_absent_file_only_in_read_mode() {
        let root = tempdir().unwrap();
        let file = root.path().join("empty.txt");
        fs::write(&file, b"").unwrap();
        let absent = Path::new("/dev/null");
        for (before, after, expected) in [
            (absent, file.as_path(), FileStatus::Added),
            (file.as_path(), absent, FileStatus::Removed),
        ] {
            let pair = DirectoryDiff::open(before, after, false).unwrap();
            assert_eq!(pair.diff().files[0].path, "empty.txt");
            assert_eq!(pair.diff().files[0].status, expected);
            assert!(DirectoryDiff::open(before, after, true).is_err());
        }
        assert!(DirectoryDiff::open(absent, absent, false).is_err());
        assert_eq!(fs::read(file).unwrap(), b"");
    }

    #[test]
    fn split_verifies_both_trees_and_splices_exact_bytes() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("left");
        let b = dir.path().join("right");
        fs::create_dir_all(a.join("src")).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("src/old"), b"\0binary").unwrap();
        fs::write(a.join("code"), b"one\r\ntwo").unwrap();
        fs::write(b.join("code"), b"one\r\nthree").unwrap();
        fs::write(b.join("new name"), "new").unwrap();
        fs::write(b.join("JJ-INSTRUCTIONS"), "instructions").unwrap();
        let selection = [SplitSelection {
            path: "code".into(),
            hunks: Some(vec![SplitHunk {
                old_start: 1,
                new_start: 1,
                old_lines: 2,
                new_lines: 2,
                lines: Some(vec![2]),
            }]),
        }];
        let diff = DirectoryDiff::open(&a, &b, true).unwrap();
        assert_eq!(diff.diff.files.len(), 3);
        assert!(diff.accept(&[]).is_err());
        assert!(diff.accept(&[SplitSelection::whole("../x")]).is_err());
        fs::write(a.join("code"), b"other").unwrap();
        assert!(diff.accept(&selection).is_err());
        fs::write(a.join("code"), b"one\r\ntwo").unwrap();
        fs::write(b.join("new name"), b"concurrent edit").unwrap();
        assert!(diff.accept(&selection).is_err());
        assert_eq!(fs::read(b.join("code")).unwrap(), b"one\r\nthree");
        fs::write(b.join("new name"), "new").unwrap();
        diff.accept(&selection).unwrap();
        assert_eq!(fs::read(b.join("code")).unwrap(), b"one\r\ntwothree");
        assert_eq!(fs::read(b.join("src/old")).unwrap(), b"\0binary");
        assert_eq!(
            fs::read(b.join("JJ-INSTRUCTIONS")).unwrap(),
            b"instructions"
        );
        assert!(!b.join("new name").exists());
        assert_eq!(fs::read(a.join("code")).unwrap(), b"one\r\ntwo");
        assert!(diff.accept(&selection).is_err());
        let readonly = DirectoryDiff::open(&a, &b, false).unwrap();
        assert!(readonly.accept(&selection).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn never_write_through_links_and_restore_executable_bits() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempdir().unwrap();
        let a = dir.path().join("left");
        let b = dir.path().join("right");
        let outside = dir.path().join("outside");
        fs::create_dir_all(a.join("dir")).unwrap();
        fs::create_dir(&b).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(a.join("dir/run"), "data").unwrap();
        fs::set_permissions(a.join("dir/run"), fs::Permissions::from_mode(0o555)).unwrap();
        symlink(&outside, b.join("dir")).unwrap();
        symlink("../outside", a.join("link")).unwrap();
        fs::write(b.join("change"), "new").unwrap();
        let picked = [SplitSelection::whole("change")];
        let open = || DirectoryDiff::open(&a, &b, true).unwrap();
        assert!(open().accept(&picked).is_err());
        assert!(!outside.join("run").exists());
        fs::remove_file(b.join("dir")).unwrap();
        open().accept(&picked).unwrap();
        assert!(b.join("link").is_symlink());
        assert_eq!(
            fs::read_link(b.join("link")).unwrap(),
            Path::new("../outside")
        );
        assert_ne!(
            b.join("dir/run").metadata().unwrap().permissions().mode() & 0o100,
            0
        );
        assert_eq!(fs::read(b.join("change")).unwrap(), b"new");
        assert!(DirectoryDiff::open(dir.path(), &b, true).is_err());
        fs::create_dir(b.join(".jj")).unwrap();
        assert!(DirectoryDiff::open(&a, &b, true).is_err());
    }

    #[test]
    fn three_way_checks_output_and_preserves_resolved_runs() {
        let root = tempdir().unwrap();
        let [base, left, right, out] =
            ["base", "left", "right", "output"].map(|p| root.path().join(p));
        let open = || {
            ThreeWay::open(
                [base.clone(), left.clone(), right.clone()],
                out.clone(),
                Some("a.rs"),
            )
            .unwrap()
        };
        fs::write(&base, b"before\nbase\nafter\n").unwrap();
        fs::write(&left, b"before\nlocal\nafter\n").unwrap();
        fs::write(&right, b"before\nremote\nafter\nnew").unwrap();
        fs::write(&out, "untouched").unwrap();
        let merge = open();
        let regions = Resolution::Regions(vec![Some(RegionChoice::Both)]);
        assert!(merge.initial_text().unwrap().contains("<<<<<<< Left"));
        assert!(merge.accept(&Resolution::Regions(vec![None])).is_err());
        assert!(merge
            .accept(&Resolution::Edited(merge.initial_text().unwrap()))
            .is_err());
        assert_eq!(fs::read(&out).unwrap(), b"untouched");
        fs::write(&out, "stale").unwrap();
        assert!(merge.accept(&regions).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"stale");
        open().accept(&regions).unwrap();
        assert_eq!(
            fs::read(&out).unwrap(),
            b"before\nlocal\nremote\nafter\nnew"
        );
        open().accept(&Resolution::Edited("custom".into())).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"custom");
        fs::write(&left, b"\0a").unwrap();
        let binary = open();
        assert!(!binary.is_text());
        assert!(binary.accept(&regions).is_err());
        binary.accept(&Resolution::Left).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"\0a");
        fs::copy(&base, &left).unwrap();
        fs::remove_file(&out).unwrap();
        let clean = open();
        assert!(clean.clean());
        clean.accept(&Resolution::Regions(vec![])).unwrap();
        assert_eq!(fs::read(&out).unwrap(), fs::read(&right).unwrap());
    }
}
