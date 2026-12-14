#!/usr/bin/env python3
"""Exercise jj gerrit upload and patch-set updates against a local bare repository."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

HOOK = """#!/bin/sh
set -eu
read old new ref
test "$ref" = refs/for/main
git update-ref refs/changes/01/301/1 "$new^"
git update-ref refs/changes/02/302/1 "$new"
# Serve the tip first to ensure identity does not depend on listing order.
echo '  https://review.invalid/c/project/+/302 Tests [NEW]' >&2
echo '  https://review.invalid/c/project/+/301 Parser [NEW]' >&2
"""


def exercise(root, binary, desktop):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JJ_", "GIT_", "JIJI_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / ".config"),
               JJ_CONFIG=str(root / "config.toml"), JIJI_DATA_DIR=str(root / "data"),
               JIJI_OFFLINE="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
               GIT_TERMINAL_PROMPT="0", GIT_ALLOW_PROTOCOL="file",
               GIT_AUTHOR_NAME="Test", GIT_AUTHOR_EMAIL="test@example.invalid",
               GIT_COMMITTER_NAME="Test", GIT_COMMITTER_EMAIL="test@example.invalid")
    (root / "config.toml").write_text('[user]\nname = "Test"\nemail = "test@example.invalid"\n')
    bare, seed, repo = root / "review.git", root / "seed", root / "workspace"

    def run(*args, cwd=root, expected=0, stdin=None):
        p = subprocess.run(args, cwd=cwd, env=env, input=stdin, text=True,
                           timeout=30, capture_output=True)
        assert p.returncode == expected, (args, p.returncode, p.stdout[-2000:], p.stderr[-2000:])
        return p.stdout.strip()

    def cli(*args, expected=0):
        return json.loads(run(binary, "--json", "gerrit", *args, cwd=repo, expected=expected))

    def jj(*args):
        return run("jj", *args, cwd=repo)

    def git(*args, **kwargs):
        return run("git", *args, cwd=bare, **kwargs)

    run("git", "init", "--bare", "-b", "main", bare)
    run("git", "init", "-b", "main", seed)
    (seed / "data").write_text("root\n")
    run("git", "add", "data", cwd=seed)
    run("git", "commit", "-m", "Base", cwd=seed)
    run("git", "push", bare, "main", cwd=seed)
    hook = bare / "hooks/post-receive"
    hook.write_text(HOOK)
    hook.chmod(0o755)
    run("jj", "git", "clone", "--colocate", bare, repo)
    jj("config", "set", "--repo", "gerrit.default-remote", "origin")
    jj("config", "set", "--repo", "gerrit.default-remote-branch", "main")
    (repo / "data").write_text("root\nparser\n")
    jj("commit", "-m", "Add parser")
    (repo / "tests").write_text("keep this file\n")
    jj("describe", "-m", "Exercise parser")
    ids = jj("log", "-r", "mutable()", "--no-graph", "-T", 'change_id ++ "\n"')
    before = git("show-ref")
    dry = cli("upload", "--dry-run")
    assert len(dry["plan"]["changes"]) == 2 and dry["outcome"] is None
    assert git("show-ref") == before
    # Reject the first push before Gerrit creates any change number. A
    # transport failure is ambiguous, so retry always requires confirmation.
    reject = bare / "hooks/pre-receive"
    reject.write_text("#!/bin/sh\nexit 1\n")
    reject.chmod(0o755)
    failed = subprocess.run([binary, "gerrit", "upload"], cwd=repo, env=env,
                            capture_output=True, text=True, timeout=30)
    assert failed.returncode and "upload failed" in failed.stderr, failed
    reject.unlink()
    blocked = cli("upload", expected=3)["plan"]
    assert blocked["unverified_first_upload"] and "--retry-unverified" in blocked["blockers"][0]
    assert git("show-ref") == before
    first = cli("upload", "--retry-unverified")
    assert len(first["outcome"]["links"]) == 2 and not first["outcome"]["warnings"]
    again = cli("upload")
    assert again["plan"]["up_to_date"] and again["outcome"] is None
    assert [c["known"]["number"] for c in again["plan"]["changes"]] == [301, 302]
    lower = "refs/changes/01/301/1"
    cid = re.search(r"Change-Id: (I[0-9a-f]{40})", git("log", "-1", "--format=%B", lower))[1]
    # Emulate a server-side patch with a different author and no jj metadata.
    blob = git("hash-object", "-w", "--stdin", stdin="weekdays\n")
    tree = git("mktree", stdin=git("ls-tree", lower) + f"\n100644 blob {blob}\trules\n")
    second = git("-c", "user.name=Reviewer", "commit-tree", tree, "-p", "main",
                 "-m", "Include weekdays", "-m", f"Change-Id: {cid}")
    git("update-ref", "refs/changes/01/301/2", second)
    advanced = git("show-ref")
    assert cli("upload", expected=3)["plan"]["blockers"]
    assert cli("upload", "--retry-unverified", expected=3)["plan"]["blockers"]
    assert git("show-ref") == advanced
    if desktop:
        evidence = root / "gerrit-preview.json"
        script = ("wait=1050;key=cmd-k;type=upload to gerrit;wait=200;key=enter;"
                  f"wait=1600;a11y={evidence};key=cmd-enter;wait=240")
        subprocess.run([desktop], env=dict(env, JIJI_HEADLESS="1", JIJI_OPEN=str(repo),
                                           JIJI_SCRIPT=script), timeout=30, check=True)
        view = evidence.read_text()
        assert "Review update" in view and "301 · Patch set 1 → 2" in view
        assert "Upload stack" not in view and git("show-ref") == advanced
        print("Desktop blocked an upload when the parent advanced")
    target = ("update", "-r", "@-")
    assert cli(*target, "--patch-set", "1", expected=3)["outcome"] is None
    preview = cli(*target, "--dry-run")["plan"]
    assert preview["incoming"]["paths"] == ["rules"] and preview["incoming"]["descendants"] == 1
    assert not (repo / "rules").exists()
    assert cli(*target, "--patch-set", "2")["outcome"]["operation"]
    assert (repo / "rules").read_text() == "weekdays\n"
    assert (repo / "tests").read_text() == "keep this file\n"
    assert jj("log", "-r", "mutable()", "--no-graph", "-T", 'change_id ++ "\n"') == ids
    assert not cli("upload", "--dry-run")["plan"]["blockers"]
    jj("undo")
    assert not (repo / "rules").exists()
    assert cli("upload", expected=3)["plan"]["blockers"]
    assert cli(*target, expected=3)["plan"]["incoming"]["replaces_local"]
    assert cli(*target, "--replace-local")["outcome"]["operation"]
    assert (repo / "rules").read_text() == "weekdays\n"
    assert (repo / "tests").read_text() == "keep this file\n"
    # Wrong identity must not be accepted, even without local receipts.
    env["JIJI_DATA_DIR"] = str(root / "another client")
    wrong = subprocess.run([binary, "gerrit", *target, "--number", "302", "--dry-run"],
                           cwd=repo, env=env, capture_output=True, text=True, timeout=30)
    assert wrong.returncode != 0 and "Change-Id" in wrong.stderr, wrong
    assert git("show-ref") == advanced
    print("Gerrit stack upload, stale patch, update, descendant rebase, undo and identity checks passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/jiji"))
    parser.add_argument("--desktop", type=Path, help="Also check a headless desktop build")
    args = parser.parse_args()
    if not shutil.which("jj") or not shutil.which("git"):
        parser.error("Requires jj with Gerrit support and Git")
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory).resolve(), args.binary.resolve(), args.desktop and args.desktop.resolve())
