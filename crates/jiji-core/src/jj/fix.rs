//! Reuse jj-lib's tree traversal and rewrite semantics. Run tools outside
//! the repository write lock and publish only if the inputs still match.
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::AsyncReadExt as _;
use jj_lib::backend::FileId;
use jj_lib::fileset::FilesetExpression;
use jj_lib::fix::{self, FileFixer, FileToFix, FixError, RegionsToFormat};
use jj_lib::matchers::Matcher;

use super::*;
use crate::formatting::{Failure, Plan, Report, Tool};
use crate::process;

const LIMIT: usize = 16 * 1024 * 1024;
const MAX_FAILURES: usize = 100;

struct Config<'a> {
    tools: Vec<(&'a str, &'a Tool, Box<dyn Matcher>)>,
    any: Box<dyn Matcher>,
}

fn compile<'a>(workspace: &Workspace, plan: &'a Plan) -> Result<Config<'a>, BackendError> {
    let converter = RepoPathUiConverter::Fs {
        cwd: plan.workspace.clone(),
        base: plan.workspace.clone(),
    };
    let ctx = FilesetParseContext {
        aliases_map: &fileset_aliases(workspace.settings()),
        path_converter: &converter,
    };
    let mut tools = Vec::new();
    let mut all = Vec::new();
    for (name, tool) in &plan.tools {
        let invalid =
            |reason: &str| BackendError::ConfigInvalid(format!("fix.tools.{name}: {reason}"));
        if tool.command.first().is_none_or(|s| s.trim().is_empty()) {
            return Err(invalid("Expected a non-empty command array."));
        }
        if tool.run_tool_if_zero_line_ranges.is_some()
            && tool.ranges().is_none_or(|args| args.is_empty())
        {
            return Err(invalid(
                "run-tool-if-zero-line-ranges requires line-range-args.",
            ));
        }
        let set = FilesetExpression::union_all(
            tool.patterns
                .iter()
                .map(|pattern| {
                    fileset::parse_maybe_bare(&mut FilesetDiagnostics::new(), pattern, &ctx)
                        .map_err(|e| invalid(&e.to_string()))
                })
                .collect::<Result<_, _>>()?,
        );
        tools.push((name.as_str(), tool, set.to_matcher()));
        all.push(set);
    }
    Ok(Config {
        tools,
        any: FilesetExpression::union_all(all).to_matcher(),
    })
}

pub(super) fn preview(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    changes: &[String],
) -> Result<Plan, BackendError> {
    if changes.is_empty() {
        return Err(mutation_err("Select at least one change to format."));
    }
    let mut commits = Vec::new();
    for id in changes {
        let commit = resolve_change_commit_for_mutation(repo, id)?;
        commits.push(commit.id().clone());
    }
    commits.sort();
    commits.dedup();
    let affected = RevsetExpression::commits(commits.clone()).descendants();
    let immutable = immutable_heads_expression(workspace, repo.as_ref())?
        .union(&RevsetExpression::root())
        .ancestors();
    if let Some(id) = collect_revset(affected.intersection(&immutable), repo.as_ref(), 1)?.first() {
        return Err(BackendError::ImmutableChange(id.hex()[..12].to_owned()));
    }
    let settings = workspace.settings();
    let mut tools: BTreeMap<String, Tool> = match settings.get("fix.tools") {
        Ok(tools) => tools,
        Err(ConfigGetError::NotFound { .. }) => BTreeMap::new(),
        Err(e) => return Err(BackendError::ConfigInvalid(e.to_string())),
    };
    tools.retain(|_, t| t.enabled != Some(false) && !t.patterns.is_empty());
    if tools.is_empty() {
        return Err(BackendError::ConfigInvalid(
            "Add an enabled tool with patterns in [fix.tools] in your jj config.".into(),
        ));
    }
    let plan = Plan {
        workspace: workspace.workspace_root().to_owned(),
        operation: repo.op_id().hex(),
        commits: commits.iter().map(|id| id.hex()).collect(),
        affected: affected
            .evaluate(repo.as_ref())
            .map_err(snapshot_err)?
            .iter_blocking()
            .try_fold(0, |count, entry| entry.map(|_| count + 1))
            .map_err(snapshot_err)?,
        tools,
        aliases: settings
            .get::<BTreeMap<String, String>>("fileset-aliases")
            .unwrap_or_default(),
    };
    compile(workspace, &plan)?;
    Ok(plan)
}

fn validated(
    backend: &JjBackend,
    path: &Path,
    plan: &Plan,
) -> Result<(RepoWriteGuard, Workspace, Arc<ReadonlyRepo>), BackendError> {
    let state = backend.begin_mutation(path, None)?;
    if state.2.op_id().hex() != plan.operation
        || preview(&state.1, &state.2, &plan.commits)? != *plan
    {
        return Err(BackendError::StalePreview);
    }
    Ok(state)
}

pub(super) fn apply(
    backend: &JjBackend,
    path: &Path,
    plan: &Plan,
    cancel: &AtomicBool,
) -> Result<Report, BackendError> {
    let (guard, mut workspace, repo) = validated(backend, path, plan)?;
    drop(guard);
    let config = compile(&workspace, plan)?;
    let roots = plan
        .commits
        .iter()
        .map(|id| resolve_change_commit_for_mutation(&repo, id).map(|c| c.id().clone()))
        .collect::<Result<_, _>>()?;
    let mut fixer = Runner {
        config: &config,
        root: &plan.workspace,
        cancel,
        changed: 0,
        failed: 0,
        failures: Vec::new(),
    };
    let mut tx = repo.start_transaction();
    let result = pollster::block_on(fix::fix_files(
        roots,
        config.any.as_ref(),
        false,
        tx.repo_mut(),
        &mut fixer,
    ))
    .map_err(mutation_err)?;
    let checked = result.num_checked_commits as usize;
    let fixed = result.num_fixed_commits as usize;
    let failed = fixer.failed;
    let noun = if checked == 1 { "commit" } else { "commits" };
    let mut summary = if fixed == 0 {
        format!("Checked {checked} {noun}. No files changed.")
    } else {
        format!("Formatted {fixed} of {checked} {noun}")
    };
    if failed > 0 {
        let noun = if failed == 1 {
            "file version"
        } else {
            "file versions"
        };
        summary.push_str(&format!("  ·  {failed} {noun} failed"));
    }
    // The second load checks the live operation under the write lock.
    // Checkout must use the original store shared by the transaction,
    // even when a newly opened store has exactly the same tree ids.
    let (_guard, _, _) = validated(backend, path, plan)?;
    if cancel.load(Ordering::Acquire) {
        return Err(mutation_err("Cancelled. No formatter output was applied."));
    }
    let operation_id = if fixed == 0 {
        None
    } else {
        let updated = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("fix files in {fixed} commits"),
        )?;
        Some(short_operation_id(updated.op_id()))
    };
    Ok(Report {
        outcome: MutationOutcome {
            operation_id,
            summary,
            target_change: None,
        },
        checked_commits: checked,
        fixed_commits: fixed,
        changed_versions: fixer.changed,
        failed_versions: failed,
        failures: fixer.failures,
    })
}

struct Runner<'a> {
    config: &'a Config<'a>,
    root: &'a Path,
    cancel: &'a AtomicBool,
    changed: usize,
    failed: usize,
    failures: Vec<Failure>,
}

// Use deterministic work batches. A wide change should never start
// hundreds of processes, even on a many-core machine.
impl FileFixer for Runner<'_> {
    fn fix_files<'b>(
        &mut self,
        store: &Store,
        files: &'b HashSet<FileToFix>,
    ) -> Result<HashMap<&'b FileToFix, FileId>, FixError> {
        let mut files = files.iter().collect::<Vec<_>>();
        files.sort_by(|a, b| {
            (&a.repo_path, &a.file_id, &a.base_file_id).cmp(&(
                &b.repo_path,
                &b.file_id,
                &b.base_file_id,
            ))
        });
        let workers = std::thread::available_parallelism()
            .map_or(2, usize::from)
            .min(4)
            .min(files.len());
        let mut output = HashMap::new();
        let runner = &*self;
        let results = std::thread::scope(|scope| {
            let handles = (0..workers)
                .map(|start| {
                    let batch = files.iter().copied().skip(start).step_by(workers);
                    scope.spawn(move || {
                        let mut results = Vec::new();
                        for file in batch {
                            if runner.cancel.load(Ordering::Acquire) {
                                break;
                            }
                            if let Some(result) = pollster::block_on(runner.one(store, file))? {
                                results.push((file, result));
                            }
                        }
                        Ok::<_, FixError>(results)
                    })
                })
                .collect::<Vec<_>>();
            let mut results = Vec::new();
            for handle in handles {
                results.extend(
                    handle
                        .join()
                        .map_err(|_| std::io::Error::other("Formatter worker stopped."))??,
                );
            }
            Ok::<_, FixError>(results)
        })?;
        if self.cancel.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Cancelled. No formatter output was applied.",
            )
            .into());
        }
        for (file, result) in results {
            match result {
                Ok(id) => {
                    output.insert(file, id);
                }
                Err(error) => {
                    self.failed += 1;
                    if self.failures.len() < MAX_FAILURES {
                        self.failures.push(error);
                    }
                }
            }
        }
        self.failures.sort();
        self.changed = output.len();
        Ok(output)
    }
}

async fn read(store: &Store, path: &RepoPath, id: &FileId) -> Result<Vec<u8>, FixError> {
    let mut bytes = Vec::new();
    store
        .read_file(path, id)
        .await?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

impl Runner<'_> {
    async fn one(
        &self,
        store: &Store,
        file: &FileToFix,
    ) -> Result<Option<Result<FileId, Failure>>, FixError> {
        let path = &file.repo_path;
        let original = read(store, path, &file.file_id).await?;
        if original.len() > LIMIT {
            return Ok(Some(Err(Failure {
                path: path.as_internal_file_string().into(),
                tool: "Formatter".into(),
                reason: "Input exceeds 16 MiB.".into(),
            })));
        }
        let mut bytes = original.clone();
        let mut base = None;
        for &(name, tool, ref matcher) in &self.config.tools {
            if !matcher.matches(path) {
                continue;
            }
            let failed = |reason: String| {
                Ok(Some(Err(Failure {
                    path: path.as_internal_file_string().to_owned(),
                    tool: name.to_owned(),
                    reason,
                })))
            };
            let expand = |arg: &str| {
                expand(
                    arg,
                    &self.root.to_string_lossy(),
                    path.as_internal_file_string(),
                    None,
                )
            };
            let program = expand(&tool.command[0]);
            let mut argv = tool
                .command
                .iter()
                .skip(1)
                .map(|s| expand(s))
                .collect::<Vec<_>>();
            if let Some(args) = tool.ranges().filter(|args| !args.is_empty()) {
                if base.is_none() {
                    base = Some(match &file.base_file_id {
                        Some(id) => read(store, path, id).await?,
                        None => Vec::new(),
                    });
                }
                let base = base.as_deref().unwrap();
                if base.len() > LIMIT {
                    return failed("Base exceeds 16 MiB.".into());
                }
                let RegionsToFormat::LineRanges(ranges) = fix::compute_changed_ranges(base, &bytes);
                if ranges.is_empty() && !tool.run_tool_if_zero_line_ranges.unwrap_or(false) {
                    continue;
                }
                for range in ranges {
                    argv.extend(args.iter().map(|s| {
                        self::expand(
                            s,
                            &self.root.to_string_lossy(),
                            path.as_internal_file_string(),
                            Some((range.first, range.last)),
                        )
                    }));
                }
            }
            let mut cmd = if Path::new(&program).is_absolute() {
                Command::new(program)
            } else if Path::new(&program).components().count() > 1 {
                Command::new(self.root.join(&program))
            } else {
                match process::executable(&program) {
                    Ok(exe) => Command::new(exe),
                    Err(e) => return failed(e.to_string()),
                }
            };
            cmd.current_dir(self.root).args(argv);
            let output = match process::run(
                &mut cmd,
                Some(bytes),
                LIMIT,
                Duration::from_secs(60),
                self.cancel,
            ) {
                Ok(out) => out,
                Err(e) => return failed(e.to_string()),
            };
            if let Some(reason) = output.stopped {
                return failed(reason.into());
            }
            if !output.status.success() {
                return failed(format!(
                    "{}  {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                        .trim()
                        .chars()
                        .take(500)
                        .collect::<String>()
                ));
            }
            if output.truncated {
                return failed("Incomplete output or exceeded 16 MiB.".into());
            }
            bytes = output.stdout;
        }
        if bytes == original {
            return Ok(None);
        }
        Ok(Some(Ok(store
            .write_file(path, &mut bytes.as_slice())
            .await?)))
    }
}

/// Substitute complete variables once. Neither filenames nor root paths
/// are reinterpreted as templates or shell syntax.
fn expand(input: &str, root: &str, path: &str, range: Option<(usize, usize)>) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some((head, tail)) = rest.split_once('$') {
        out.push_str(head);
        let end = tail
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(tail.len());
        let (name, next) = tail.split_at(end);
        match (name, range) {
            ("path", _) => out.push_str(path),
            ("root", _) => out.push_str(root),
            ("first", Some((first, _))) => out.push_str(&first.to_string()),
            ("last", Some((_, last))) => out.push_str(&last.to_string()),
            _ => {
                out.push('$');
                out.push_str(name);
            }
        }
        rest = next;
    }
    out.push_str(rest);
    out
}
