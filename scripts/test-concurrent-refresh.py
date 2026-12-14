#!/usr/bin/env python3
"""Pause the installed jj between exporting Git HEAD and publishing its operation on Unix."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def check(root, binary):
    repo = root / "checkout"
    repo.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JIJI_", "JJ_", "GIT_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / ".config"),
               JJ_CONFIG=str(root / "user.toml"), GIT_CONFIG_NOSYSTEM="1",
               GIT_CONFIG_GLOBAL=os.devnull, GIT_ALLOW_PROTOCOL="file",
               JIJI_OFFLINE="1", JIJI_DATA_DIR=str(root / "profile"))
    (root / "user.toml").write_text('user.name="Test"\nuser.email="test@example.invalid"\n')

    def run(*args, fail=False):
        result = subprocess.run(args, env=env, cwd=repo, timeout=10,
                                text=True, capture_output=True)
        assert (result.returncode != 0) == fail, (args, result.stderr[-800:], result.stdout[-800:])
        return result.stderr if fail else result.stdout

    run("jj", "git", "init", "--colocate")
    run("git", "config", "core.logAllRefUpdates", "true")
    path = repo / "test.txt"
    path.write_text("first\n")
    run("jj", "new")
    path.write_text("second\n")
    run("jj", "status")
    head = repo / ".git/HEAD"
    prior = head.read_bytes()
    heads = repo / ".jj/repo/op_heads/heads"
    before = set(heads.iterdir())
    assert len(before) == 1, before

    # Only lock the disposable repo. The command must reach the point
    # where HEAD is new but the operation is still the one we started on.
    with (heads / "lock").open("x") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        with subprocess.Popen(["jj", "commit", "-m", "Second edit"], cwd=repo, env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as cli:
            try:
                deadline = time.monotonic() + 8
                while cli.poll() is None and head.read_bytes() == prior and time.monotonic() < deadline:
                    time.sleep(0.01)
                assert head.read_bytes() != prior and cli.poll() is None, "missed jj export"
                assert set(heads.iterdir()) == before | {heads / "lock"}
                error = run(binary, "file", "history", path.name, "--json", fail=True)
                assert json.loads(error)["error"]["code"] == "plan_stale", error
                assert set(heads.iterdir()) == before | {heads / "lock"}
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
                try:
                    _, stderr = cli.communicate(timeout=10)
                except subprocess.TimeoutExpired:
                    cli.kill()
                    cli.wait()
                    raise
            assert cli.returncode == 0, stderr
    assert len(list(heads.iterdir())) == 1
    assert "Second edit" in run(binary, "file", "history", path.name)
    children = run("jj", "--ignore-working-copy", "log", "--no-graph", "-r", "children(@-)",
                   "-T", 'commit_id ++ "\\n"')
    assert len(children.splitlines()) == 1, children
    assert path.read_text() == "second\n"
    print("Concurrent refresh refused the pending export. One operation head and one checkout remain.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="jiji-race-") as folder:
        check(Path(folder).resolve(), args.binary.resolve())
