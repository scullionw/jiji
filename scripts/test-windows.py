#!/usr/bin/env python3
"""Exercise multiple native windows, restore and the offline Metro tour."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def check(root, binary, windowed):
    profile = root / "data"
    profile.mkdir()
    conf = root / "jj.toml"
    conf.write_text('user.name="Local Test"\nuser.email="test@example.invalid"\n')
    opts = {k: v for k, v in os.environ.items() if not k.startswith(("JIJI_", "JJ_", "GIT_"))}
    opts.update(HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
                GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file",
                JJ_CONFIG=str(conf), JIJI_OFFLINE="1", JIJI_DATA_DIR=str(profile))
    if not windowed:
        opts.update(JIJI_HEADLESS="1", JIJI_SCRIPT_STEP_MS="70")

    def run(*args, **env):
        proc = subprocess.run(args, cwd=root, env={**opts, **env}, timeout=55,
                              text=True, capture_output=True)
        assert proc.returncode == 0 and "no workbench window" not in proc.stderr, proc.stderr[-1600:]
        assert "jiji: did not find" not in proc.stderr, proc.stderr[-1600:]

    origin, a, b = (root / x for x in ("source", "Downtown", "Harbour"))
    run("git", "init", "-q", "-b", "main", origin)
    run("git", "-C", origin, "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
        "commit", "-q", "--allow-empty", "-m", "First tram")
    cli = binary.with_name("jiji" + binary.suffix) if windowed else binary
    for dest in (a, b):
        run(cli, "clone", origin, dest)
        (dest / "line.txt").write_text(f"Stops near {dest.name}\n")
    (profile / "recent-repos.json").write_text(json.dumps({
        "repos": [dict(name=b.name, path=str(b), lastOpenedAt=1, pinned=True)]}))

    def exercise(*steps, **env):
        if windowed:
            # Shipping builds do not include the accessibility dump.
            steps = ["wait=330" if op.startswith("a11y=") else op for op in steps]
        program = ";".join(["wait=700", *steps, "quit"])
        if sys.platform != "darwin":
            program = program.replace("key=cmd-", "key=ctrl-")
        run(binary, JIJI_SCRIPT=program, **env)

    def tree(name):
        path = root / (name + ".json")
        assert path.is_file(), name
        snapshot = json.loads(path.read_text())
        # Scripted clicks must land at the same coordinates on small CI displays.
        size = snapshot["frame"]["viewport_size"]
        assert size == {"width": 1280, "height": 820}, (name, size)
        return snapshot

    def title(name):
        return tree(name)["frame"]["window_title"]

    def contains(name, text):
        assert text in json.dumps(tree(name)["nodes"], ensure_ascii=False), (name, text)

    def tabs():
        prefs = json.loads((profile / "prefs.json").read_text())
        return [[Path(r["path"]).name for r in prefs[k]["repos"]] for k in sorted(prefs)
                if k == "tabs" or k.startswith("tabs.")]

    exercise("key=cmd-n", "wait=700", "window=2", "a11y=blank.json", "key=cmd-k",
             "type=open harbour", "key=enter", "wait=1100", "key=cmd-/", "a11y=sheet.json",
             "window=1", "key=cmd-k", "a11y=palette.json", "key=escape",
             "window=2", "a11y=still.json", "key=escape", "key=cmd-k",
             "type=open this repository in a new window", "key=enter", "wait=1000",
             "window=3", "a11y=duplicate.json", "key=cmd-shift-w", "wait=500",
             "window=2", "a11y=second.json", JIJI_OPEN_PATH=str(a))
    if windowed:
        assert tabs() == [[a.name], [b.name]], tabs()
        exercise("window=2", "key=cmd-k", "type=open downtown", "key=enter", "wait=1000",
                 "window=1", "key=cmd-shift-w", "wait=700", "window=1", "key=cmd-shift-t",
                 "wait=300")
        assert tabs() == [[b.name, a.name]], tabs()
        run(cli, "demo", "--json")
        print("Native multi-window restoration, promotion and offline CLI landing passed.")
        return
    contains("blank", "Try Demo")
    contains("sheet", "Search shortcuts")
    contains("still", "Search shortcuts")
    contains("palette", "Search commands")
    assert a.name in title("palette")
    assert all(b.name in title(n) for n in ("sheet", "still", "duplicate", "second"))
    assert tabs() == [[a.name], [b.name]], tabs()

    exercise("a11y=first-after.json", "window=2", "a11y=second-after.json",
             "window=1", "key=cmd-shift-w", "wait=600", "window=1", "key=cmd-k",
             "type=walkthrough", "key=enter", "wait-for=1 of 6. Split", "a11y=split.json",
             "key=o", "a11y=before.json", "key=up", "a11y=tip.json", "key=down",
             "a11y=bottom.json", "key=right", "key=right", "a11y=failing.json",
             "key=right", "a11y=fix.json", "key=right", "key=right", "a11y=done.json",
             "key=left", "a11y=back.json", "key=escape",
             "a11y=survived.json")
    assert a.name in title("first-after") and b.name in title("second-after")
    contains("split", "1 of 6. Split")
    contains("before", "Showing Original mixed change")
    contains("tip", "Showing Pad single-digit minutes")
    contains("tip", "padStart")
    contains("bottom", "Showing Run trams through midnight")
    contains("bottom", "LAST = 24")
    contains("failing", "3 of 6. Catch")
    contains("failing", "Failing")
    contains("fix", "Passing")
    contains("fix", "nextDeparture(1441)")
    contains("done", "6 of 6. Verify")
    contains("back", "5 of 6. Land")
    for step, expected in [("done", "#2"), ("back", "#1")]:
        labels = [node["aria"].get("label", "") for node in tree(step)["nodes"].values()
                  if node.get("aria", {}).get("role") == "Button"]
        main = [label for label in labels if label.endswith(" · main")]
        assert len(main) == 1 and expected in main[0] and "Landed" in main[0], main
    assert b.name in title("survived") and tabs() == [[b.name]], tabs()
    for dest in (a, b):
        assert (dest / "line.txt").read_text() == f"Stops near {dest.name}\n"
    print("Three windows, independent commands, restored tabs, promotion and offline landing passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
    parser.add_argument("--windowed", action="store_true", help="Run a shipping build in a test display")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="jiji-windows-") as tmp:
        check(Path(tmp).resolve(), args.binary.resolve(), args.windowed)
