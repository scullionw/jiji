//! Branches taken over from someone else.
//!
//! Taking a branch over makes it an ordinary tracked bookmark, and jj has
//! no place to say that the branch was someone else's. This record does,
//! so that every plan that pushes the branch can name whose it is, and so
//! that giving it back is the reverse of exactly what was taken. It lives
//! with the repository, shared by its workspaces, next to the archive of
//! hidden changes.
//!
//! A branch that is taken over ends up resting on its pull request's base
//! as that is here. Most do already. One that does not is brought onto it
//! by a rebase of its own changes, and that rebase is the part of this
//! file that has to be right: it is made only when it can be shown to lose
//! nothing ([`onto_base`]), and it rewrites nothing but the branch's own
//! changes and the user's own on top of them.

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

use jj_lib::backend::ChangeId;
use jj_lib::lock::FileLock;
use serde::{Deserialize, Serialize};

use super::*;
use crate::snapshot::{TakeOverRequest, TakenOver};

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    branches: Vec<TakenOver>,
}

fn record_path(workspace: &Workspace) -> PathBuf {
    workspace.repo_path().join("jiji/taken-over.json")
}

/// The record as it is on disk. No file is an empty record.
fn read_record(path: &Path) -> Result<Vec<TakenOver>, BackendError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(mutation_err(err)),
    };
    let record: Record = serde_json::from_slice(&bytes).map_err(|err| {
        BackendError::MutationFailed(format!("could not read {}: {err}", path.display()))
    })?;
    if record.version != 1 {
        return Err(BackendError::MutationFailed(format!(
            "{} was written by a newer Jiji (version {})",
            path.display(),
            record.version
        )));
    }
    Ok(record.branches)
}

/// The record, for someone who is about to change it. The app and the
/// command are two processes with one file, and the repository's write
/// lock is this process's alone: this lock is held from the read to the
/// write, so that neither replaces the file with a list that lacks what
/// the other has just added.
struct LockedRecord {
    path: PathBuf,
    _lock: FileLock,
}

impl LockedRecord {
    fn open(workspace: &Workspace) -> Result<Self, BackendError> {
        let path = record_path(workspace);
        let dir = path.parent().expect("the record has a directory");
        fs::create_dir_all(dir).map_err(mutation_err)?;
        let lock = FileLock::lock(dir.join("taken-over.lock")).map_err(mutation_err)?;
        Ok(Self { path, _lock: lock })
    }

    fn read(&self) -> Result<Vec<TakenOver>, BackendError> {
        read_record(&self.path)
    }

    /// Write the new list beside the record. Nothing reads it there: it
    /// becomes the record when [`Self::replace`] is called, which is after
    /// the operation it belongs to has succeeded. Dropped before that, it
    /// is removed.
    fn stage(&self, branches: &[TakenOver]) -> Result<tempfile::NamedTempFile, BackendError> {
        let dir = self.path.parent().expect("the record has a directory");
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(mutation_err)?;
        let record = Record {
            version: 1,
            branches: branches.to_vec(),
        };
        serde_json::to_writer_pretty(&mut file, &record).map_err(mutation_err)?;
        file.write_all(b"\n").map_err(mutation_err)?;
        file.as_file().sync_all().map_err(mutation_err)?;
        Ok(file)
    }

    fn replace(&self, staged: tempfile::NamedTempFile) -> Result<(), BackendError> {
        staged.persist(&self.path).map_err(mutation_err)?;
        #[cfg(unix)]
        File::open(self.path.parent().expect("the record has a directory"))
            .and_then(|dir| dir.sync_all())
            .map_err(mutation_err)?;
        Ok(())
    }
}

/// Whether `entry` is, in `view`, what it was recorded as: a local bookmark
/// that tracks the branch on its remote.
fn stands(view: &View, entry: &TakenOver) -> bool {
    let symbol = RemoteRefSymbol {
        name: RefName::new(&entry.bookmark),
        remote: RemoteName::new(&entry.remote),
    };
    view.get_local_bookmark(symbol.name).is_present()
        && view.get_remote_bookmark(symbol).state == RemoteRefState::Tracked
}

/// Whether the branch `entry` names is still on its remote, as far as this
/// repository has seen.
fn on_its_remote(view: &View, entry: &TakenOver) -> bool {
    let symbol = RemoteRefSymbol {
        name: RefName::new(&entry.bookmark),
        remote: RemoteName::new(&entry.remote),
    };
    view.get_remote_bookmark(symbol).target.is_present()
}

/// Drop the entries whose branch is gone from its remote: deleted from
/// here once its pull request had landed, or found deleted by a fetch. A
/// branch of that name made later is another branch, and the user's own.
/// Called after a push and after a fetch, the two that can find a branch
/// gone. An entry whose bookmark was only untracked here stays: the branch
/// is still theirs, and tracking it again is taking it up again.
///
/// The push or the fetch has happened by now, so a record that cannot be
/// read or written does not fail it.
pub(super) fn forget_gone(workspace: &Workspace, view: &View) {
    if !record_path(workspace).exists() {
        return;
    }
    let Ok(record) = LockedRecord::open(workspace) else {
        return;
    };
    let Ok(branches) = record.read() else {
        return;
    };
    let kept: Vec<TakenOver> = branches
        .iter()
        .filter(|entry| on_its_remote(view, entry))
        .cloned()
        .collect();
    if kept.len() != branches.len() {
        if let Err(err) = record.stage(&kept).and_then(|staged| record.replace(staged)) {
            tracing::warn!(%err, "could not update the record of taken-over branches");
        }
    }
}

/// For the snapshot: the recorded branches that still stand. An entry
/// whose bookmark is gone, or no longer tracks its remote, is left over
/// (the bookmark was deleted or untracked by hand) and is not shown. A
/// record that cannot be read shows nothing: a snapshot does not fail over
/// it, and the commands that change the record say what is wrong with it.
pub(super) fn taken_over_in_view(workspace: &Workspace, view: &View) -> Vec<TakenOver> {
    read_record(&record_path(workspace))
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| stands(view, entry))
        .collect()
}

/// How many commits of a branch, of the stack under its base, and of what
/// sits on it, a take-over reads before it declines to judge the branch.
const MAX_BRANCH_COMMITS: usize = MAX_MUTABLE_NODES;

/// How far back a change's history is read for an earlier copy of it. A
/// change that was the working copy for a day has hundreds.
const MAX_EARLIER_COPIES: usize = 2000;

/// How many operations are read for what this repository made of a commit.
const MAX_OPERATIONS_READ: usize = 5000;

/// How many later copies of one commit are looked at.
const MAX_LATER_COPIES: usize = 200;

/// How many commits a refusal names before it counts the rest.
const MAX_NAMED: usize = 5;

/// The pull request's base as it is here: the commit their changes have
/// to rest on.
struct BaseHere {
    name: String,
    tip: CommitId,
    is_trunk: bool,
}

/// Why a branch has to move to rest on its base.
enum Why {
    /// It was built on an earlier copy of this change of the user's.
    EarlierCopy(String),
    /// The base has gone on since it was built: it sits further down.
    GoneOn,
    /// It sits where it should, and carries a change that trunk has too.
    OnTrunkAlready,
}

/// The rebase that brings a branch onto its base, once it has been shown
/// to lose nothing.
struct OntoBase {
    /// Their bottom change. It goes onto the base, and what is above it
    /// follows.
    root: CommitId,
    /// Their changes, the head first: the ones that move.
    theirs: Vec<CommitId>,
    /// The commit their bottom change sits on, when it is an earlier copy
    /// that stays behind. It goes out of view again.
    left: Option<CommitId>,
    /// Someone else's commits above theirs, from another branch that
    /// builds on this one. They are put out of view first, so that the
    /// rebase does not reach them.
    foreign: Vec<CommitId>,
    /// The branches those belong to, for the summary.
    foreign_branches: Vec<String>,
    /// Everything the rebase rewrites: theirs, and the user's own commits
    /// on top of them.
    moving: Vec<CommitId>,
    /// The bookmarks here that sit on theirs and move with them: the
    /// user's own, a review bookmark among them. For the summary.
    carried: Vec<String>,
    why: Why,
}

/// "1a2b3c4d “first line”", for a refusal that names a commit.
fn named(commit: &Commit) -> String {
    let id = &commit.id().hex()[..8];
    match commit.description().lines().next().map(str::trim) {
        Some(line) if !line.is_empty() => format!("{id} \u{201c}{line}\u{201d}"),
        _ => id.to_owned(),
    }
}

/// The first few of `names`, and how many more there are.
fn named_list(names: &[String]) -> String {
    if names.len() <= MAX_NAMED {
        return names.join(", ");
    }
    format!(
        "{}, and {} more",
        names[..MAX_NAMED].join(", "),
        names.len() - MAX_NAMED
    )
}

/// Every commit `expr` names, children before parents, or `too_many()` as
/// a refusal. A list cut short would be judged as if it were the whole.
fn collect_all(
    expr: Arc<ResolvedRevsetExpression>,
    repo: &dyn Repo,
    too_many: impl FnOnce() -> String,
) -> Result<Vec<CommitId>, BackendError> {
    let revset = expr.evaluate(repo).map_err(snapshot_err)?;
    let mut ids = Vec::new();
    for id in revset.iter_blocking().take(MAX_BRANCH_COMMITS + 1) {
        ids.push(id.map_err(snapshot_err)?);
    }
    if ids.len() > MAX_BRANCH_COMMITS {
        return Err(BackendError::MutationFailed(too_many()));
    }
    Ok(ids)
}

/// Whether `now` was rewritten from `copy` in this repository, in one
/// step or in many.
fn rewritten_from(
    repo: &Arc<ReadonlyRepo>,
    now: &CommitId,
    copy: &CommitId,
) -> Result<bool, BackendError> {
    let walk = evolution::walk_predecessors(repo, std::slice::from_ref(now));
    for entry in blocking_iter(walk).take(MAX_EARLIER_COPIES) {
        if entry.map_err(snapshot_err)?.commit.id() == copy {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What this repository made of the commits it rewrote: for each, the
/// commits that an operation here records as made from it. Hidden or in
/// view, landed or abandoned since: the operations do not say.
fn rewrites_here(
    repo: &Arc<ReadonlyRepo>,
) -> Result<HashMap<CommitId, Vec<CommitId>>, BackendError> {
    let mut made: HashMap<CommitId, Vec<CommitId>> = HashMap::new();
    let operations = op_walk::walk_ancestors(std::slice::from_ref(repo.operation()));
    for operation in blocking_iter(operations).take(MAX_OPERATIONS_READ) {
        let operation = operation.map_err(snapshot_err)?;
        // Operations from before jj recorded this have nothing to say.
        let Some(recorded) = &operation.store_operation().commit_predecessors else {
            break;
        };
        for (new, from) in recorded {
            for old in from {
                made.entry(old.clone()).or_default().push(new.clone());
            }
        }
    }
    Ok(made)
}

/// The later copies of `commit`: what it was rewritten into, in one step
/// or in many.
fn later_copies(made: &HashMap<CommitId, Vec<CommitId>>, commit: &CommitId) -> Vec<CommitId> {
    let mut later: Vec<CommitId> = Vec::new();
    let mut seen: HashSet<CommitId> = HashSet::new();
    let mut queue = vec![commit.clone()];
    while let Some(id) = queue.pop() {
        for next in made.get(&id).into_iter().flatten() {
            if later.len() < MAX_LATER_COPIES && seen.insert(next.clone()) {
                later.push(next.clone());
                queue.push(next.clone());
            }
        }
    }
    later
}

/// The commits in view that share `commit`'s change id, other than
/// itself.
fn twins(repo: &dyn Repo, commit: &Commit) -> Result<Vec<CommitId>, BackendError> {
    Ok(pollster::block_on(repo.resolve_change_id(commit.change_id()))
        .map_err(snapshot_err)?
        .map(|targets| {
            targets
                .visible_with_offsets()
                .map(|(_, id)| id.clone())
                .filter(|id| id != commit.id())
                .collect()
        })
        .unwrap_or_default())
}

/// Whether `within` has a commit with `commit`'s change id: the change is
/// there under the same id, as a landing that keeps ids leaves it.
fn has_twin_in(
    repo: &dyn Repo,
    within: &Arc<ResolvedRevsetExpression>,
    commit: &Commit,
) -> Result<bool, BackendError> {
    let twins = twins(repo, commit)?;
    if twins.is_empty() {
        return Ok(false);
    }
    Ok(RevsetExpression::commits(twins)
        .intersection(within)
        .evaluate(repo)
        .map_err(snapshot_err)?
        .iter_blocking()
        .next()
        .is_some())
}

/// Whether the change from `below` to `to` is in one of `targets`
/// already: applied on top of it, it changes nothing.
fn contained(
    targets: &[MergedTree],
    below: &MergedTree,
    to: &MergedTree,
) -> Result<bool, BackendError> {
    for target in targets {
        if reapply(target, below, to)?.tree_ids() == target.tree_ids() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Someone else's commits, those the user built on included: in the
/// history of a remote branch that is no bookmark here, and either under
/// no local bookmark ([`someone_elses_expression`]) or at or below such a
/// branch that a bookmark of the user's sits on. In jj's own words, for
/// the reason given there.
fn others_work_expression(
    workspace: &Workspace,
    repo: &dyn Repo,
) -> Result<Arc<ResolvedRevsetExpression>, BackendError> {
    let built_on = resolve_revset_with(workspace, repo, BASES_OF_OTHERS, &RevsetAliasesMap::new())
        .map_err(BackendError::RevsetInvalid)?;
    Ok(someone_elses_expression(workspace, repo)?.union(&built_on.ancestors()))
}

/// What it takes for the branch at `head` to rest on its pull request's
/// base as that is here: nothing (`None`), or a rebase of its own changes
/// that has been shown to lose nothing. An error is a refusal: nothing is
/// taken over, and the commits in the way are named.
///
/// A branch someone opened on a stack is built on the stack's commits as
/// they were then. When the user has rewritten one of them since, the
/// branch still carries the earlier copy, and taken over as it is it
/// would put that copy under a bookmark here beside the current one: the
/// same change twice, in two stacks that Publish and Land would each take
/// for the whole (seen on the sandbox: Land planned to merge around the
/// user's own branch). When the base only gained a change, the branch
/// sits beside it, and it would be published as a part of some other
/// stack than the one its pull request names. So their own changes move
/// onto the base, here and nowhere else.
///
/// Whose a commit is, is told from the pull request's base and not from
/// the bookmarks that happen to be around: their branch is what its head
/// has that the base here and trunk have not. Its own changes are the
/// ones above the topmost earlier copy of a change the base holds, in the
/// one line that first parents make.
///
/// The proof is about everything else the branch has, which the move
/// leaves behind. Each such commit is one of:
///
/// - an earlier copy of a change that the base holds now: this repository
///   rewrote the one into the other;
/// - content that the base or trunk already has (it landed as a squash);
/// - a commit whose later copy, made here, is such content (the user
///   amended it and it landed then). A later copy that changes nothing
///   is no such content: an edit that emptied the change and was
///   discarded has reached nowhere.
///
/// Anything else is work that would be nowhere in the branch afterwards,
/// a commit of theirs under the user's own for one, and the take-over is
/// refused. What is theirs and in the base already is not replayed
/// either: the caller leaves out a change that comes out empty and
/// refuses one that the base has under the same id in another form.
fn onto_base(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    request: &TakeOverRequest<'_>,
    head: &CommitId,
    base: &BaseHere,
    trunk_tip: Option<&CommitId>,
) -> Result<Option<OntoBase>, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let branch = format!("{}@{}", request.bookmark, request.remote);
    let refuse = |why: String| BackendError::MutationFailed(why);
    let commit_of = |id: &CommitId| repo.store().get_commit(id).map_err(snapshot_err);
    let trunk = resolve_revset_text(workspace, repo_ref, TRUNK_AND_ROOT)
        .map_err(BackendError::RevsetInvalid)?
        .ancestors();
    let under_base = RevsetExpression::commits(vec![base.tip.clone()]).ancestors();

    // Their branch: what its head has that the base here and trunk have
    // not.
    let mut all: HashMap<CommitId, Commit> = HashMap::new();
    for id in collect_all(
        RevsetExpression::commits(vec![head.clone()])
            .ancestors()
            .minus(&under_base)
            .minus(&trunk),
        repo_ref,
        || {
            format!(
                "{branch} has more than {MAX_BRANCH_COMMITS} commits that are not in \
                 \u{201c}{}\u{201d}: too many to check that taking it over loses nothing",
                base.name
            )
        },
    )? {
        let commit = commit_of(&id)?;
        all.insert(id, commit);
    }
    if all.is_empty() {
        return Err(refuse(format!(
            "{branch} has nothing that is not in \u{201c}{}\u{201d} already: there is nothing \
             to take over",
            base.name
        )));
    }
    // The line a stack follows: first parents, from the head down. It
    // ends on `attached_to`, the first commit that is in the base or on
    // trunk.
    let mut line: Vec<&Commit> = Vec::new();
    let mut attached_to = head.clone();
    while let Some(commit) = all.get(&attached_to) {
        line.push(commit);
        attached_to = commit.parent_ids()[0].clone();
    }

    // The user's stack under the base, by change: where the current copy
    // of an earlier one is looked for. `leaves_trunk_at` is the commit of
    // trunk that stack sits on.
    let mut current: HashMap<ChangeId, Vec<CommitId>> = HashMap::new();
    let mut leaves_trunk_at: Option<CommitId> = None;
    if !base.is_trunk {
        let own: HashSet<CommitId> = collect_all(under_base.minus(&trunk), repo_ref, || {
            format!(
                "\u{201c}{}\u{201d} has more than {MAX_BRANCH_COMMITS} changes under it: too \
                 many to compare {branch} with",
                base.name
            )
        })?
        .into_iter()
        .collect();
        let mut at = base.tip.clone();
        while own.contains(&at) {
            let commit = commit_of(&at)?;
            current
                .entry(commit.change_id().clone())
                .or_default()
                .push(at.clone());
            at = commit.parent_ids()[0].clone();
        }
        leaves_trunk_at = Some(at);
        // What a merge in that stack brought in beside its line.
        for id in &own {
            let change = commit_of(id)?.change_id().clone();
            let copies = current.entry(change).or_default();
            if !copies.contains(id) {
                copies.push(id.clone());
            }
        }
    }
    // A commit of theirs with the change id of a change in that stack is
    // a copy of it. It has to be an earlier copy of the one there: a
    // commit that one was rewritten from, here. A copy that was made
    // elsewhere is a second version of the change, and so is one of a
    // change that has two copies under the base. Which version stands is
    // not for a take-over to decide.
    let mut copies: HashSet<CommitId> = HashSet::new();
    for commit in all.values() {
        match current.get(commit.change_id()).map(Vec::as_slice) {
            None => {}
            Some([now]) if rewritten_from(repo, now, commit.id())? => {
                copies.insert(commit.id().clone());
            }
            Some(_) => {
                return Err(refuse(format!(
                    "{branch} carries a copy of {} that is not an earlier copy of the one \
                     here: there are two versions of that change, and which one stands is \
                     yours to decide. Nothing was changed",
                    short_change_id(repo_ref, commit)
                )));
            }
        }
    }
    // The topmost copy on the line: what is above it is theirs, and what
    // is from it down was under their changes when they were made.
    let copy_at = line.iter().position(|commit| copies.contains(commit.id()));
    if copy_at == Some(0) {
        return Err(refuse(format!(
            "{branch} is at an earlier copy of {}, a change of yours, with nothing of its own \
             on top: there is nothing to take over",
            short_change_id(repo_ref, line[0])
        )));
    }
    let split = copy_at.unwrap_or(line.len());
    let (theirs, behind) = line.split_at(split);
    // A change of theirs that trunk has under the same id landed there:
    // left where it is, it would be the same change twice.
    let mut on_trunk_already = false;
    for commit in theirs {
        if has_twin_in(repo_ref, &trunk, commit)? {
            on_trunk_already = true;
            break;
        }
    }
    let sits_on_it = base.is_trunk || attached_to == base.tip;
    if copies.is_empty() && sits_on_it && !on_trunk_already {
        return Ok(None);
    }

    // From here on their changes move, and that takes one line of them
    // with one place to cut it.
    let apart = |what: String| {
        refuse(format!(
            "{branch} has to be rebased to rest on \u{201c}{}\u{201d} as it is here, and \
             {what}: there is no one place to bring its changes to. Nothing was changed",
            base.name
        ))
    };
    for (index, commit) in theirs.iter().enumerate() {
        let below = line.get(index + 1).map(|next| next.id());
        let beside = commit
            .parent_ids()
            .iter()
            .find(|parent| Some(*parent) != below && all.contains_key(*parent));
        if let Some(beside) = beside {
            return Err(apart(format!(
                "{} merges in {}, which is beside its line",
                named(commit),
                named(&all[beside])
            )));
        }
    }
    let root = *theirs.last().expect("the head is no earlier copy, so theirs is not empty");
    if root.parent_ids().len() != 1 {
        return Err(apart(format!("its bottom change {} is a merge", named(root))));
    }

    // Everything that stays behind is accounted for, or nothing happens.
    let first_parent_tree = |commit: &Commit| -> Result<MergedTree, BackendError> {
        Ok(commit_of(&commit.parent_ids()[0])?.tree())
    };
    // Where the content may be: the base as it is, trunk as it is, and
    // trunk where the user's stack leaves it. The last is where a landing
    // put the stack, and holds what landed then as it landed, whatever
    // trunk and the stack have changed in those lines since.
    let mut places: Vec<CommitId> = vec![base.tip.clone()];
    places.extend(trunk_tip.cloned());
    places.extend(leaves_trunk_at);
    places.dedup();
    let mut targets: Vec<MergedTree> = Vec::new();
    for place in &places {
        targets.push(commit_of(place)?.tree());
    }
    let mut made_here: Option<HashMap<CommitId, Vec<CommitId>>> = None;
    let mut accounted_for = |commit: &Commit| -> Result<bool, BackendError> {
        if copies.contains(commit.id())
            || contained(&targets, &first_parent_tree(commit)?, &commit.tree())?
        {
            return Ok(true);
        }
        if made_here.is_none() {
            made_here = Some(rewrites_here(repo)?);
        }
        let made = made_here.as_ref().expect("read just above");
        for later in later_copies(made, commit.id()) {
            // A later copy that is gone from the store has nothing to
            // show.
            let Ok(later) = repo.store().get_commit(&later) else {
                continue;
            };
            let Some(below) = later.parent_ids().first() else {
                continue;
            };
            let Ok(below) = repo.store().get_commit(below) else {
                continue;
            };
            // A later copy that changes nothing has reached nowhere: it
            // would count wherever it was asked. That is what a change
            // looks like after it was emptied here and discarded, and a
            // commit of theirs is not accounted for by it.
            if later.tree().tree_ids() == below.tree().tree_ids() {
                continue;
            }
            if contained(&targets, &below.tree(), &later.tree())? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let mut unaccounted: Vec<String> = Vec::new();
    let mut index = 0;
    while index < behind.len() {
        if copies.contains(behind[index].id()) {
            index += 1;
            continue;
        }
        // A run of commits that are no copies, the top one first. Taken
        // together first: a branch that landed as one squash is in trunk
        // as a whole, though its commits one by one may not apply there.
        let start = index;
        while index < behind.len() && !copies.contains(behind[index].id()) {
            index += 1;
        }
        let run = &behind[start..index];
        let bottom = run.last().expect("a run has a commit");
        if contained(&targets, &first_parent_tree(bottom)?, &run[0].tree())? {
            continue;
        }
        for commit in run {
            if !accounted_for(commit)? {
                unaccounted.push(named(commit));
            }
        }
    }
    // What merges brought in beside the line, commit by commit.
    let on_line: HashSet<&CommitId> = line.iter().map(|commit| commit.id()).collect();
    let mut beside: Vec<&Commit> = all
        .values()
        .filter(|commit| !on_line.contains(commit.id()))
        .collect();
    beside.sort_by_key(|commit| commit.id().clone());
    for commit in beside {
        if !accounted_for(commit)? {
            unaccounted.push(named(commit));
        }
    }
    if !unaccounted.is_empty() {
        let one = unaccounted.len() == 1;
        return Err(refuse(format!(
            "{branch} cannot be brought onto \u{201c}{}\u{201d} as it is here without leaving \
             {} behind: {}. {} under its changes, not in \u{201c}{}\u{201d} and not on trunk, \
             so the branch would lose {} at the next push. Nothing was changed",
            base.name,
            if one { "a commit" } else { "commits" },
            named_list(&unaccounted),
            if one { "It is" } else { "They are" },
            base.name,
            if one { "it" } else { "them" },
        )));
    }

    // What sits on their changes. Another branch of someone else's is not
    // this take-over's to rewrite: it is put out of view first, as a
    // landing does (`rebase_onto_trunk`), and stays on the commits this
    // replaces. The user's own commits on theirs move with them. Each set
    // is asked for by the ids of the one before, because a revset that
    // names a hidden commit is evaluated as if it were visible.
    let their_ids: Vec<CommitId> = theirs.iter().map(|commit| commit.id().clone()).collect();
    let too_many_above = || {
        format!(
            "more than {MAX_BRANCH_COMMITS} commits sit on {branch}: too many to tell whose \
             they are"
        )
    };
    let above: Vec<CommitId> = collect_all(
        RevsetExpression::commits(vec![root.id().clone()]).descendants(),
        repo_ref,
        too_many_above,
    )?
    .into_iter()
    .filter(|id| !their_ids.contains(id))
    .collect();
    let foreign = if above.is_empty() {
        Vec::new()
    } else {
        collect_all(
            RevsetExpression::commits(above.clone())
                .intersection(&others_work_expression(workspace, repo_ref)?),
            repo_ref,
            too_many_above,
        )?
    };
    let own_above: Vec<CommitId> = above
        .iter()
        .filter(|id| !foreign.contains(id))
        .cloned()
        .collect();
    let mut foreign_branches = Vec::new();
    if !foreign.is_empty() {
        foreign_branches = branches_resting_on(repo_ref, &foreign)?
            .into_iter()
            .filter(|other| *other != branch)
            .collect();
        // Work of the user's on that other branch could not stay behind
        // with it, and moving it would move their commits.
        let mut resting: Vec<String> = repo
            .view()
            .local_bookmarks()
            .filter(|(_, target)| target.present_adds().any(|id| foreign.contains(id)))
            .map(|(name, _)| format!("\u{201c}{}\u{201d}", name.as_str()))
            .collect();
        if !own_above.is_empty() {
            let on_them = collect_all(
                RevsetExpression::commits(own_above.clone())
                    .intersection(&RevsetExpression::commits(foreign.clone()).descendants()),
                repo_ref,
                too_many_above,
            )?;
            for id in on_them {
                let commit = commit_of(&id)?;
                let bookmarks: Vec<String> = repo
                    .view()
                    .local_bookmarks_for_commit(&id)
                    .map(|(name, _)| format!("\u{201c}{}\u{201d}", name.as_str()))
                    .collect();
                if bookmarks.is_empty() {
                    resting.push(short_change_id(repo_ref, &commit));
                } else {
                    resting.extend(bookmarks);
                }
            }
        }
        if !resting.is_empty() {
            resting.sort();
            resting.dedup();
            return Err(refuse(format!(
                "{branch} has to be rebased to rest on \u{201c}{}\u{201d} as it is here, and \
                 {} {} on it with work of yours on top: {}. The rebase would leave that work \
                 on the commits it replaces. Move it off first. Nothing was changed",
                base.name,
                name_list(&foreign_branches),
                if foreign_branches.len() == 1 { "builds" } else { "build" },
                named_list(&resting),
            )));
        }
    }
    // Whatever is a bookmark here counts as the user's and goes along,
    // the bookmark a review fetch left on someone's pull request too.
    // The rebase is not theirs alone then, and the result says so.
    let mut carried: Vec<String> = repo
        .view()
        .local_bookmarks()
        .filter(|(_, target)| target.present_adds().any(|id| own_above.contains(id)))
        .map(|(name, _)| format!("\u{201c}{}\u{201d}", name.as_str()))
        .collect();
    carried.sort();
    let mut moving = their_ids.clone();
    moving.extend(own_above);
    Ok(Some(OntoBase {
        root: root.id().clone(),
        theirs: their_ids,
        left: behind.first().map(|commit| commit.id().clone()),
        foreign,
        foreign_branches,
        moving,
        carried,
        why: match (behind.first(), sits_on_it) {
            (Some(copy), _) => Why::EarlierCopy(short_change_id(repo_ref, copy)),
            (None, false) => Why::GoneOn,
            (None, true) => Why::OnTrunkAlready,
        },
    }))
}

/// What became of their changes in the rebase.
struct Moved {
    rebased: usize,
    left_out: usize,
    conflicts: usize,
}

/// "one change was", "3 changes were"; "One change was" where it opens a
/// sentence.
fn changes_were(count: usize, opens: bool) -> String {
    match (count, opens) {
        (1, true) => "One change was".to_owned(),
        (1, false) => "one change was".to_owned(),
        _ => format!("{count} changes were"),
    }
}

impl JjBackend {
    pub(super) fn take_over_branch_impl(
        &self,
        path: &Path,
        request: &TakeOverRequest<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let request = TakeOverRequest {
            bookmark: request.bookmark.trim(),
            remote: request.remote.trim(),
            base: request.base.trim(),
            ..*request
        };
        let (name, remote, number) = (request.bookmark, request.remote, request.number);
        let symbol = validated_remote_symbol(repo.as_ref(), name, remote)?;
        let remote_ref = repo.view().get_remote_bookmark(symbol);
        if remote_ref.state == RemoteRefState::Tracked {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} is a bookmark here already: it tracks {name}@{remote}"
            )));
        }
        if repo.view().get_local_bookmark(symbol.name).is_present() {
            return Err(BackendError::MutationFailed(format!(
                "a bookmark \u{201c}{name}\u{201d} exists here and is not that branch (it does \
                 not track {name}@{remote}); rename it first"
            )));
        }
        let Some(head) = remote_ref.target.as_normal().cloned() else {
            return Err(BackendError::MutationFailed(format!(
                "{name}@{remote} is conflicted; fetch again"
            )));
        };
        // The branch here has to be the pull request as GitHub has it. A
        // fetch can succeed without bringing it (this repository may be
        // set to fetch only some branches), and its author can push
        // between the plan and now.
        if let Some(expected) = request.head.map(str::trim).filter(|head| !head.is_empty()) {
            let here = head.hex();
            if !(here.starts_with(expected) || expected.starts_with(here.as_str())) {
                return Err(BackendError::MutationFailed(format!(
                    "{name}@{remote} is at {} here, and #{number} was at {} on GitHub when \
                     this was planned: the fetch did not bring it, or it was pushed to since. \
                     Fetch that branch (jj git fetch --branch {name}) and take it over again",
                    &here[..8],
                    &expected[..expected.len().min(8)]
                )));
            }
        }
        // The pull request's base as it is here.
        let trunk = resolve_trunk(&workspace, repo.as_ref())?;
        let base = match &trunk {
            Some(trunk) if trunk.name == request.base => BaseHere {
                name: trunk.name.clone(),
                tip: landing_trunk(repo.as_ref(), remote, request.base)
                    .map_err(BackendError::MutationFailed)?,
                is_trunk: true,
            },
            _ => {
                let here = repo.view().get_local_bookmark(RefName::new(request.base));
                let Some(tip) = here.as_normal().cloned() else {
                    return Err(BackendError::MutationFailed(format!(
                        "\u{201c}{}\u{201d}, which #{number} is based on, is not a bookmark \
                         here (or is conflicted): there is no stack of yours for {name} to be \
                         a part of",
                        request.base
                    )));
                };
                BaseHere {
                    name: request.base.to_owned(),
                    tip,
                    is_trunk: false,
                }
            }
        };
        let onto = onto_base(
            &workspace,
            &repo,
            &request,
            &head,
            &base,
            trunk.as_ref().map(|trunk| &trunk.target),
        )?;

        // The new record is written beside the old one now and takes its
        // place only once the operation has succeeded: a take-over that
        // is refused, or fails, leaves no entry behind.
        let record = LockedRecord::open(&workspace)?;
        let mut branches: Vec<TakenOver> = record
            .read()?
            .into_iter()
            .filter(|entry| on_its_remote(repo.view(), entry))
            .filter(|entry| !(entry.bookmark == name && entry.remote == remote))
            .collect();
        branches.push(TakenOver {
            bookmark: name.to_owned(),
            remote: remote.to_owned(),
            number,
            author: request.author.map(str::to_owned),
        });
        let staged = record.stage(&branches)?;

        let mut tx = repo.start_transaction();
        pollster::block_on(tx.repo_mut().track_remote_bookmark(symbol)).map_err(mutation_err)?;
        let mut moved: Option<Moved> = None;
        if let Some(onto) = &onto {
            // Every refusal below leaves by dropping the transaction.
            let unchanged = "Nothing was changed";
            // Nothing that is immutable for a reason of its own is
            // rewritten: a tag, what the user's `immutable_heads()` names,
            // another branch of someone else's that ends inside this one.
            // Asked with the branch tracked, as it is about to be, so that
            // being someone else's is no longer what holds its commits.
            let settled = settled_expression(&workspace, tx.repo())?;
            let kept = RevsetExpression::commits(onto.moving.clone())
                .intersection(&settled)
                .evaluate(tx.repo())
                .map_err(snapshot_err)?
                .iter_blocking()
                .next()
                .transpose()
                .map_err(snapshot_err)?;
            if let Some(id) = kept {
                let commit = repo.store().get_commit(&id).map_err(snapshot_err)?;
                return Err(BackendError::MutationFailed(format!(
                    "{name}@{remote} has to be rebased to rest on \u{201c}{}\u{201d} as it is \
                     here, and {} cannot be rewritten: it is immutable here for a reason of its \
                     own (a tag, your immutable_heads(), or another branch that ends on it). \
                     {unchanged}",
                    base.name,
                    named(&commit)
                )));
            }
            if !onto.foreign.is_empty() {
                for id in &onto.foreign {
                    let theirs = tx.repo().store().get_commit(id).map_err(snapshot_err)?;
                    tx.repo_mut().record_abandoned_commit(&theirs);
                }
                pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
            }
            let stats = pollster::block_on(move_commits(
                tx.repo_mut(),
                &MoveCommitsLocation {
                    new_parent_ids: vec![base.tip.clone()],
                    new_child_ids: vec![],
                    target: MoveCommitsTarget::Roots(vec![onto.root.clone()]),
                },
                &RebaseOptions::default(),
            ))
            .map_err(mutation_err)?;
            pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
            // A change of theirs that comes out empty is in the base
            // already (it landed, or the user squashed it into another):
            // it is left out, not replayed. Only theirs: a change of the
            // user's own on top is the user's to drop.
            let mut left_out = 0;
            for id in &onto.theirs {
                let Some(RebasedCommit::Rewritten(new)) = stats.rebased_commits.get(id) else {
                    continue;
                };
                let old = repo.store().get_commit(id).map_err(snapshot_err)?;
                if commit_is_empty(tx.repo(), new) && !commit_is_empty(repo.as_ref(), &old) {
                    tx.repo_mut().record_abandoned_commit(new);
                    left_out += 1;
                }
            }
            if left_out > 0 {
                pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
            }
            // What is theirs now: from the bookmark down to the base. It
            // has to get there, by first parents, in no more steps than
            // there were changes: the result rests on the pull request's
            // own base or there is no result.
            let mut rebased: Vec<Commit> = Vec::new();
            let mut at = tx.repo().view().get_local_bookmark(symbol.name).as_normal().cloned();
            while let Some(id) = at.take().filter(|id| *id != base.tip) {
                if rebased.len() == onto.theirs.len() {
                    return Err(BackendError::MutationFailed(format!(
                        "{name}@{remote} did not come to rest on \u{201c}{}\u{201d}. {unchanged}",
                        base.name
                    )));
                }
                let commit = tx.repo().store().get_commit(&id).map_err(snapshot_err)?;
                at = commit.parent_ids().first().cloned();
                rebased.push(commit);
            }
            if rebased.is_empty() {
                return Err(BackendError::MutationFailed(format!(
                    "everything {name}@{remote} has is in \u{201c}{}\u{201d} already: there is \
                     nothing to take over",
                    base.name
                )));
            }
            // A change of theirs that the base or trunk has under the same
            // id, in another form, would be the same change twice.
            let in_base = RevsetExpression::commits(vec![base.tip.clone()])
                .ancestors()
                .union(
                    &resolve_revset_text(&workspace, tx.repo(), TRUNK_AND_ROOT)
                        .map_err(BackendError::RevsetInvalid)?
                        .ancestors(),
                );
            for commit in &rebased {
                if has_twin_in(tx.repo(), &in_base, commit)? {
                    // Named as it is on their branch: the copy made here
                    // goes with the transaction.
                    let mut theirs = named(commit);
                    for id in &onto.theirs {
                        let original = repo.store().get_commit(id).map_err(snapshot_err)?;
                        if original.change_id() == commit.change_id() {
                            theirs = named(&original);
                        }
                    }
                    return Err(BackendError::MutationFailed(format!(
                        "{name}@{remote} has a change that \u{201c}{}\u{201d} has already, in \
                         another form: {theirs}. Which of the two stands is yours to decide. \
                         {unchanged}",
                        base.name,
                    )));
                }
            }
            // jj leaves the commit a rewritten one sat on in view. Here
            // that is the earlier copy, which only their branch had
            // brought back into view: with their changes off it, it goes
            // out of view again, and what it sat on with it. Nothing is
            // rewritten for that, and a copy that another branch still
            // builds on is not a head and stays where it is.
            if let Some(left) = &onto.left {
                tx.repo_mut().remove_head(left);
            }
            moved = Some(Moved {
                rebased: rebased.len(),
                left_out,
                conflicts: rebased.iter().filter(|commit| commit.has_conflict()).count(),
            });
        }
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("take over {name}@{remote} (pull request #{number})"),
        )?;
        record.replace(staged).map_err(|err| {
            BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} is a bookmark here now, but whose branch it is could \
                 not be recorded ({err}). Undo the take-over: without the record, its pushes \
                 would not say that it was someone else's"
            ))
        })?;
        // The bookmark is where their changes are now: at the remote's
        // commit, or at its rebased copy.
        let at = new_repo
            .view()
            .get_local_bookmark(symbol.name)
            .as_normal()
            .cloned()
            .unwrap_or_else(|| head.clone());
        let summary = match (&onto, &moved) {
            (Some(onto), Some(moved)) => {
                let mut text = format!(
                    "Took over \u{201c}{name}\u{201d}: it is a bookmark here now, and nothing \
                     was pushed. {}, so its {} rebased onto \u{201c}{}\u{201d} as it is here, \
                     here only; the next Publish pushes that",
                    match &onto.why {
                        Why::EarlierCopy(change) => {
                            format!("It was built on an earlier copy of {change}")
                        }
                        Why::GoneOn => format!(
                            "\u{201c}{}\u{201d} has gone on since it was built",
                            base.name
                        ),
                        Why::OnTrunkAlready => {
                            "It carried a change that trunk has already".to_owned()
                        }
                    },
                    changes_were(moved.rebased, false),
                    base.name,
                );
                if moved.left_out > 0 {
                    text.push_str(&format!(
                        ". {} left out: \u{201c}{}\u{201d} holds {} already",
                        changes_were(moved.left_out, true),
                        base.name,
                        if moved.left_out == 1 { "it" } else { "them" },
                    ));
                }
                if moved.conflicts > 0 {
                    text.push_str(&format!(
                        ". {} left with conflicts: resolve {} before you publish",
                        changes_were(moved.conflicts, true),
                        if moved.conflicts == 1 { "it" } else { "them" },
                    ));
                }
                if !onto.carried.is_empty() {
                    let one = onto.carried.len() == 1;
                    text.push_str(&format!(
                        ". {} {} on it and {} rebased with it, here only",
                        name_list(&onto.carried),
                        if one { "sits" } else { "sit" },
                        if one { "was" } else { "were" },
                    ));
                }
                if !onto.foreign_branches.is_empty() {
                    let one = onto.foreign_branches.len() == 1;
                    text.push_str(&format!(
                        ". {} still {} on the commits this replaced, and {} left as {}",
                        name_list(&onto.foreign_branches),
                        if one { "builds" } else { "build" },
                        if one { "was" } else { "were" },
                        if one { "it is" } else { "they are" },
                    ));
                }
                text
            }
            _ => format!(
                "Took over \u{201c}{name}\u{201d}: it is a bookmark here now, at {}, and \
                 nothing was pushed",
                &head.hex()[..8]
            ),
        };
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(display_id_of(new_repo.as_ref(), &at)?),
        })
    }

    pub(super) fn give_back_branch_impl(
        &self,
        path: &Path,
        name: &str,
        remote: &str,
        number: u64,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let (name, remote) = (name.trim(), remote.trim());
        let record = LockedRecord::open(&workspace)?;
        let branches = record.read()?;
        let Some(entry) = branches
            .iter()
            .find(|entry| entry.bookmark == name && entry.remote == remote)
            .cloned()
        else {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} was not taken over here, so there is nothing to give \
                 back; to stop following a branch of your own, untrack it"
            )));
        };
        // The branch that is given back is the one that was asked for: a
        // branch name can be used again, for another pull request.
        if entry.number != number {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} was taken over for #{}, not for #{number}: there is \
                 nothing of #{number} to give back",
                entry.number
            )));
        }
        let symbol = validated_remote_symbol(repo.as_ref(), name, remote)?;
        let remote_ref = repo.view().get_remote_bookmark(symbol);
        let local = repo.view().get_local_bookmark(symbol.name);
        if remote_ref.state != RemoteRefState::Tracked || local.is_absent() {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} is no longer a bookmark here that tracks \
                 {name}@{remote}: there is nothing left to give back"
            )));
        }
        // What is here and not there would be left without a bookmark, as
        // a second copy of their changes. Giving back is for a branch
        // that is, here, what its remote has.
        if local != &remote_ref.target {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} is not what {remote} has for it: there are changes \
                 here that were not published, or commits there that were not brought in. \
                 Publish it and give it back then. To drop what was done here instead, undo \
                 it, or abandon the changes that are only here and point \u{201c}{name}\u{201d} \
                 back at {name}@{remote}"
            )));
        }
        let Some(head) = local.as_normal().cloned() else {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} is conflicted; repoint it first"
            )));
        };
        // A bookmark that another remote follows too would, removed here,
        // be a deletion waiting for the next push to that remote: of the
        // very branch this promises to leave alone.
        let mut also_follows: Vec<String> = repo
            .view()
            .all_remote_bookmarks()
            .filter(|(other, reference)| {
                other.name == symbol.name
                    && other.remote != symbol.remote
                    && other.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO
                    && reference.state == RemoteRefState::Tracked
                    && reference.target.is_present()
            })
            .map(|(other, _)| format!("{name}@{}", other.remote.as_str()))
            .collect();
        also_follows.sort();
        if !also_follows.is_empty() {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{name}\u{201d} follows {} too: given back, the next push there would \
                 delete that branch. Stop following it there first (jj bookmark untrack {})",
                name_list(&also_follows),
                also_follows.join(" ")
            )));
        }
        // Work of the user's own on top of it would be left resting on
        // someone else's branch, and jj would call it, and the stack under
        // it, immutable history of theirs. A bookmark of the user's is
        // such work, and so is a change without one. Two things may sit
        // there: another branch of someone else's, and a working copy
        // with nothing in it yet.
        let above = collect_all(
            RevsetExpression::commits(vec![head.clone()])
                .descendants()
                .minus(&RevsetExpression::commits(vec![head.clone()])),
            repo.as_ref(),
            || format!("more than {MAX_BRANCH_COMMITS} commits sit on \u{201c}{name}\u{201d}"),
        )?;
        let mut resting: Vec<String> = Vec::new();
        if !above.is_empty() {
            let theirs: HashSet<CommitId> = RevsetExpression::commits(above.clone())
                .intersection(&others_work_expression(&workspace, repo.as_ref())?)
                .evaluate(repo.as_ref())
                .map_err(snapshot_err)?
                .iter_blocking()
                .collect::<Result<_, _>>()
                .map_err(snapshot_err)?;
            let working_copies: HashSet<&CommitId> = repo.view().wc_commit_ids().values().collect();
            for id in &above {
                let bookmarks: Vec<String> = repo
                    .view()
                    .local_bookmarks_for_commit(id)
                    .map(|(other, _)| format!("\u{201c}{}\u{201d}", other.as_str()))
                    .collect();
                if !bookmarks.is_empty() {
                    resting.extend(bookmarks);
                    continue;
                }
                if theirs.contains(id) {
                    continue;
                }
                let commit = repo.store().get_commit(id).map_err(snapshot_err)?;
                let untouched = working_copies.contains(id)
                    && commit.description().is_empty()
                    && commit_is_empty(repo.as_ref(), &commit);
                if !untouched {
                    resting.push(short_change_id(repo.as_ref(), &commit));
                }
            }
            resting.sort();
            resting.dedup();
        }
        if !resting.is_empty() {
            return Err(BackendError::MutationFailed(format!(
                "{} of yours {} on \u{201c}{name}\u{201d}: given back, that work would rest on \
                 someone else's branch. Move it off first, or keep \u{201c}{name}\u{201d}",
                named_list(&resting),
                if resting.len() == 1 { "sits" } else { "sit" },
            )));
        }

        let left: Vec<TakenOver> = branches
            .into_iter()
            .filter(|kept| !(kept.bookmark == name && kept.remote == remote))
            .filter(|kept| on_its_remote(repo.view(), kept))
            .collect();
        let staged = record.stage(&left)?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().untrack_remote_bookmark(symbol);
        tx.repo_mut()
            .set_local_bookmark_target(symbol.name, RefTarget::absent());
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!(
                "give back {name}@{remote} (pull request #{})",
                entry.number
            ),
        )?;
        record.replace(staged)?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!(
                "Gave back \u{201c}{name}\u{201d}: it is no bookmark here any more, and \
                 {name}@{remote} is as it was"
            ),
            target_change: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal names the commits in the way. A long list is cut, and
    /// says how many more there are.
    #[test]
    fn a_long_list_of_commits_is_cut_and_counted() {
        let names: Vec<String> = (1..=7).map(|n| format!("c{n}")).collect();
        assert_eq!(named_list(&names[..2]), "c1, c2");
        assert_eq!(named_list(&names[..5]), "c1, c2, c3, c4, c5");
        assert_eq!(named_list(&names), "c1, c2, c3, c4, c5, and 2 more");
    }
}
