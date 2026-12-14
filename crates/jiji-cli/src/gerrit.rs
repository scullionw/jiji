//! Explicit Gerrit actions. Preview a pinned local stack, then recheck
//! every advertised patch set before a write.
use crate::output::{clean, Output};
use crate::{LocalVcs, Result};
use jiji_core::{
    gerrit::{Action, Request},
    RepoBackend,
};
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Select the tip to upload or the single local change to update
    #[arg(short = 'r', long, default_value = "@")]
    revision: String,
    /// Configured Git remote
    #[arg(long)]
    remote: Option<String>,
    /// Branch on which the changes will land
    #[arg(long)]
    branch: Option<String>,
    /// Inspect recorded state. Update may fetch objects without moving refs
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, clap::Subcommand)]
pub enum Gerrit {
    /// Preview or send a linear stack with jj gerrit upload
    Upload {
        #[command(flatten)]
        args: Args,
        /// Retry an unverified first upload after confirming no change exists on Gerrit
        #[arg(long)]
        retry_unverified: bool,
    },
    /// Apply a verified patch set to a local change and rebase descendants
    Update {
        #[command(flatten)]
        args: Args,
        /// Associate an existing Gerrit change by number, after checking Change-Id
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        number: Option<u64>,
        /// Require this exact remote patch set
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        patch_set: Option<u64>,
        /// Replace local edits made since upload after checking the preview
        #[arg(long)]
        replace_local: bool,
    },
}

pub(super) fn execute(vcs: &LocalVcs, command: Gerrit, out: &mut Output) -> Result<i32> {
    let (args, action, version, replace, retry) = match command {
        Gerrit::Upload {
            args,
            retry_unverified,
        } => (args, Action::Upload, None, false, retry_unverified),
        Gerrit::Update {
            args,
            number,
            patch_set,
            replace_local,
        } => (
            args,
            Action::Update { number },
            patch_set,
            replace_local,
            false,
        ),
    };
    let _lock = if args.dry_run {
        None
    } else {
        let guard = jiji_forge::MutationLock::acquire(&vcs.path)?;
        vcs.backend.refresh(&vcs.path)?;
        Some(guard)
    };
    let network = std::env::var("JIJI_OFFLINE").as_deref() != Ok("1");
    let cancel = AtomicBool::new(false);
    let data = jiji_forge::prefs::data_dir();
    let request = Request {
        revision: args.revision,
        remote: args.remote,
        branch: args.branch,
        action,
    };
    let mut plan = vcs
        .backend
        .preview_gerrit(&vcs.path, &data, &request, network, &cancel)?;
    let mut text = format!(
        "Gerrit {} → {}\n",
        clean(&plan.target.remote),
        clean(&plan.target.branch)
    );
    for c in &plan.changes {
        let status = match (&c.known, &c.latest) {
            (Some(known), Some(now)) if known != now => format!(
                "change {} · patch set {} → {}",
                now.number, known.version, now.version
            ),
            (_, Some(now)) => format!("change {} · patch set {}", now.number, now.version),
            _ => "first upload here".into(),
        };
        let _ = writeln!(
            text,
            "  {} {}  {}  ({status})",
            &c.change[..8],
            &c.commit[..12],
            clean(&c.title)
        );
        let _ = writeln!(text, "    {}", clean(&c.gerrit_id));
        if let Some(url) = &c.link {
            let _ = writeln!(text, "    {}", clean(url));
        }
    }
    if let Some(incoming) = &plan.incoming {
        let local = &plan.changes[0];
        let _ = writeln!(
            text,
            "Incoming · {} · {} descendants to rebase",
            clean(incoming.description.lines().next().unwrap_or_default()),
            incoming.descendants
        );
        for path in &incoming.paths {
            let _ = writeln!(text, "  {}", clean(path));
        }
        if incoming.more_paths > 0 {
            let _ = writeln!(text, "  … {} more", incoming.more_paths);
        }
        if let Some(expected) = version {
            if local.latest.as_ref().map(|p| p.version) != Some(expected) {
                plan.blockers.push(format!(
                    "Gerrit no longer advertises patch set {expected} as latest."
                ));
            }
        }
        if incoming.replaces_local && !replace && !args.dry_run {
            plan.blockers
                .push("Check --dry-run, then pass --replace-local to replace local edits.".into());
        }
    }
    if plan.unverified_first_upload && !retry {
        plan.blockers.push(
            "After checking that no review exists for each unverified Change-Id, pass --retry-unverified.".into()
        );
    }
    if plan.up_to_date {
        text.push_str("Already up to date.\n");
    }
    for warning in &plan.warnings {
        let _ = writeln!(text, "Warning · {}", clean(warning));
    }
    for blocker in &plan.blockers {
        let _ = writeln!(text, "Blocked · {}", clean(blocker));
    }
    out.preflight(&text)?;
    let mut result = String::new();
    let mut exit = if plan.blockers.is_empty() { 0 } else { 3 };
    let outcome = if !args.dry_run && exit == 0 && !plan.up_to_date {
        let done = vcs
            .backend
            .run_gerrit(&vcs.path, &data, &plan, network, &cancel)?;
        let _ = writeln!(result, "{}", clean(&done.summary));
        for url in &done.links {
            let _ = writeln!(result, "{}", clean(url));
        }
        for warning in &done.warnings {
            exit = 1;
            let _ = writeln!(result, "Warning · {}", clean(warning));
        }
        Some(done)
    } else {
        None
    };
    out.emit(&serde_json::json!({"plan":plan,"outcome":outcome}), result)?;
    Ok(exit)
}
