#!/usr/bin/env python3
"""Exercise blocking tool windows on disposable trees after a headless build."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


def check(root, exe):
    # Do not inherit a caller's git index, config overrides or desktop session.
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JJ_", "JIJI_", "GIT_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / ".config"),
               JJ_CONFIG=str(root / "config.toml"), JIJI_DATA_DIR=str(root / "data"),
               JIJI_HEADLESS="1", JIJI_OFFLINE="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0",
               GIT_AUTHOR_NAME="Test", GIT_AUTHOR_EMAIL="test@example.invalid",
               GIT_COMMITTER_NAME="Test", GIT_COMMITTER_EMAIL="test@example.invalid")
    script = "wait=270;key=escape"

    def run(*args, cwd=root, expected=0):
        process = subprocess.run(args, cwd=cwd, env=dict(env, JIJI_SCRIPT=script),
                                 capture_output=True, timeout=30)
        assert process.returncode == expected, (args, process.returncode, process.stderr[-2000:])
        return process.stdout

    # Both the Git shell command and the TOML launcher must use this exact
    # executable, even with shell and config metacharacters in the path.
    launcher = root / "Jiji's test #1 $temporary"
    launcher.symlink_to(exe)
    git_defs = run(exe, "config", "git", "--program", launcher)
    (root / "tools.gitconfig").write_bytes(git_defs)
    env["GIT_CONFIG_GLOBAL"] = str(root / "tools.gitconfig")
    jj_defs = run(exe, "config", "--program", launcher)
    assert json.loads(run(exe, "config", "jj", "--program", launcher, "--json"))["config"] == jj_defs.decode()

    left, right = root / "left", root / "right"
    left.mkdir()
    right.mkdir()
    for name in ("a", "space b"):
        (left / name).write_bytes(b"old\n")
        (right / name).write_bytes(b"new\n")
    evidence = root / "readonly.json"
    script = f"wait=250;a11y={evidence};key=cmd-w"
    run(exe, left, right)
    assert "Compare files" in evidence.read_text()
    script = "wait=270;key=escape"
    split = [exe, "tool", "split", left, right]
    run(*split, expected=1)
    assert (right / "a").read_bytes() == (right / "space b").read_bytes() == b"new\n"
    script = "wait=250;click=1256,62;key=cmd-enter"
    run(*split)
    assert (right / "a").read_bytes() == b"new\n"
    assert (right / "space b").read_bytes() == (left / "a").read_bytes() == b"old\n"

    base, out = root / "base", root / "out"
    base.write_bytes(b"base\n")
    out.write_bytes(b"preserve\n")
    merge = [exe, "tool", "merge", base, left / "a", right / "a", out]
    script = "wait=250;key=1;key=escape"
    run(*merge, expected=1)
    assert out.read_bytes() == b"preserve\n"
    script = "wait=250;key=cmd-f;key=escape;key=2;key=cmd-enter"
    run(*merge)
    assert out.read_bytes() == b"new\n"
    # Escape leaves the editor and keeps the draft until the user accepts or cancels.
    script = ("wait=250;click=365,24;key=cmd-a;type=manual result;"
              "key=escape;wait=100;click=365,24;key=cmd-enter")
    run(*merge)
    assert out.read_bytes() == b"manual result"

    ready = root / "ready.json"
    script = f"wait=250;key=1;a11y={ready};wait=850;key=cmd-enter"
    with subprocess.Popen(merge, cwd=root, env=dict(env, JIJI_SCRIPT=script),
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        deadline = time.monotonic() + 15
        while not ready.exists() and proc.poll() is None and time.monotonic() < deadline:
            time.sleep(0.01)
        out.write_bytes(b"concurrent edit")
        _, err = proc.communicate(timeout=10)
        assert ready.exists() and proc.returncode == 2 and b"changed" in err, err
    assert out.read_bytes() == b"concurrent edit"
    print("Verified Accept, Cancel, marker editing and stale output rejection", flush=True)

    git = root / "git"
    git.mkdir()
    run("git", "init", "-q", cwd=git)
    (git / "test").write_text("base\n")
    run("git", "add", "test", cwd=git)
    run("git", "commit", "-qm", "base", cwd=git)
    (git / "test").write_text("changed\n")
    evidence = root / "git.json"
    script = f"wait=250;a11y={evidence};key=cmd-w"
    run("git", "difftool", "--tool=jiji", "--dir-diff", "--no-symlinks", cwd=git)
    assert "Compare files" in evidence.read_text() and (git / "test").read_bytes() == b"changed\n"
    added = git / "-more files"
    added.write_text("extra\n")
    run("git", "add", "--", added.name, cwd=git)
    for op in ("--cached", "HEAD"):
        evidence = root / f"single-{op}.json"
        script = f"wait=250;a11y={evidence};key=cmd-w"
        run("git", "difftool", "--trust-exit-code", "--no-prompt", "--tool=jiji", op, "--", added.name, cwd=git)
        assert added.name in evidence.read_text()
    run("git", "restore", "--staged", "--", added.name, cwd=git)
    evidence = root / "deleted.json"
    script = f"wait=250;a11y={evidence};key=cmd-w"
    run("git", "rm", "--cached", "-q", "test", cwd=git)
    run("git", "difftool", "--trust-exit-code", "--no-prompt", "--tool=jiji", "--cached", cwd=git)
    assert "Compare files" in evidence.read_text()
    run("git", "restore", "--staged", "test", cwd=git)
    run("git", "switch", "-c", "left", cwd=git)
    run("git", "commit", "-qam", "left", cwd=git)
    run("git", "switch", "-c", "right", "HEAD~", cwd=git)
    (git / "test").write_text("other\n")
    run("git", "commit", "-qam", "right", cwd=git)
    run("git", "merge", "left", cwd=git, expected=1)
    script = "wait=250;key=2;key=cmd-enter"
    run("git", "mergetool", "--tool=jiji", "--no-prompt", "test", cwd=git)
    assert (git / "test").read_bytes() == b"changed\n"
    assert not run("git", "ls-files", "-u", cwd=git)
    print("Verified generated Git config, file and directory diffs, and mergetool", flush=True)

    if not shutil.which("jj"):
        print("jj not on PATH, skipped the jj command checks")
        return
    repo = root / "jj"
    repo.mkdir()
    (root / "config.toml").write_bytes(
        b'[user]\nname = "Jiji test"\nemail = "test@example.invalid"\n[ui]\neditor = "true"\n' + jj_defs
    )

    def jj(*args):
        return run("jj", *args, cwd=repo)

    jj("git", "init", "--colocate")
    for name in ("a", "b"):
        (repo / name).write_text("old\n")
    jj("new", "-m", "remainder")
    for name in ("a", "b"):
        (repo / name).write_text("new\n")
    evidence = root / "jj.json"
    script = f"wait=250;a11y={evidence};key=cmd-w"
    jj("diff", "--tool", "jiji")
    assert "Compare files" in evidence.read_text()
    script = f"wait=250;a11y={evidence};click=1256,62;key=cmd-enter"
    jj("diffedit", "--tool", "jiji")
    assert "jj diffedit removes unchecked edits" in evidence.read_text()
    assert (repo / "a").read_text() == "new\n"
    assert (repo / "b").read_text() == "old\n"
    jj("undo")
    assert (repo / "b").read_text() == "new\n"
    script = "wait=250;click=1256,62;key=cmd-enter"
    jj("split", "--tool", "jiji", "-m", "first")
    assert jj("file", "show", "-r", "@-", "a") == b"new\n"
    assert jj("file", "show", "-r", "@-", "b") == b"old\n"
    assert (repo / "b").read_text() == "new\n"
    jj("new", "-m", "left")
    (repo / "a").write_text("one\n")
    first = jj("log", "-r", "@", "--no-graph", "-T", "change_id").decode().strip()
    jj("new", "@-", "-m", "right")
    (repo / "a").write_text("two\n")
    jj("new", first, "@")
    assert (repo / "a").read_bytes() not in (b"one\n", b"two\n")
    script = "wait=250;key=2;key=cmd-enter"
    jj("resolve", "--tool", "jiji")
    assert (repo / "a").read_bytes() == b"two\n"
    print("Verified jj diff, diffedit, split and resolve", flush=True)

    # Two independent rewrites from the same operation. Confirming without
    # resolving the description must leave both visible versions intact.
    repo = root / "divergent"
    repo.mkdir()
    jj("git", "init", "--colocate")
    (repo / "file").write_text("base\n")
    jj("describe", "-m", "first")
    base_op = jj("op", "log", "--no-graph", "-n1", "-T", "id").decode().strip()
    jj("describe", "-m", "version A")
    jj("--at-operation", base_op, "describe", "-r", "@", "-m", "version B")
    assert len(jj("log", "-r", "divergent()", "--no-graph", "-T", 'commit_id ++ "\n"').splitlines()) == 2
    env.update(JIJI_OPEN=str(repo), JIJI_DATA_DIR=str(root / "isolated"))
    evidence = root / "choices.json"
    script = (f"wait=800;click=755,115;wait=500;key=cmd-enter;wait=300;a11y={evidence};"
              "key=alt-right;wait=400;key=cmd-enter;wait=780")
    run(exe)
    assert "Combine divergent versions" in evidence.read_text()
    assert not jj("log", "-r", "divergent()", "--no-graph", "-T", "commit_id")
    assert jj("log", "-r", "@", "--no-graph", "-T", "description").strip() == b"version B"
    print("Verified divergent version choice and convergence", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
    with tempfile.TemporaryDirectory(prefix="jiji-tools-") as directory:
        check(Path(directory), parser.parse_args().exe.resolve(strict=True))
