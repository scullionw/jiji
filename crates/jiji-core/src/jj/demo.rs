//! A real, disposable first-run workbench. No git process or network needed.
use super::*;
use std::path::PathBuf;

pub struct DemoRepo {
    directory: tempfile::TempDir,
    path: PathBuf,
}

const README: &str = "# Metro\n\nNext departures for the neighbourhood tram.\n\n## Stops\n\n- Museum\n- Library\n- Harbour\n\n## Hours\n\nEvery 10 minutes, from 6 am until 10 pm.\n";
const SCHEDULE: &str = r#"const FIRST = 6 * 60;
const LAST = 22 * 60;
const INTERVAL = 10;

export function nextDeparture(minute) {
    if (minute < FIRST) return FIRST;
    if (minute > LAST) return null;
    return FIRST + Math.ceil((minute - FIRST) / INTERVAL) * INTERVAL;
}

export function timeLabel(minute) {
    const hours = Math.floor(minute / 60);
    const minutes = minute % 60;
    return hours + ":" + minutes;
}
"#;
const CONFIG: &str = r#"
user.name = "Metro Team"
user.email = "team@metro.example"
signing.behavior = "drop"
"#;

impl DemoRepo {
    /// Retain the handle until all tabs for the sample close or the app exits.
    pub fn create() -> Result<Self, BackendError> {
        Self::init(false)
    }

    /// A separate copy for the publishing walkthrough. The existing
    /// departures code is already on main. The only remote is a new
    /// bare repository owned by the very same temporary directory.
    pub fn with_origin() -> Result<(Self, PathBuf), BackendError> {
        let demo = Self::init(true)?;
        let origin = demo.path.parent().unwrap().join("origin.git");
        Ok((demo, origin))
    }

    fn init(for_publish: bool) -> Result<Self, BackendError> {
        let directory = tempfile::Builder::new()
            .prefix("jiji-sample-")
            .tempdir()
            .map_err(mutation_err)?;
        let path = crate::canonicalize_path(directory.path())
            .map_err(mutation_err)?
            .join("Metro Demo");
        std::fs::create_dir(&path).map_err(mutation_err)?;
        let settings = load_user_settings(&UserConfigSource::None)?;
        let (workspace, _) = Workspace::init_internal_git(
            &settings,
            &path,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()
        .map_err(|err| mutation_err(error_chain(&err)))?;
        std::fs::write(workspace.repo_path().join("config.toml"), CONFIG).map_err(mutation_err)?;
        drop(workspace);
        let backend = JjBackend::with_user_config(UserConfigSource::None);
        let (mut workspace, repo) = backend.load_repo_at_head(&path)?;
        let mut tx = repo.start_transaction();
        let main = add(
            &mut tx,
            &repo.store().root_commit().block_on(),
            "Map the tram stops",
            &[("README.md", README)],
        )?;
        let service = add(
            &mut tx,
            &main,
            "Calculate the next departure",
            &[("schedule.js", SCHEDULE)],
        )?;
        let tests = add(
            &mut tx,
            &service,
            "Test the first and last tram",
            &[(
                "schedule.test.js",
                r#"import assert from "node:assert/strict";
import { nextDeparture } from "./schedule.js";

assert.equal(nextDeparture(0), 360);
assert.equal(nextDeparture(364), 370);
assert.equal(nextDeparture(1440), null);
"#,
            )],
        )?;
        let branch = add(
            &mut tx,
            &main,
            "Sketch a weekend route",
            &[(
                "weekend.csv",
                "stop,platform\nMuseum,3\nMarket,1\nHarbour,2\n",
            )],
        )?;
        let note = README.replace("10 pm", "midnight");
        let schedule = SCHEDULE
            .replace("22 * 60", "24 * 60")
            .replace("+ minutes;", "+ String(minutes).padStart(2, \"0\");");
        let wc = add(
            &mut tx,
            &tests,
            "",
            &[("README.md", &note), ("schedule.js", &schedule)],
        )?;
        let bookmarks = if for_publish {
            let origin = path.parent().unwrap().join("origin.git");
            gix::init_bare(&origin).map_err(mutation_err)?;
            git::add_remote(
                tx.repo_mut(),
                RemoteName::new("origin"),
                origin
                    .to_str()
                    .ok_or_else(|| mutation_err("Expected a UTF-8 temporary path"))?,
                None,
            )
            .map_err(|err| mutation_err(error_chain(&err)))?;
            vec![("main", tests), ("weekend", branch)]
        } else {
            vec![("main", main), ("departures", tests), ("weekend", branch)]
        };
        for (name, target) in bookmarks {
            tx.repo_mut().set_local_bookmark_target(
                RefName::new(name),
                RefTarget::normal(target.id().clone()),
            );
        }
        tx.repo_mut()
            .edit(WorkspaceName::DEFAULT.to_owned(), &wc)
            .block_on()
            .map_err(mutation_err)?;
        finish_mutation(&mut workspace, &repo, tx, "start Metro demo".into())?;
        Ok(Self { directory, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn contains(&self, root: &Path) -> bool {
        root.starts_with(self.path.parent().unwrap())
    }

    pub fn data_dir(&self) -> &Path {
        self.directory.path()
    }
}

fn add(
    tx: &mut Transaction,
    parent: &Commit,
    message: &str,
    files: &[(&str, &str)],
) -> Result<Commit, BackendError> {
    let mut builder = MergedTreeBuilder::new(parent.tree());
    for &(name, content) in files {
        let path = RepoPathBuf::from_internal_string(name).map_err(mutation_err)?;
        let id = tx
            .repo()
            .store()
            .write_file(&path, &mut content.as_bytes())
            .block_on()
            .map_err(mutation_err)?;
        builder.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let tree = builder.write_tree().block_on().map_err(mutation_err)?;
    tx.repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .set_description(message)
        .write()
        .block_on()
        .map_err(mutation_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visitor_can_split_undo_and_start_fresh_without_git_or_a_remote() {
        let backend = JjBackend::with_user_config(UserConfigSource::None);
        let demo = DemoRepo::create().unwrap();
        let root = demo.path().to_owned();
        let snapshot = backend.refresh(&root).unwrap();
        assert!(snapshot.git_remotes.is_empty());
        assert!(snapshot.nodes.len() >= 5);
        let before = backend.change_diff(&root, &snapshot.working_copy).unwrap();
        assert_eq!(before.files.len(), 2);
        backend
            .split_change(
                &root,
                &snapshot.working_copy,
                &[SplitSelection::whole("README.md")],
                "Update hours",
            )
            .unwrap();
        let after = backend.refresh(&root).unwrap();
        assert_eq!(
            backend
                .change_diff(&root, &after.working_copy)
                .unwrap()
                .files
                .len(),
            1
        );
        backend.undo(&root).unwrap();
        assert_eq!(
            backend.change_diff(&root, &snapshot.working_copy).unwrap(),
            before
        );
        drop(demo);
        assert!(!root.exists());
    }
}
