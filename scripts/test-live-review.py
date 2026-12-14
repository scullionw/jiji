#!/usr/bin/env python3
"""Rewrite a working copy from jj while its diff and review are open."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def check(root, binary):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JIJI_", "JJ_", "GIT_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / ".config"),
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file",
               JJ_CONFIG=str(root / "config.toml"), JIJI_OFFLINE="1",
               JIJI_DATA_DIR=str(root / "profile"))
    (root / "config.toml").write_text('user.name="Test"\nuser.email="test@example.invalid"\n')
    repo = root / "open project"
    repo.mkdir()

    def run(*args, fail=False):
        result = subprocess.run(args, env=env, cwd=repo, timeout=15, text=True, capture_output=True)
        assert (result.returncode != 0) == fail, (args, result.stderr[-900:], result.stdout[-900:])
        return result.stderr if fail else result.stdout

    def review(*args):
        return json.loads(run(binary, "review", *args, "--json"))

    run("jj", "git", "init", "--colocate")
    name = "stops.txt"
    lines = [f"Stop {i:03}\n" for i in range(120)]
    (repo / name).write_text("".join(lines))
    run("jj", "new", "-m", "Extend service")
    for i in (10, 40, 70, 100):
        lines[i] = f"New stop {i:03}\n"
    (repo / name).write_text("".join(lines))
    (repo / "times.txt").write_text("12:45\n")
    review("mark", name)
    review("mark", "times.txt")
    for hunk, line in [(2, 41), (3, 71)]:
        before = review("note", name, "--hunk", str(hunk), "--line", str(line),
                        "--side", "new", "-m", f"Check stop {line - 1}")
    assert len(before["files"][0]["hunks"]) == 4, before
    initial, final = root / "ready.json", root / "updated.json"
    script = ("wait-for=Extend service;key=cmd-shift-r;wait-for=2 of 2 files reviewed;"
              "key=cmd-shift-l;wait-for=Write a local note;"
              f"type=Draft before rewrite;wait=150;a11y={initial};"
              f"wait=4500;type= and after;key=enter;wait=250;a11y={final}")
    with subprocess.Popen([binary], env=dict(env, JIJI_OPEN_PATH=str(repo), JIJI_CONTROL="1",
                          JIJI_HEADLESS="1", JIJI_SCRIPT=script), cwd=root,
                          stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as app:
        try:
            deadline = time.monotonic() + 15
            while app.poll() is None and not initial.exists() and time.monotonic() < deadline:
                time.sleep(0.025)
            assert initial.exists(), "The review panel never opened"
            old = json.loads(run(binary, "desktop", "selection", "--json"))["selection"]
            assert before["commit_id"].startswith(old["commit_prefix"]), old
            assert "2 of 2 files reviewed" in initial.read_text(), initial.read_text()[:800]
            assert "Draft before rewrite" in initial.read_text()
            # No refresh or navigation call. The watcher has to notice both
            # the new file contents and the operation created outside Jiji.
            lines[40] = "Use a different platform\n"
            (repo / name).write_text("".join(lines))
            run("jj", "describe", "-m", "Extend service to a different platform")
            updated = run("jj", "log", "--no-graph", "-r", "@", "-T", "commit_id").strip()
            assert updated != before["commit_id"]
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline and app.poll() is None:
                new = json.loads(run(binary, "desktop", "selection", "--json"))["selection"]
                if new and updated.startswith(new["commit_prefix"]) and new["file"] == name:
                    break
                time.sleep(0.06)
            else:
                raise AssertionError("Open diff never caught up with the external rewrite")
            assert old["change"] == new["change"]
            _, err = app.communicate(timeout=12)
            assert app.returncode == 0, err[-1000:]
        finally:
            if app.poll() is None:
                app.terminate()
                app.wait(timeout=5)
    screen = final.read_text()
    assert "1 of 2 files reviewed" in screen, screen[:800]
    assert "Draft before rewrite and after" in screen
    assert "This file changed. Choose Note" in screen
    stale = run(binary, "review", "mark", name, "--commit", before["commit_id"],
                "--if-version", str(before["version"]), "--json", fail=True)
    assert json.loads(stale)["error"]["code"] == "plan_stale", stale
    status = review("status", "--unreviewed")
    assert status["commit_id"] == updated and len(status["files"]) == 1, status
    file = status["files"][0]
    assert file["path"] == name and file["outdated"] == ["human"], file
    assert [h["owners"] for h in file["hunks"]] == [["human"], [], ["human"], ["human"]], file
    notes = {n["body"]: n["state"] for n in status["notes"]}
    assert "Draft before rewrite and after" not in notes
    assert notes["Check stop 40"] == "stale" and notes["Check stop 70"] in ("current", "moved"), notes
    print("Live rewrite passed. Three hunk marks survived, one note went stale and a late write failed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="jiji-live-") as folder:
        check(Path(folder).resolve(), args.binary.resolve())
