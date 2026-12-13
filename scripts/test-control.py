#!/usr/bin/env python3
"""Connect the real CLI and MCP to an offscreen desktop on an isolated profile."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def check(root, binary, windowed=False):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JIJI_", "JJ_", "GIT_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / ".config"),
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
               JJ_CONFIG=str(root / "user.toml"), JIJI_OFFLINE="1",
               JIJI_DATA_DIR=str(root / "profile"))
    if not windowed:
        env["JIJI_HEADLESS"] = "1"
    cli = binary.with_name("jiji" + binary.suffix) if windowed else binary
    (root / "user.toml").write_text('user.name="Test"\nuser.email="test@example.invalid"\n')
    repo = root / "working copy"

    def run(*args, stdin=None, fail=False):
        result = subprocess.run(args, env=env, cwd=root, input=stdin, timeout=30,
                                text=True, capture_output=True)
        assert (result.returncode != 0) == fail, (args, result.stderr[-1200:], result.stdout[-1200:])
        return result.stdout

    def desktop(*args):
        return json.loads(run(cli, "-R", repo, "desktop", *args, "--json"))

    def mcp(*requests, flags=("--desktop",)):
        messages = [{"method": "initialize", "id": "hello", "params": {
            "clientInfo": {"name": "smoke", "version": "1"}, "capabilities": {},
            "protocolVersion": "2025-11-25"}}, {"method": "notifications/initialized"}]
        messages.extend(dict(msg, id=i) for i, msg in enumerate(requests))
        data = "".join(json.dumps(dict(m, jsonrpc="2.0")) + "\n" for m in messages)
        result = run(cli, "-R", repo, "mcp", *flags, stdin=data)
        responses = list(map(json.loads, result.splitlines()))[1:]
        assert len(responses) == len(requests)
        return responses

    def tool(name, **arguments):
        return {"method": "tools/call", "params": {"name": "desktop_" + name, "arguments": arguments}}

    def good(reply):
        assert "result" in reply and not reply["result"]["isError"], reply
        return reply["result"]["structuredContent"]

    origin = root / "origin"
    run("git", "init", "-q", "-b", "main", origin)
    run("git", "-C", origin, "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
        "commit", "-q", "--allow-empty", "-m", "Initial")
    run(cli, "clone", origin, repo)
    for i in range(190):
        (repo / f"file {i:03}.txt").write_text(f"test {i}\n" * 16)
    target = "file 166.txt"
    listing = {"method": "tools/list"}
    for flags, expected in [((), set()), (("--desktop", "--read-only"), {"desktop_selection"})]:
        tools = mcp(listing, flags=flags)[0]["result"]["tools"]
        assert {t["name"] for t in tools if t["name"].startswith("desktop_")} == expected
    run(cli, "-R", repo, "desktop", "selection", fail=True)
    pointer = root / "profile" / "desktop-v1.json"
    script = "wait=13000;quit" if windowed else f"wait=6000;a11y={root / 'desktop.json'}"
    with subprocess.Popen([binary], env=dict(env, JIJI_CONTROL="1", JIJI_SCRIPT=script),
                          cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as app:
        try:
            deadline = time.monotonic() + 15
            while not pointer.exists() and app.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            if not pointer.exists():
                if app.poll() is None:
                    app.terminate()
                _, reason = app.communicate(timeout=5)
                raise AssertionError(f"navigation endpoint missing, desktop stderr {reason[-1600:]!r}")
            assert desktop("selection")["active"] is False
            if windowed:
                # The standalone CLI routes into the live session.
                assert run(cli, "open", repo, "--json")
                assert desktop("selection")["active"] is True
            opened, filtered, jump = mcp(tool("open"), tool("revset", revset="@ | @-"),
                                         tool("show_file", path=target))
            assert good(opened)["active"] and good(filtered)["active"]
            assert good(jump)["requested_file"] == target
            selection = {}
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline:
                selection = desktop("selection")
                if selection.get("selection", {}).get("file") == target:
                    break
                time.sleep(0.04)
            assert selection["selection"]["file"] == target, selection
            stale, invalid, viewed, other, overview = mcp(
                tool("select", revision="@", commit_id="a" * 40),
                tool("show_file", path="../outside"), tool("selection"),
                tool("select", revision="@-"), tool("overview"))
            assert stale["result"]["isError"] and invalid["result"]["isError"]
            assert good(viewed)["selection"] == selection["selection"]
            assert good(other)["selection"]["commit_prefix"] != selection["selection"]["commit_prefix"]
            assert good(overview)["overview"]
            if windowed:
                # The overview cannot be discarded by a second invocation.
                run(cli, "open", repo, "--json", fail=True)
            _, err = app.communicate(timeout=25)
            assert app.returncode == 0, err[-1400:]
            if not windowed:
                assert "overview" in (root / "desktop.json").read_text().lower()
        finally:
            if app.poll() is None:
                app.terminate()
                app.wait(timeout=5)
    print("Desktop control passed. Jumped to file 167, guarded stale requests and opened overview.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
    parser.add_argument("--windowed", action="store_true",
                        help="Use the shipping desktop under Xvfb and its standalone CLI")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="jiji-control-") as folder:
        check(Path(folder).resolve(), args.binary.resolve(), args.windowed)
