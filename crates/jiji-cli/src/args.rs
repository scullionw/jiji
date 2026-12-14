use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use jiji_forge::{LandOptions, MergeMethod};

#[derive(Debug, Parser)]
#[command(
    name = "jiji",
    bin_name = "jiji",
    version,
    about = "Manage local changes and publish, review, and land Jujutsu PR stacks",
    after_help = "HEAD defaults to the current stack. Use --dry-run to inspect a write command.\nAuthentication uses the same keychain, environment, or forge CLI token as the app.\nWith no command, or with a bare path, opens the desktop app."
)]
pub struct Cli {
    /// Repository directory (also accepts a nested directory or file)
    #[arg(short = 'R', long, global = true, default_value = ".")]
    pub repo: PathBuf,
    /// Emit JSON; watch emits one JSON event per line
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Walk through a two-PR stack and failed checks on a disposable local Git remote
    Demo,
    /// Run the SSH workspace helper on standard input and output
    #[command(subcommand)]
    Remote(crate::remote::Remote),
    /// List recorded workstreams, bases, workspaces and changes needing attention
    Overview {
        /// Include this many more mutable changes beyond the first 500
        #[arg(long, default_value_t = 0)]
        more: usize,
        /// Show only lanes with conflicts, stale state, missing descriptions or work behind trunk
        #[arg(long)]
        attention: bool,
        /// Read local review progress for each matching change at the recorded operation
        #[arg(long)]
        reviews: bool,
        /// Show marks from a named agent with --reviews (default is the human reviewer)
        #[arg(long, requires = "reviews")]
        agent: Option<String>,
        /// Match a title, id, workspace, base, bookmark or status
        filter: Option<String>,
    },
    /// Clone a Git repository into a new colocated jj workspace
    Clone {
        /// HTTPS, SSH or a local Git folder
        source: String,
        /// A new folder (defaults to the repository name)
        destination: Option<PathBuf>,
    },
    /// Compare remote branches with the last import without fetching or snapshotting
    CheckRemote {
        /// Restrict to one or more configured remotes
        #[arg(long)]
        remote: Vec<String>,
    },
    /// Upload to Gerrit or update a local change from a patch set
    #[command(subcommand)]
    Gerrit(crate::gerrit::Gerrit),
    /// Follow file history or compare a path across revisions
    #[command(subcommand)]
    File(crate::file::File),
    /// Serve review, diff and workspace tools over MCP stdio for this repository
    Mcp(crate::mcp::Args),
    /// Print the bundled Jiji Review agent skill or install a new copy
    Skill {
        /// Parent skills folder. Creates jiji-review, refuses existing entries
        #[arg(long)]
        install_to: Option<PathBuf>,
    },
    /// Navigate this workspace in the running Jiji desktop
    #[command(subcommand)]
    Desktop(crate::desktop::Navigation),
    /// Print tool definitions for jj or Git without changing your settings
    Config {
        /// Configuration file format
        #[arg(value_enum, default_value = "jj")]
        target: crate::ToolConfig,
        /// Executable to use, for example an absolute path to jiji-desktop
        #[arg(long, default_value = "jiji")]
        program: String,
    },
    /// Open a blocking comparison or editor from jj or Git
    #[command(subcommand)]
    Tool(Tool),
    /// Review local files and hunks across rewrites, offline
    Review(crate::review::Args),
    /// Export an offline browser review or import its local feedback
    #[command(subcommand)]
    Web(crate::web::Command),
    /// Put a change aside, out of ordinary jj and Git history
    #[command(
        after_help = "Operation history and reflogs still permit explicit recovery. After jj util gc,\nrepeat hide with the saved ID to remove any regenerated Git retention refs."
    )]
    Hide {
        /// Change ID, bookmark, or revset (defaults to the working copy)
        #[arg(default_value = "@")]
        revision: String,
        /// Hide the revision's mutable ancestors through the selected head
        #[arg(long)]
        stack: bool,
        /// Inspect the selection without recording edits or changing the repository
        #[arg(long)]
        dry_run: bool,
    },
    /// Restore a hidden change or stack using any saved change ID prefix
    Unhide {
        /// Saved change or commit ID (unambiguous prefixes are accepted)
        id: String,
        /// Preview recovery without changing the repository
        #[arg(long)]
        dry_run: bool,
    },
    /// List changes and stacks put aside with jiji hide
    Hidden,
    /// List published stacks, including stacks made with jjpr
    Stacks {
        /// Include local, unpublished work (shown automatically if none are published)
        #[arg(long)]
        all: bool,
        /// Match a title, bookmark, or PR number
        #[arg(long)]
        search: Option<String>,
        /// Read local stacks without contacting a forge
        #[arg(long)]
        offline: bool,
    },
    /// Show a stack in landing order and its current landing readiness
    #[command(visible_alias = "stack")]
    Status {
        head: Option<String>,
        /// Read local stack structure without contacting a forge
        #[arg(long)]
        offline: bool,
    },
    /// Push a stack and create or update its pull requests
    #[command(visible_alias = "submit")]
    Publish(PublishArgs),
    /// Mark a stack's draft PRs ready for review; nothing is pushed
    Ready(WriteArgs),
    /// Convert a stack's open PRs back to drafts; nothing is pushed
    Draft(WriteArgs),
    /// Land one round: merge or hand off, then reconcile what merged
    Land(LandArgs),
    /// Auto-land a stack until finished; Ctrl-C stops at the next safe point
    #[command(visible_alias = "auto-land")]
    Watch(WatchArgs),
    /// Ship local changes directly to trunk without opening pull requests
    Ship(WriteArgs),
    /// Take over someone else's pull request: its branch becomes a bookmark here, in your stack
    #[command(
        name = "take-over",
        after_help = "Nothing is pushed. From then on Publish pushes the branch with your stack and Land merges\nits pull request. Each push goes through only if the branch is where the last fetch saw it,\nso a commit its author pushes afterwards is never overwritten. The pull request stays its\nauthor's on GitHub. jiji give-back hands it back."
    )]
    TakeOver(TakeOverArgs),
    /// Give back a pull request you took over: its branch stops being a bookmark here
    #[command(
        name = "give-back",
        after_help = "The branch on the remote is not touched and nothing is pushed. Refused while the bookmark\nhas changes that were not published, or while work of your own sits on it."
    )]
    GiveBack(TakeOverArgs),
    /// Inspect saved desktop and CLI auto-land jobs for this workspace
    Jobs {
        #[arg(long)]
        state_file: Option<PathBuf>,
    },
    /// Browse pull requests, fetch one locally, or rerun its failed checks
    Pr {
        #[command(subcommand)]
        command: PrCommand,
    },
    /// Inspect or manage a shared forge connection
    Auth {
        /// github.com, gitlab.com, codeberg.org or origin.cursor.com
        #[arg(long, default_value = "github.com", global = true)]
        host: String,
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Open this repository in the desktop app
    Open { path: Option<PathBuf> },
}

#[derive(Debug, Args)]
pub struct WriteArgs {
    /// Stack head; defaults to the current stack
    pub head: Option<String>,
    /// Print the plan without changing local or remote state
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct TakeOverArgs {
    /// Pull request number (9 or #9), or its branch name
    pub target: String,
    /// Print the plan without changing anything
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct PublishArgs {
    /// Open a dependent request for every nonempty change in the linear stack
    #[arg(long)]
    pub per_change: bool,
    /// Choose a new branch name by change ID (repeat for more changes)
    #[arg(long = "branch", value_name = "CHANGE=NAME", requires = "per_change")]
    pub branches: Vec<String>,
    #[command(flatten)]
    pub write: WriteArgs,
    /// Open new PRs as drafts; existing PRs keep their state (see `jiji draft`)
    #[arg(long)]
    pub draft: bool,
    /// Link the stack's PRs as a GitHub stack; later publishes keep it in step
    #[arg(long, conflicts_with = "no_stack")]
    pub stack: bool,
    /// Dissolve the GitHub stack; the PRs stay as a plain chain
    #[arg(long, conflicts_with = "stack")]
    pub no_stack: bool,
}

#[derive(Debug, Args)]
pub struct LandArgs {
    #[command(flatten)]
    pub write: WriteArgs,
    #[command(flatten)]
    pub rules: Rules,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Method {
    Auto,
    Squash,
    Rebase,
    Merge,
}

#[derive(Debug, Default, Args)]
pub struct Rules {
    /// Override GitHub's automatically selected merge method
    #[arg(long, value_enum)]
    pub method: Option<Method>,
    /// Attempt direct merges past checks, reviews, and merge queues (requires permission)
    #[arg(long, conflicts_with = "no_bypass")]
    pub bypass: bool,
    /// Turn off a bypass saved in a resumed watch
    #[arg(long, conflicts_with = "bypass")]
    pub no_bypass: bool,
}

impl Rules {
    pub fn apply(&self, mut saved: LandOptions) -> LandOptions {
        if let Some(method) = self.method {
            saved.method = match method {
                Method::Auto => None,
                Method::Squash => Some(MergeMethod::Squash),
                Method::Rebase => Some(MergeMethod::Rebase),
                Method::Merge => Some(MergeMethod::Merge),
            };
        }
        if self.bypass {
            saved.bypass = true;
        }
        if self.no_bypass {
            saved.bypass = false;
        }
        saved
    }
}

#[derive(Debug, Args)]
pub struct WatchArgs {
    #[command(flatten)]
    pub land: LandArgs,
    /// Resume the saved job for this stack, preserving its progress and merge rules
    #[arg(long)]
    pub resume: bool,
    /// Use a separate job file instead of the desktop and CLI store
    #[arg(long)]
    pub state_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum PrCommand {
    /// Preview or create an isolated workspace on a PR or merge request head
    Checkout {
        /// A URL, PR number or !NUMBER for a merge request
        request: String,
        /// New folder (defaults to a sibling of the current workspace)
        destination: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        remote: Option<String>,
        /// Refuse a different head from the one shown by --dry-run
        #[arg(long)]
        head: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// List open pull requests
    List,
    /// Show a pull request, including closed or merged PRs
    Show {
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        number: u64,
    },
    /// Fetch a pull request into a local review bookmark
    Fetch {
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        number: u64,
        #[arg(long)]
        bookmark: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Rerun failed GitHub Actions runs for this PR's current head
    Rerun {
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        number: u64,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Show the token source and connected account
    Status,
    /// Validate a token from stdin and store it in the system keychain
    Login {
        #[arg(long, required = true)]
        with_token: bool,
    },
    /// Remove Jiji's keychain token (environment and CLI tokens are managed externally)
    Logout,
}

#[derive(Debug, Subcommand)]
pub enum Tool {
    /// Compare two directories or files read-only
    Diff { left: PathBuf, right: PathBuf },
    /// Keep selected edits in jj's temporary right tree for split or diffedit
    Split { left: PathBuf, right: PathBuf },
    /// Resolve one three-way conflict into a separate output file
    Merge {
        base: PathBuf,
        left: PathBuf,
        right: PathBuf,
        output: PathBuf,
        /// Display path used for syntax highlighting
        #[arg(long)]
        path: Option<String>,
    },
}
