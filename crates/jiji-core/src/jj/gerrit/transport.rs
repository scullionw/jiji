use super::*;
use std::time::Duration;

fn shard(n: u64) -> String {
    format!("refs/changes/{:02}/{n}/", n % 100)
}

/// One advertisement reads the entire known stack. Ignore metadata refs
/// and compare numeric patch-set versions (10 is newer than 9).
fn parse_refs(text: &str, expected: &BTreeSet<u64>) -> Result<BTreeMap<u64, Patch>> {
    let mut latest: BTreeMap<u64, Patch> = BTreeMap::new();
    for line in text.lines() {
        let (oid, name) = line
            .split_once('\t')
            .ok_or_else(|| mutation_err("Malformed Git ref."))?;
        let Some((parent, version)) = name.rsplit_once('/') else {
            continue;
        };
        let Ok(version) = version.parse::<u64>() else {
            continue;
        };
        let Some(number) = parent
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if version == 0
            || !expected.contains(&number)
            || name != format!("{}{version}", shard(number))
        {
            continue;
        }
        if !matches!(oid.len(), 40 | 64) || CommitId::try_from_hex(oid).is_none() {
            return Err(mutation_err("Invalid Gerrit patch-set commit."));
        }
        let patch = Patch {
            number,
            version,
            commit: oid.to_ascii_lowercase(),
        };
        if let Some(old) = latest.get(&number) {
            if old.version == version && old != &patch {
                return Err(mutation_err("Ambiguous Gerrit patch set."));
            }
            if old.version >= version {
                continue;
            }
        }
        latest.insert(number, patch);
    }
    Ok(latest)
}

pub(super) fn advertised(
    git: &Git,
    target: &Target,
    numbers: BTreeSet<u64>,
    cancel: &AtomicBool,
) -> Result<BTreeMap<u64, Patch>> {
    if numbers.is_empty() {
        return Ok(BTreeMap::new());
    }
    if numbers.len() > 256 || numbers.contains(&0) {
        return Err(mutation_err("Select between 1 and 256 Gerrit changes."));
    }
    let patterns: Vec<_> = numbers.iter().map(|n| format!("{}*", shard(*n))).collect();
    let mut args = vec!["ls-remote", "--refs", "--", target.remote.as_str()];
    args.extend(patterns.iter().map(String::as_str));
    let output = git.run_bounded(&args, 45, 4 << 20, cancel)?;
    parse_refs(
        std::str::from_utf8(&output).map_err(mutation_err)?,
        &numbers,
    )
}

pub(super) fn download(
    git: &Git,
    target: &Target,
    patch: &Patch,
    cancel: &AtomicBool,
) -> Result<()> {
    let reference = format!("{}{}", shard(patch.number), patch.version);
    git.run_bounded(
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            "--",
            &target.remote,
            &reference,
        ],
        300,
        64 << 10,
        cancel,
    )?;
    if advertised(git, target, BTreeSet::from([patch.number]), cancel)?.get(&patch.number)
        != Some(patch)
    {
        return Err(BackendError::StalePreview);
    }
    Ok(())
}

fn links(output: &str) -> BTreeMap<u64, String> {
    let mut links = BTreeMap::new();
    for line in output.lines() {
        let line = line
            .trim_start()
            .strip_prefix("remote:")
            .unwrap_or(line)
            .trim();
        let Some(raw) = line.split_whitespace().next() else {
            continue;
        };
        let Ok(mut url) = url::Url::parse(raw) else {
            continue;
        };
        if !matches!(url.scheme(), "https" | "http")
            || url.host_str().is_none()
            || url.password().is_some()
            || !url.username().is_empty()
        {
            continue;
        }
        let path = url.path().trim_matches('/');
        let id = path
            .split_once("/+/")
            .map_or(path, |(_, tail)| tail.split('/').next().unwrap_or_default());
        let Some(number) = id.parse::<u64>().ok().filter(|n| *n > 0) else {
            continue;
        };
        url.set_fragment(None);
        url.set_query(None);
        links.insert(number, url.to_string());
    }
    links
}

/// Never interpolate a revision or branch into a shell. Use a full commit
/// and operation so the helper cannot accidentally snapshot a different @.
pub(super) fn upload(
    path: &Path,
    plan: &Preview,
    dry: bool,
    network: bool,
    cancel: &AtomicBool,
) -> Result<BTreeMap<u64, String>> {
    let head = plan.changes.last().ok_or(BackendError::StalePreview)?;
    let mut args = vec![
        "--color=never".to_owned(),
        "--ignore-working-copy".into(),
        format!("--at-operation={}", plan.operation),
        "gerrit".into(),
        "upload".into(),
        format!("--remote={}", plan.target.remote),
        format!("--remote-branch={}", plan.target.branch),
        format!("--revision={}", crate::inspect::id_revset(&head.commit)),
    ];
    if dry {
        args.push("--dry-run".into());
    }
    let mut command = crate::process::jj_command(path, &args).map_err(|_| {
        mutation_err("Install jj with support for jj gerrit upload and put it on PATH.")
    })?;
    command.env(
        "GIT_ALLOW_PROTOCOL",
        if network {
            "ssh:https:http:file:git"
        } else {
            "file"
        },
    );
    let result = crate::process::run(
        &mut command,
        None,
        256 << 10,
        Duration::from_secs(if dry { 30 } else { 600 }),
        cancel,
    )
    .map_err(mutation_err)?;
    if let Some(reason) = result.stopped {
        return Err(mutation_err(reason));
    }
    // The raw subprocess stream can include credentials embedded in
    // remote URLs. Return parsed links only and keep error messages local.
    if !result.success() {
        return Err(mutation_err(if dry {
            "jj gerrit upload --dry-run failed. Check the installed jj version, target branch, descriptions and Gerrit configuration."
        } else {
            "jj gerrit upload failed. Check Gerrit before retrying. Use Update from Gerrit with the change number if it reached the server."
        }));
    }
    Ok(links(&result.text()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn patch_refs_validate_shards_and_order_numerically() {
        let sha = "e".repeat(40);
        let text = format!("{sha}\trefs/changes/03/103/9\n{sha}\trefs/changes/03/103/meta\n{sha}\trefs/changes/03/103/10\n{sha}\trefs/changes/02/103/11\n");
        let read = parse_refs(&text, &BTreeSet::from([103])).unwrap();
        assert_eq!(read[&103].version, 10);
        assert_eq!(shard(5), "refs/changes/05/5/");
        assert!(parse_refs("oops\trefs/changes/03/103/2", &BTreeSet::from([103])).is_err());
    }

    #[test]
    fn parse_only_safe_review_links_at_the_start_of_a_server_line() {
        let found = links("remote:    https://review.example/c/a/b/+/18 Title\nremote: https://r.example/19?remove=token note\nremote: https://a:b@r.example/20\nremote: file:///21\nremote: unrelated https://r.example/22");
        assert_eq!(found.len(), 2);
        assert_eq!(found[&18], "https://review.example/c/a/b/+/18");
        assert_eq!(found[&19], "https://r.example/19");
    }
}
