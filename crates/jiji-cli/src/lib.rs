//! First-class terminal host for Jiji's shared workflow engine.
mod args;
mod config;
mod demo;
mod desktop;
mod file;
mod gerrit;
mod mcp;
mod output;
mod remote;
mod review;
mod skill;
mod vcs;
mod watch;
mod web;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser};
use jiji_core::{JjBackend, RepoBackend, RepoSnapshot};
use jiji_forge::*;
use serde_json::json;

pub use args::Tool;
use args::{AuthCommand, Cli, Command, PrCommand, PublishArgs, TakeOverArgs, WriteArgs};
pub use config::ToolConfig;
pub use demo::{stack_demo, DemoChange, DemoReport, DemoState, DemoStep};
use output::Output;
pub use skill::mcp_configuration;
use vcs::LocalVcs;

#[derive(Debug)]
struct Error {
    code: &'static str,
    message: String,
    exit: i32,
}
type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            exit: 1,
        }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_argument",
            message: message.into(),
            exit: 2,
        }
    }
}
impl From<ForgeError> for Error {
    fn from(error: ForgeError) -> Self {
        Self::new(error.code(), error.to_string())
    }
}
impl From<jiji_core::BackendError> for Error {
    fn from(error: jiji_core::BackendError) -> Self {
        Self::new(error.code(), error.to_string())
    }
}
impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::new("io_failed", error.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::new("json_failed", error.to_string())
    }
}

fn same_program(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((a.metadata(), b.metadata()), (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(not(unix))]
    {
        matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
    }
}

/// The desktop binary and standalone executable enter the same parser and host.
pub fn run(args: impl IntoIterator<Item = OsString>) -> i32 {
    run_with_tool(args, |_, argv| {
        // An ordinary Launch Services open would return before the edit.
        let Some(desktop) = desktop_program() else {
            eprintln!("jiji: install jiji-desktop beside jiji or set JIJI_DESKTOP");
            return 2;
        };
        if std::env::current_exe().is_ok_and(|exe| same_program(&desktop, &exe)) {
            eprintln!("jiji: JIJI_DESKTOP must point at the desktop executable");
            return 2;
        }
        match std::process::Command::new(&desktop).args(argv).status() {
            Ok(status) => status.code().unwrap_or(2),
            Err(err) => {
                eprintln!(
                    "jiji: could not start {} ({err}). Set JIJI_DESKTOP to the desktop executable.",
                    desktop.display()
                );
                2
            }
        }
    })
}

/// Bundled builds host a blocking tool window in this process.
pub fn run_with_tool(
    args: impl IntoIterator<Item = OsString>,
    tool: impl FnOnce(Tool, &[OsString]) -> i32,
) -> i32 {
    let mut args: Vec<_> = args.into_iter().collect();
    // Accept the conventional two-path diff invocation. Never infer
    // permission to edit from a pair of paths, even if both are folders.
    if args.len() == 3
        && !args[1].to_string_lossy().starts_with('-')
        && Cli::command().find_subcommand(&args[1]).is_none()
        && Path::new(&args[1]).symlink_metadata().is_ok()
        && Path::new(&args[2]).symlink_metadata().is_ok()
    {
        args.splice(1..1, ["tool".into(), "diff".into(), "--".into()]);
    }
    // Preserve the installed launcher's `jiji .` / `jiji /path` interface.
    if args.len() == 2
        && !args[1].to_string_lossy().starts_with('-')
        && Cli::command().find_subcommand(&args[1]).is_none()
        && Path::new(&args[1]).exists()
    {
        args.insert(1, "open".into());
    }
    let json_errors = args.iter().any(|arg| arg == "--json");
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            if json_errors && code != 0 {
                let _ = writeln!(
                    io::stderr(),
                    "{}",
                    json!({"error": {"code": "invalid_argument", "message": error.to_string()}})
                );
            } else {
                let _ = error.print();
            }
            return code;
        }
    };
    if let Some(Command::Tool(request)) = cli.command {
        return tool(request, &args[1..]);
    }
    // All stdout belongs to the protocol, even on setup failure.
    let mut output = Output { json: cli.json };
    match execute(cli, &mut output) {
        Ok(exit) => exit,
        Err(error) => {
            if output.json {
                let _ = writeln!(
                    io::stderr(),
                    "{}",
                    json!({"error": {"code": error.code, "message": error.message}})
                );
            } else {
                let _ = writeln!(io::stderr(), "jiji: {}", output::clean(&error.message));
            }
            error.exit
        }
    }
}

fn execute(cli: Cli, out: &mut Output) -> Result<i32> {
    let command = cli.command.unwrap_or(Command::Open { path: None });
    if let Command::Demo = command {
        return demo::run(out);
    }
    if let Command::Remote(action) = command {
        return remote::execute(action, out);
    }
    if let Command::Config { target, program } = command {
        let config = target.snippet(&program).map_err(Error::usage)?;
        out.emit(&json!({"target": target.name(), "config": config}), config)?;
        return Ok(0);
    }
    if let Command::Skill { install_to } = command {
        return skill::run(install_to.as_deref(), out);
    }
    if let Command::Open { path } = command {
        return open_app(path.as_deref().unwrap_or(&cli.repo), out);
    }
    if let Command::Clone {
        source,
        destination,
    } = command
    {
        use jiji_core::checkout::{clone_into, suggested_name};
        let destination = destination
            .or_else(|| suggested_name(&source).map(PathBuf::from))
            .ok_or_else(|| Error::usage("Supply a destination folder."))?;
        let path = clone_into(
            &JjBackend::default(),
            &source,
            &destination,
            std::env::var("JIJI_OFFLINE").as_deref() != Ok("1"),
            &std::sync::atomic::AtomicBool::new(false),
        )?;
        out.emit(
            &json!({"path": path}),
            format!("Cloned into {}", output::clean(&path.to_string_lossy())),
        )?;
        return Ok(0);
    }
    if let Command::Auth { command, host } = command {
        return auth(
            &KeychainTokenStore::new(host.to_ascii_lowercase()),
            command,
            out,
        );
    }
    let path = repo_root(&cli.repo)?;
    let vcs = LocalVcs {
        backend: JjBackend::default(),
        path,
    };
    match command {
        Command::Overview {
            reviews,
            agent,
            more,
            attention,
            filter,
        } => {
            let snapshot = vcs.backend.graph_snapshot(
                &vcs.path,
                Some(&jiji_core::snapshot::SnapshotView::Workstreams),
                more,
                false,
            )?;
            let mut lanes = jiji_core::overview::lanes(&snapshot);
            let query = filter.unwrap_or_default().to_lowercase();
            lanes.retain(|lane| {
                (!attention || !lane.attention.is_empty() || lane.behind > 0)
                    && (query.is_empty()
                        || query
                            .split_whitespace()
                            .all(|q| lane.search_text().contains(q)))
            });
            if reviews {
                use jiji_core::review::Actor;
                let actor = agent.map(Actor::Agent).unwrap_or(Actor::Human);
                review::summarize_lanes(&vcs, &snapshot, &mut lanes, &actor.name()?)?;
            }
            let mut text = String::new();
            for lane in &lanes {
                let mut status = lane.attention.join(", ");
                if lane.behind > 0 {
                    status.push_str(&format!("  {} behind", lane.behind));
                }
                let workspaces = lane
                    .workspaces
                    .iter()
                    .map(|w| format!("{}@", w.name))
                    .collect::<Vec<_>>()
                    .join(" ");
                text.push_str(&format!(
                    "{}  {}  {}\n",
                    output::clean(&lane.title),
                    output::clean(&workspaces),
                    status
                ));
                for n in &lane.changes {
                    text.push_str(&format!(
                        "  {}  {}  {}\n",
                        n.id,
                        output::clean(&n.title),
                        output::clean(&n.bookmarks.join(" "))
                    ));
                    if let Some(r) = &n.review {
                        text.push_str(&format!(
                            "    {} · {}/{} reviewed · {} changed · {} missing · \
                             {} open {} ({} stale)\n",
                            r.actor,
                            r.reviewed,
                            r.files,
                            r.outdated,
                            r.missing,
                            r.open_notes,
                            if r.open_notes == 1 { "note" } else { "notes" },
                            r.stale_notes,
                        ));
                        if let Some(path) = &r.next_path {
                            text.push_str(&format!("    next  {}\n", output::clean(path)));
                        }
                    }
                }
                for base in &lane.base {
                    text.push_str(&format!(
                        "  base {}  {}\n",
                        base.commit_id,
                        output::clean(&base.title)
                    ));
                }
            }
            if lanes.is_empty() {
                text.push_str("No matching workstreams.\n");
            }
            if snapshot.truncated {
                text.push_str("More history available with --more.\n");
            }
            out.emit(&json!({"lanes":lanes,"truncated":snapshot.truncated,"trunk":snapshot.trunk_bookmark}),text)?;
            Ok(0)
        }
        Command::CheckRemote { remote } => {
            let checked = vcs
                .backend
                .check_remotes(&vcs.path, (!remote.is_empty()).then_some(remote.as_slice()))?;
            let mut text = String::new();
            for check in &checked {
                text.push_str(&format!(
                    "{}  {} new, {} moved, {} deleted\n",
                    output::clean(&check.remote),
                    check.added.len(),
                    check.moved.len(),
                    check.removed.len()
                ));
                for (symbol, branches) in [
                    ("+", &check.added),
                    ("~", &check.moved),
                    ("-", &check.removed),
                ] {
                    for branch in branches {
                        text.push_str(&format!("  {symbol} {}\n", output::clean(branch)));
                    }
                }
            }
            out.emit(&checked, text)?;
            Ok(0)
        }
        Command::Gerrit(args) => gerrit::execute(&vcs, args, out),
        Command::File(args) => file::execute(&vcs, args, out),
        Command::Desktop(nav) => {
            let state = desktop::send(&vcs, nav)?;
            out.emit(
                &state,
                format!("{}\n", serde_json::to_string_pretty(&state)?),
            )?;
            Ok(0)
        }
        Command::Mcp(args) => mcp::serve(&vcs, args),
        Command::Review(args) => review::execute(&vcs, args, out),
        Command::Web(args) => web::execute(&vcs, args, out),
        Command::Hide {
            revision,
            stack,
            dry_run,
        } => {
            let _lock = if dry_run {
                None
            } else {
                Some(MutationLock::acquire(&vcs.path)?)
            };
            let result = vcs.backend.hide(&vcs.path, &revision, stack, dry_run)?;
            let verb = if dry_run { "Would hide" } else { "Hidden" };
            let mut text = format!("{verb} {} change(s)\n", result.changes.len());
            for change in &result.changes {
                text.push_str(&format!(
                    "  {} {}\n",
                    &change.change_id[..12],
                    output::clean(&change.description)
                ));
            }
            text.push_str(&format!("Recover with: jiji unhide {}\n", &result.id[..12]));
            out.emit(&json!({"dryRun": dry_run, "entry": result}), text)?;
            Ok(0)
        }
        Command::Unhide { id, dry_run } => {
            let _lock = if dry_run {
                None
            } else {
                Some(MutationLock::acquire(&vcs.path)?)
            };
            let result = vcs.backend.unhide(&vcs.path, &id, dry_run)?;
            let verb = if dry_run { "Would restore" } else { "Restored" };
            out.emit(
                &json!({"dryRun": dry_run, "entry": result}),
                format!(
                    "{verb} {} change(s); use jj edit {} to work on them\n",
                    result.changes.len(),
                    &result.id[..12]
                ),
            )?;
            Ok(0)
        }
        Command::Hidden => {
            let entries = vcs.backend.hidden(&vcs.path)?;
            let mut text = String::new();
            for entry in &entries {
                text.push_str(&format!(
                    "{}  {} change(s)  {}\n",
                    &entry.id[..12],
                    entry.changes.len(),
                    output::clean(&entry.changes[0].description)
                ));
            }
            if entries.is_empty() {
                text.push_str("No hidden changes.\n");
            }
            out.emit(&json!({"entries": entries}), text)?;
            Ok(0)
        }
        Command::Stacks {
            all,
            search,
            offline,
        } => {
            let snapshot = vcs.read_snapshot()?;
            let forge = read_forge(&snapshot, offline)?;
            let mut stacks = discover_stacks(&snapshot, forge.as_ref().map(|f| &f.prs));
            let local_count = stacks.iter().filter(|s| s.pr_count == 0).count();
            let has_published = stacks.iter().any(|s| s.pr_count > 0);
            let query = search.as_deref().unwrap_or("").to_lowercase();
            stacks.retain(|s| {
                (all || !has_published || s.pr_count > 0 || !query.is_empty())
                    && s.search_text.contains(&query)
            });
            let hidden = if all || !query.is_empty() || !has_published {
                0
            } else {
                local_count
            };
            let warnings = snapshot_warnings(&snapshot);
            out.emit(
                &json!({"repoPath": snapshot.repo_path, "trunk": snapshot.trunk_bookmark,
                "stacks": stacks, "localHidden": hidden, "warnings": warnings}),
                output::stacks(&snapshot.repo_name, &stacks, hidden, &warnings),
            )?;
            Ok(0)
        }
        Command::Status { head, offline } => {
            let snapshot = vcs.read_snapshot()?;
            let forge = read_forge(&snapshot, offline)?;
            let stacks = discover_stacks(&snapshot, forge.as_ref().map(|f| &f.prs));
            let stack = select_stack(&stacks, head.as_deref())?;
            let plan = match (&forge, &stack.head_bookmark) {
                (Some(f), Some(head)) if stack.submit_head.is_some() && stack.pr_count > 0 => {
                    Some(f.land_plan(&snapshot, head, &vcs, &LandOptions::default())?)
                }
                _ => None,
            };
            let mut text = output::stack_detail(&stack);
            if let Some(plan) = &plan {
                text.push_str(&output::land_plan(plan));
            }
            let warnings = snapshot_warnings(&snapshot);
            for warning in &warnings {
                text.push_str(&format!("\nNote: {warning}\n"));
            }
            out.emit(
                &json!({"stack": stack, "plan": plan, "warnings": warnings}),
                text,
            )?;
            Ok(0)
        }
        Command::Publish(args) => publish(&vcs, args, out),
        Command::Ready(args) => readiness(&vcs, args, PrReadiness::ReadyForReview, out),
        Command::Draft(args) => readiness(&vcs, args, PrReadiness::Draft, out),
        Command::Land(args) => {
            let _lock = if args.write.dry_run {
                None
            } else {
                Some(MutationLock::acquire(&vcs.path)?)
            };
            let snapshot = planning_snapshot(&vcs, args.write.dry_run)?;
            let forge = ForgeContext::connect(&snapshot)?;
            let head = resolve_head(&snapshot, &forge.prs, args.write.head.as_deref())?;
            let head = require_bookmark(head)?;
            let plan = forge.land_plan(
                &snapshot,
                &head,
                &vcs,
                &args.rules.apply(LandOptions::default()),
            )?;
            out.preflight(&output::land_plan(&plan))?;
            let side = forge.land_side();
            let outcome = execute_if_ready(args.write.dry_run, !plan.blockers.is_empty(), || {
                execute_land(&plan, &vcs, &*side)
            })?;
            let mut text = String::new();
            if let Some(outcome) = &outcome {
                text.push_str(&output::land_outcome(outcome));
            } else {
                text.push_str(&output::land_waiting(&plan));
            }
            let exit = outcome
                .as_ref()
                .map(|o| if o.failed { 1 } else { 0 })
                .unwrap_or(if plan.blockers.is_empty() { 0 } else { 3 });
            out.emit(&json!({"plan": plan, "outcome": outcome}), text)?;
            Ok(exit)
        }
        Command::Watch(args) => watch::run(&vcs, args, out),
        Command::Ship(args) => ship(&vcs, args, out),
        Command::TakeOver(args) => take_over(&vcs, args, out),
        Command::GiveBack(args) => give_back(&vcs, args, out),
        Command::Jobs { state_file } => {
            let (state_file, records) = watch::saved_jobs(&vcs.path, state_file.as_deref())?;
            let mut text = format!("Saved auto-land jobs · {}\n", state_file.display());
            if records.is_empty() {
                text.push_str("  No saved jobs.\n");
            }
            for record in &records {
                text.push_str(&output::job(&record.state));
            }
            out.emit(&json!({"stateFile": state_file, "records": records}), text)?;
            Ok(0)
        }
        Command::Pr { command } => pr(&vcs, command, out),
        Command::Skill { .. }
        | Command::Demo
        | Command::Config { .. }
        | Command::Clone { .. }
        | Command::Open { .. }
        | Command::Auth { .. }
        | Command::Remote(_)
        | Command::Tool(_) => {
            unreachable!()
        }
    }
}

fn repo_root(path: &Path) -> Result<PathBuf> {
    let path = jiji_core::canonicalize_path(path)
        .map_err(|err| Error::new("path_missing", format!("{}: {err}", path.display())))?;
    jiji_core::backend::enclosing_repo_root(&path)
        .filter(|root| root.join(".jj").is_dir())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            Error::new(
                "not_a_jj_repo",
                format!("{} is not inside a jj repository", path.display()),
            )
        })
}

/// Only write commands snapshot the working copy. A dry run never imports,
/// fetches, or records local changes as a side effect of reading its plan.
fn planning_snapshot(vcs: &LocalVcs, dry_run: bool) -> Result<RepoSnapshot> {
    Ok(if dry_run {
        vcs.read_snapshot()?
    } else {
        vcs.backend.refresh(&vcs.path)?
    })
}

struct ForgeContext {
    repo: ForgeRepo,
    client: Box<dyn client::ForgeClient>,
    prs: RepoPrState,
}
impl AutoLandPrs for ForgeContext {
    fn open_prs(&self) -> std::result::Result<RepoPrState, ForgeError> {
        self.client.open_prs(&self.repo)
    }
}

impl ForgeContext {
    fn connect(snapshot: &RepoSnapshot) -> Result<Self> {
        let repo = detect_forge_repo(
            snapshot
                .git_remotes
                .iter()
                .map(|r| (r.name.as_str(), r.url.as_str())),
        )
        .ok_or_else(no_forge_remote)?;
        require_online()?;
        let token =
            resolve_token(&KeychainTokenStore::new(&repo.host))?.ok_or_else(|| repo.no_token())?;
        let client = client::connect(Some(&repo), &token.token)?;
        let prs = client.open_prs(&repo)?;
        Ok(Self { repo, client, prs })
    }
    fn land_side(&self) -> Box<dyn LandForge + '_> {
        self.client.land(&self.repo)
    }
    fn land_plan(
        &self,
        snapshot: &RepoSnapshot,
        head: &str,
        vcs: &LocalVcs,
        options: &LandOptions,
    ) -> Result<LandPlan> {
        Ok(plan_land(
            snapshot,
            &self.prs,
            &self.repo,
            head,
            &*self.land_side(),
            vcs,
            options,
        )?)
    }
}

fn read_forge(snapshot: &RepoSnapshot, offline: bool) -> Result<Option<ForgeContext>> {
    if offline
        || std::env::var("JIJI_OFFLINE").as_deref() == Ok("1")
        || detect_forge_repo(
            snapshot
                .git_remotes
                .iter()
                .map(|r| (r.name.as_str(), r.url.as_str())),
        )
        .is_none()
    {
        return Ok(None);
    }
    ForgeContext::connect(snapshot).map(Some)
}

fn snapshot_warnings(snapshot: &RepoSnapshot) -> Vec<String> {
    let mut warnings = Vec::new();
    if snapshot.truncated {
        warnings.push("Local history is truncated; some stacks may be incomplete.".into());
    }
    warnings
}

fn select_stack(stacks: &[PublishStack], head: Option<&str>) -> Result<PublishStack> {
    if let Some(head) = head.filter(|h| *h != "@") {
        if let Some(stack) = stacks.iter().find(|s| {
            s.key == head
                || s.head_bookmark.as_deref() == Some(head)
                || s.head_change.as_deref() == Some(head)
        }) {
            return Ok(stack.clone());
        }
        if let Some(stack) = stacks.iter().find_map(|s| s.through_bookmark(head)) {
            return Ok(stack);
        }
        let matches: Vec<_> = stacks
            .iter()
            .filter(|s| {
                s.head_change
                    .as_deref()
                    .is_some_and(|id| id.starts_with(head))
            })
            .collect();
        if matches.len() == 1 {
            return Ok(matches[0].clone());
        }
        return Err(Error::usage(format!(
            "No unique stack matches {head:?}. Run `jiji stacks --all` and specify its head."
        )));
    }
    let active: Vec<_> = stacks.iter().filter(|s| s.is_active).collect();
    if active.len() == 1 {
        return Ok(active[0].clone());
    }
    if stacks.len() == 1 {
        return Ok(stacks[0].clone());
    }
    Err(Error::usage(
        "No unique current stack. Run `jiji stacks --all` and specify a head bookmark.",
    ))
}

fn resolve_head(
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    requested: Option<&str>,
) -> Result<SubmitHead> {
    if let Some(head) = requested.filter(|h| *h != "@") {
        if snapshot
            .bookmarks
            .iter()
            .any(|b| b.name == head && b.is_local && !b.is_trunk)
        {
            return Ok(SubmitHead::Bookmark { name: head.into() });
        }
        let matches: Vec<_> = snapshot
            .nodes
            .iter()
            .filter(|n| n.id.starts_with(head) || n.change_id.starts_with(head))
            .collect();
        if matches.len() == 1 {
            return Ok(SubmitHead::Change {
                change: matches[0].id.clone(),
            });
        }
        return Err(Error::usage(format!(
            "No unique local bookmark or change matches {head:?}. Run `jiji stacks --all`."
        )));
    }
    select_stack(&discover_stacks(snapshot, Some(prs)), None)?
        .submit_head
        .clone()
        .ok_or_else(|| {
            Error::usage(
                "This stack is only on the remote. Fetch its head with `jiji pr fetch NUMBER` first.",
            )
        })
}

fn require_bookmark(head: SubmitHead) -> Result<String> {
    match head {
        SubmitHead::Bookmark { name } => Ok(name),
        SubmitHead::Change { .. } => Err(Error::usage("Landing needs a published bookmark. Run `jiji publish` first, or specify its bookmark.")),
    }
}

fn head_change(snapshot: &RepoSnapshot, head: &SubmitHead) -> Result<String> {
    match head {
        SubmitHead::Change { change } => Ok(change.clone()),
        SubmitHead::Bookmark { name } => snapshot
            .bookmarks
            .iter()
            .find(|b| b.name == *name && b.is_local)
            .map(|b| b.target.clone())
            .ok_or_else(|| Error::usage(format!("Bookmark {name} is no longer local"))),
    }
}

/// Central execution gate used by all plan commands: blocked and dry-run
/// plans can never reach a writer, including when they contain actions.
fn execute_if_ready<T>(
    dry_run: bool,
    blocked: bool,
    execute: impl FnOnce() -> std::result::Result<T, ForgeError>,
) -> Result<Option<T>> {
    if dry_run || blocked {
        Ok(None)
    } else {
        Ok(Some(execute()?))
    }
}

fn publish(vcs: &LocalVcs, args: PublishArgs, out: &mut Output) -> Result<i32> {
    let PublishArgs {
        per_change,
        branches,
        write: args,
        draft,
        stack,
        no_stack,
    } = args;
    let mut options = publish_options(
        draft,
        stack,
        no_stack,
        prefs::link_new_stacks(&prefs::data_dir()),
    );
    options.per_change = per_change;
    for value in branches {
        let Some((id, name)) = value
            .split_once('=')
            .filter(|(id, name)| !id.is_empty() && !name.is_empty())
        else {
            return Err(Error::usage(
                "Use --branch CHANGE=NAME with an ID from the preview.",
            ));
        };
        if options
            .branch_names
            .insert(id.to_owned(), name.to_owned())
            .is_some()
        {
            return Err(Error::usage(format!("More than one branch name for {id}.")));
        }
    }
    let _lock = if args.dry_run {
        None
    } else {
        Some(MutationLock::acquire(&vcs.path)?)
    };
    let snapshot = planning_snapshot(vcs, args.dry_run)?;
    let forge = ForgeContext::connect(&snapshot)?;
    let head = resolve_head(&snapshot, &forge.prs, args.head.as_deref())?;
    let template = vcs
        .backend
        .trunk_text_file(&vcs.path, &pr_template_candidates())?
        .map(|(path, text)| PrTemplate { path, text });
    let side = forge.client.publishing(&forge.repo);
    let plan = plan_submit(
        &snapshot,
        &forge.prs,
        &forge.repo,
        &head,
        &*side,
        template.as_ref(),
        &options,
    )?;
    out.preflight(&output::submit_plan(&plan))?;
    let outcome = execute_if_ready(args.dry_run, !plan.blockers.is_empty(), || {
        execute_submit(&plan, vcs, &*side)
    })?;
    let mut text = String::new();
    if let Some(outcome) = &outcome {
        text.push_str(&output::submit_outcome(&plan, outcome));
    }
    let exit = outcome
        .as_ref()
        .map(|o| if o.failed { 1 } else { 0 })
        .unwrap_or(if plan.blockers.is_empty() { 0 } else { 3 });
    out.emit(&json!({"plan": plan, "outcome": outcome}), text)?;
    Ok(exit)
}

/// Take over someone else's pull request, named by its number or by its
/// branch. The plan is printed first and says what it means; nothing is
/// pushed.
fn take_over(vcs: &LocalVcs, args: TakeOverArgs, out: &mut Output) -> Result<i32> {
    let target = TakeOverTarget::parse(&args.target);
    let _lock = if args.dry_run {
        None
    } else {
        Some(MutationLock::acquire(&vcs.path)?)
    };
    let snapshot = planning_snapshot(vcs, args.dry_run)?;
    let forge = ForgeContext::connect(&snapshot)?;
    let pr = match &target {
        // Asked for by number, so that one that is closed or merged is
        // told as that.
        TakeOverTarget::Number(number) => forge.client.pr(&forge.repo, *number)?,
        TakeOverTarget::Branch(branch) => {
            pr_of_branch(&forge.prs, &forge.repo.owner, branch).map_err(Error::usage)?
        }
    };
    let plan = plan_take_over(&snapshot, &forge.repo, &pr, &forge.prs.report.prs);
    out.preflight(&output::take_over_plan(&plan))?;
    let outcome = execute_if_ready(args.dry_run, !plan.blockers.is_empty(), || {
        execute_take_over(&plan, vcs)
    })?;
    finish_take_over(&plan, outcome, out)
}

/// The open pull request that `take-over BRANCH` means: this repository's
/// own for that branch, or else a fork's of that name, so that the plan
/// can say why that one cannot be taken. One branch can be the head of
/// two pull requests, on two bases; which of them is meant is the user's
/// to say, by number. An error is the message for the user.
pub(crate) fn pr_of_branch(
    prs: &RepoPrState,
    owner: &str,
    branch: &str,
) -> std::result::Result<jiji_forge::PrSummary, String> {
    let of_this_repository: Vec<&jiji_forge::PrSummary> = prs
        .report
        .prs
        .iter()
        .filter(|pr| pr.head_branch == branch)
        .filter(|pr| {
            pr.head_owner
                .as_deref()
                .is_some_and(|head| head.eq_ignore_ascii_case(owner))
        })
        .collect();
    if let [one, another, ..] = of_this_repository.as_slice() {
        return Err(format!(
            "The branch {branch} has more than one open pull request ({} and {}); name the \
             one to take over by its number",
            one.by_author(),
            another.by_author()
        ));
    }
    prs.by_branch
        .get(branch)
        .or_else(|| prs.report.prs.iter().find(|pr| pr.head_branch == branch))
        .cloned()
        .ok_or_else(|| {
            format!("No open pull request has the branch {branch}; name it by its number")
        })
}

/// When GitHub is configured, check for branch reuse before giving back.
fn give_back(vcs: &LocalVcs, args: TakeOverArgs, out: &mut Output) -> Result<i32> {
    let target = TakeOverTarget::parse(&args.target);
    let _lock = if args.dry_run {
        None
    } else {
        Some(MutationLock::acquire(&vcs.path)?)
    };
    let snapshot = planning_snapshot(vcs, args.dry_run)?;
    let open = read_forge(&snapshot, false)?
        .map(|forge| forge.prs.report.prs)
        .unwrap_or_default();
    let plan = plan_give_back(&snapshot, &open, &target)?;
    out.preflight(&output::take_over_plan(&plan))?;
    let outcome = execute_if_ready(args.dry_run, !plan.blockers.is_empty(), || {
        execute_take_over(&plan, vcs)
    })?;
    finish_take_over(&plan, outcome, out)
}

fn finish_take_over(
    plan: &TakeOverPlan,
    outcome: Option<TakeOverOutcome>,
    out: &mut Output,
) -> Result<i32> {
    let mut text = String::new();
    if let Some(outcome) = &outcome {
        text.push_str(&output::take_over_outcome(outcome));
    }
    let exit = outcome
        .as_ref()
        .map(|o| if o.failed { 1 } else { 0 })
        .unwrap_or(if plan.blockers.is_empty() { 0 } else { 3 });
    out.emit(&json!({"plan": plan, "outcome": outcome}), text)?;
    Ok(exit)
}

/// What `--stack` and `--no-stack` ask of a publish, under the setting
/// that links new stacks as GitHub stacks (the app's Settings keep it, and
/// the command reads it from the app's preferences). Either flag is this
/// publish's own choice and wins over the setting; without one, the
/// setting decides.
fn publish_options(
    draft: bool,
    stack: bool,
    no_stack: bool,
    link_new_stacks: bool,
) -> SubmitOptions {
    SubmitOptions {
        draft,
        stack: match (stack, no_stack) {
            (true, _) => StackLink::Link,
            (_, true) => StackLink::Unlink,
            _ => StackLink::Follow,
        },
        ..Default::default()
    }
    .under_setting(link_new_stacks)
}

/// Flip the draft flag on a stack's PRs. Only GitHub changes: no snapshot
/// refresh, push, retarget, or text update.
fn readiness(
    vcs: &LocalVcs,
    args: WriteArgs,
    target: PrReadiness,
    out: &mut Output,
) -> Result<i32> {
    let _lock = if args.dry_run {
        None
    } else {
        Some(MutationLock::acquire(&vcs.path)?)
    };
    let snapshot = vcs.read_snapshot()?;
    let forge = ForgeContext::connect(&snapshot)?;
    let stacks = discover_stacks(&snapshot, Some(&forge.prs));
    let plan = plan_readiness(&select_stack(&stacks, args.head.as_deref())?, target);
    plan.check_heads(&forge.repo, &forge.prs)?;
    out.preflight(&output::readiness_plan(&plan))?;
    let side = forge.client.publishing(&forge.repo);
    let outcome = execute_if_ready(args.dry_run, !plan.blockers.is_empty(), || {
        execute_readiness(&plan, &*side)
    })?;
    let mut text = String::new();
    if let Some(outcome) = &outcome {
        text.push_str(&output::readiness_outcome(outcome));
    }
    let exit = outcome
        .as_ref()
        .map(|o| if o.failed { 1 } else { 0 })
        .unwrap_or(if plan.blockers.is_empty() { 0 } else { 3 });
    out.emit(&json!({"plan": plan, "outcome": outcome}), text)?;
    Ok(exit)
}

fn ship(vcs: &LocalVcs, args: WriteArgs, out: &mut Output) -> Result<i32> {
    let _lock = if args.dry_run {
        None
    } else {
        Some(MutationLock::acquire(&vcs.path)?)
    };
    let mut snapshot = planning_snapshot(vcs, args.dry_run)?;
    let forge = match read_forge(&snapshot, false) {
        Err(error) if error.code == "no_token" => None,
        result => result?,
    };
    let empty = RepoPrState::new(
        PrStateReport {
            prs: vec![],
            truncated: false,
        },
        "",
    );
    let head = resolve_head(
        &snapshot,
        forge.as_ref().map(|f| &f.prs).unwrap_or(&empty),
        args.head.as_deref(),
    )?;
    let change = head_change(&snapshot, &head)?;
    let (target, repo) = jiji_forge::ship_target(&snapshot.git_remotes)
        .ok_or_else(|| Error::usage("This repository has no git remote to ship to"))?;
    let target = target.clone();
    if !args.dry_run {
        LandVcs::git_fetch(vcs, &target.name)?;
        snapshot = vcs.read_snapshot()?;
        if !snapshot.git_remotes.contains(&target) {
            return Err(Error::usage(
                "The ship destination changed while fetching, try again",
            ));
        }
    }
    let mut plan = plan_ship(
        &snapshot,
        forge.as_ref().map(|f| &f.prs),
        &target.name,
        &change,
    )?;
    if args.dry_run {
        plan.warnings.push(
            "Dry run uses the last fetched trunk. Execution fetches and replans before shipping."
                .into(),
        );
    }
    if let (Some(repo), None) = (repo, &forge) {
        plan.warnings
            .push(jiji_forge::unverified_ship(repo.provider));
    }
    out.preflight(&output::ship_plan(&plan))?;
    // GitHub, for a plan that finishes pull requests. A plan made without
    // it has none to finish.
    let side = forge.as_ref().map(|f| f.client.publishing(&f.repo));
    let outcome = execute_if_ready(args.dry_run, !plan.blockers.is_empty(), || {
        execute_ship(
            &plan,
            vcs,
            side.as_deref().map(|side| side as &dyn ShipForge),
        )
    })?;
    let mut text = String::new();
    if let Some(outcome) = &outcome {
        text.push_str(&output::ship_outcome(outcome));
    }
    let exit = outcome
        .as_ref()
        .map(|o| if o.failed { 1 } else { 0 })
        .unwrap_or(if plan.blockers.is_empty() { 0 } else { 3 });
    out.emit(&json!({"plan": plan, "outcome": outcome}), text)?;
    Ok(exit)
}

fn pr(vcs: &LocalVcs, command: PrCommand, out: &mut Output) -> Result<i32> {
    if let PrCommand::Checkout {
        request,
        destination,
        name,
        remote,
        head,
        dry_run,
    } = command
    {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let network = std::env::var("JIJI_OFFLINE").as_deref() != Ok("1");
        let plan = vcs.backend.preview_request(
            &vcs.path,
            &request,
            remote.as_deref(),
            network,
            &cancel,
        )?;
        if head.as_ref().is_some_and(|id| id != &plan.head) {
            return Err(jiji_core::BackendError::StalePreview.into());
        }
        let workspace = name.as_deref().unwrap_or(&plan.suggested_name);
        let path = std::path::absolute(destination.as_deref().unwrap_or(&plan.destination))?;
        let summary = if dry_run {
            format!("Would create workspace {workspace} at {}", path.display())
        } else {
            let _lock = MutationLock::acquire(&vcs.path)?;
            let result = vcs
                .backend
                .checkout_request(&vcs.path, &plan, workspace, &path, network, &cancel)?;
            format!("{} at {}", result.summary, path.display())
        };
        let mut text = format!(
            "{} {}\n{}\n{}\n",
            output::clean(&plan.remote),
            plan.reference,
            plan.head,
            output::clean(&summary)
        );
        for existing in &plan.existing {
            text.push_str(&format!(
                "Also checked out at {}\n",
                output::clean(&existing.to_string_lossy())
            ));
        }
        out.emit(
            &json!({"plan":plan,"workspace":workspace,"path":path,"dry_run":dry_run}),
            text,
        )?;
        return Ok(0);
    }
    let snapshot = vcs.read_snapshot()?;
    let forge = ForgeContext::connect(&snapshot)?;
    let number = match &command {
        PrCommand::List | PrCommand::Checkout { .. } => None,
        PrCommand::Show { number }
        | PrCommand::Fetch { number, .. }
        | PrCommand::Rerun { number, .. } => Some(*number),
    };
    if number == Some(0) {
        return Err(Error::usage("PR numbers must be positive"));
    }
    if let PrCommand::List = command {
        let mut text = format!(
            "{}/{} · open pull requests\n",
            forge.repo.owner, forge.repo.name
        );
        for pr in &forge.prs.report.prs {
            text.push_str(&output::pr_row(pr));
        }
        out.emit(&forge.prs.report, text)?;
        return Ok(0);
    }
    let number = number.unwrap();
    let pr = forge.client.pr(&forge.repo, number)?;
    match command {
        PrCommand::Show { .. } => out.emit(
            &pr,
            format!(
                "{}  {} → {}\n  {}\n",
                output::pr_row(&pr),
                pr.head_branch,
                pr.base_branch,
                pr.url
            ),
        )?,
        PrCommand::Fetch {
            bookmark, dry_run, ..
        } => {
            let bookmark = bookmark.unwrap_or_else(|| format!("review/pr-{number}"));
            if snapshot
                .bookmarks
                .iter()
                .any(|b| b.name == bookmark && b.is_local)
            {
                return Err(Error::usage(format!(
                    "Local bookmark {bookmark} already exists; choose --bookmark NAME"
                )));
            }
            let outcome = if dry_run {
                None
            } else {
                let _lock = MutationLock::acquire(&vcs.path)?;
                Some(
                    vcs.backend
                        .fetch_pr_head(&vcs.path, &forge.repo.remote, number, &bookmark)?,
                )
            };
            let text = outcome
                .as_ref()
                .map(|o| format!("{}\n", o.summary))
                .unwrap_or_else(|| {
                    format!(
                        "Fetch #{} into {} from {}\n",
                        number, bookmark, forge.repo.remote
                    )
                });
            out.emit(
                &json!({"pr": pr, "bookmark": bookmark, "outcome": outcome}),
                text,
            )?;
        }
        PrCommand::Rerun { dry_run, .. } => {
            if forge.repo.provider != ForgeProvider::GitHub {
                return Err(Error::usage(format!("Retry jobs on {}.", pr.url)));
            }
            let report = if dry_run {
                None
            } else {
                Some(forge.client.rerun_failed_ci(&forge.repo, &pr.head_commit)?)
            };
            let text = match &report {
                Some(r) => {
                    let mut text = format!(
                        "#{} · {} restarted\n",
                        pr.number,
                        output::count(r.rerun.len(), "workflow run")
                    );
                    for run in &r.rerun {
                        text.push_str(&format!("  ✓ {}\n", output::clean(run)));
                    }
                    for refused in &r.refused {
                        text.push_str(&format!("  Refused: {}\n", output::clean(refused)));
                    }
                    text
                }
                None => format!(
                    "Rerun failed Actions runs for #{} at {}\n",
                    pr.number, pr.head_commit
                ),
            };
            let exit = if report.as_ref().is_some_and(|r| !r.refused.is_empty()) {
                1
            } else {
                0
            };
            out.emit(&json!({"pr": pr, "report": report}), text)?;
            return Ok(exit);
        }
        PrCommand::List | PrCommand::Checkout { .. } => unreachable!(),
    }
    Ok(0)
}

fn require_online() -> Result<()> {
    if std::env::var("JIJI_OFFLINE").as_deref() == Ok("1") {
        return Err(Error::usage("Forge access is disabled by JIJI_OFFLINE=1."));
    }
    Ok(())
}

fn auth(store: &dyn TokenStore, command: AuthCommand, out: &mut Output) -> Result<i32> {
    let host = store.host().to_owned();
    let provider = ForgeProvider::for_host(&host).ok_or_else(|| {
        Error::usage("Use github.com, gitlab.com, codeberg.org or origin.cursor.com.")
    })?;
    if !matches!(command, AuthCommand::Logout) {
        require_online()?;
    }
    let repo = ForgeRepo {
        host: host.clone(),
        provider,
        remote: String::new(),
        owner: String::new(),
        name: String::new(),
    };
    match command {
        AuthCommand::Status => {
            let Some(token) = resolve_token(store)? else {
                out.emit(
                    &ForgeAuth {
                        source: None,
                        login: None,
                    },
                    format!("Not connected to {host}. {}\n", provider.login_help()),
                )?;
                return Ok(1);
            };
            let login = client::connect(Some(&repo), &token.token)?.viewer()?;
            out.emit(
                &ForgeAuth {
                    source: Some(token.source),
                    login: Some(login.clone()),
                },
                format!(
                    "Connected to {host} as {login} via {}\n",
                    token.source.description()
                ),
            )?;
        }
        AuthCommand::Login { .. } => {
            if io::stdin().is_terminal() {
                return Err(Error::usage("Pass the token on stdin from a pipe or file."));
            }
            let mut token = String::new();
            io::stdin().take(65_537).read_to_string(&mut token)?;
            if token.trim().is_empty() || token.len() > 65_536 {
                return Err(Error::usage("Expected a forge token on stdin"));
            }
            let login = client::connect(Some(&repo), token.trim())?.viewer()?;
            store.set(token.trim())?;
            out.emit(
                &ForgeAuth {
                    source: Some(TokenSource::Keychain),
                    login: Some(login.clone()),
                },
                format!("Connected to {host} as {login}. Token stored in the system keychain.\n"),
            )?;
        }
        AuthCommand::Logout => {
            store.delete()?;
            out.emit(&json!({"removed": "keychain"}), "Removed Jiji's keychain token. Environment and CLI tokens are managed externally.\n")?;
        }
    }
    Ok(0)
}

fn desktop_program() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("JIJI_DESKTOP") {
        return Some(path.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name(format!("jiji-desktop{}", std::env::consts::EXE_SUFFIX));
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if cfg!(target_os = "macos") {
        Some("/Applications/Jiji.app/Contents/MacOS/jiji-desktop".into())
    } else {
        jiji_core::process::executable("jiji-desktop").ok()
    }
}

fn open_app(path: &Path, out: &mut Output) -> Result<i32> {
    let path = jiji_core::canonicalize_path(path)?;
    let directory = if path.is_file() {
        path.parent().unwrap()
    } else {
        &path
    };
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .args(["-b", "com.lauf.jiji"])
            .arg(directory)
            .status()?;
        if !status.success() {
            return Err(Error::new(
                "open_failed",
                "Could not open Jiji.app. Install the desktop app first.",
            ));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        use jiji_core::control::{self, Action, Request};
        use std::process::{Command, Stdio};
        // Reuse an opt-in instance. Only a missing listener should trigger
        // a second launch. A live instance can refuse a request.
        let connected = if directory.join(".jj").is_dir() {
            match control::request(
                &jiji_forge::prefs::data_dir(),
                Request {
                    root: directory.to_owned(),
                    action: Action::Open,
                },
            ) {
                Ok(Ok(_)) => true,
                Ok(Err(message)) => return Err(Error::new("open_failed", message)),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    false
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            false
        };
        if !connected {
            // A single path can contain the platform's path-list separator.
            Command::new(desktop_program().ok_or_else(|| Error::new("open_failed", "Install jiji-desktop beside jiji or set JIJI_DESKTOP."))?)
                .env("JIJI_OPEN_PATH", directory)
                .env_remove("JIJI_OPEN")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| Error::new("open_failed",
                    format!("Could not start jiji-desktop ({e}). Install it beside jiji or set JIJI_DESKTOP.")))?;
        }
    }
    if out.json {
        out.emit(&json!({"opened": directory}), "")?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
