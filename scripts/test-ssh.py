#!/usr/bin/env python3
"""Offscreen SSH smoke test. Relay to a real helper on this computer only."""
import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile


def frame(data):
    return len(data).to_bytes(4, "big") + data


def read(pipe):
    head = pipe.read(4)
    if not head:
        return None
    assert len(head) == 4
    return pipe.read(int.from_bytes(head, "big"))


def relay():
    # Called as ssh. The session is intentionally severed immediately
    # after committing one write and before delivering its success reply.
    assert sys.argv[-3:] == ["--", "build-box", "jiji remote serve"], sys.argv
    home = Path.home()
    with subprocess.Popen([os.environ["TEST_HELPER"], "remote", "serve"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as helper:
        while (request := read(sys.stdin.buffer)) is not None:
            method = json.loads(request)["method"]
            with (home / "methods").open("a") as log:
                print(method, file=log)
            helper.stdin.write(frame(request))
            helper.stdin.flush()
            answer = read(helper.stdout)
            if method == "metadata":
                assert "Data" in json.loads(answer), answer
                helper.stdin.close()
                return
            if method == "diff" and not (home / "project" / "external.rs").exists():
                (home / "project" / "external.rs").write_text("fn external() {}\n")
            sys.stdout.buffer.write(frame(answer))
            sys.stdout.buffer.flush()
        helper.stdin.close()


def check(root, binary):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JJ_", "JIJI_", "GIT_"))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / ".config"),
               JJ_CONFIG=str(root / "config.toml"), JIJI_DATA_DIR=str(root / "profile"),
               JIJI_HEADLESS="1", JIJI_OFFLINE="1", TEST_HELPER=str(binary),
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
               PATH=str(root) + os.pathsep + env["PATH"])
    (root / "config.toml").write_text("user.name='Test'\nuser.email='test@example.invalid'\n")
    project = root / "project"
    project.mkdir()
    (project / "main.rs").write_text("fn main() {}\n")
    (root / ".ssh").mkdir()
    (root / ".ssh/config").write_text("Host build-box\n  HostName example.invalid\n")
    ssh = root / "ssh"
    ssh.write_text("#!/bin/sh\nexec " + shlex.join(
        [sys.executable, str(Path(__file__).resolve()), "--relay"]) + ' "$@"\n')
    ssh.chmod(0o700)
    # Set up jj with the same operation the folder browser invokes.
    data = b"".join(frame(json.dumps(dict(method=method, args=args, expected=None)).encode())
                    for method, args in [("hello", 1), ("initialize", str(project))])
    setup = subprocess.run([binary, "remote", "serve"], input=data, capture_output=True,
                           timeout=15, cwd=root, env=env, check=True)
    assert b'"Error"' not in setup.stdout and (project / ".jj").is_dir(), setup.stdout

    def drive(steps):
        subprocess.run([binary], env=dict(env, JIJI_SCRIPT=";".join(steps)), cwd=root, timeout=35, check=True)

    def tree(name):
        return (root / (name + ".json")).read_text()

    def dump(name):
        return f"a11y={root / (name + '.json')}"

    drive(["wait=380", "key=cmd-k", "type=open remote repository", "key=enter", "wait=250",
           dump("browser"), "type=build-box", "key=enter", "type=project", "key=enter",
           "wait=850", "key=enter", "wait=4300", dump("changed"),
           "key=cmd-k", "type=describe change", "key=enter", "wait=240", "key=cmd-a",
           "type=Remote description", "key=cmd-enter", "wait=850", dump("lost"),
           "key=escape", "key=cmd-k", "type=reconnect to ssh", "key=enter", "wait=1100",
           "key=cmd-shift-r", "wait=700", dump("reconnected")])
    methods = (root / "methods").read_text().splitlines()
    assert "build-box" in tree("browser")
    assert "external.rs" in tree("changed"), methods
    assert "may have completed" in tree("lost") and "Reconnect build-box" in tree("lost"), methods
    assert "main.rs" in tree("lost"), "closing a connection lost the loaded diff"
    assert "Disconnect build-box" in tree("reconnected"), methods
    assert "Remote description" in tree("reconnected"), methods
    assert "Review File in main.rs" in tree("reconnected"), methods
    assert methods.count("metadata") == 1 and methods.count("hello") == 2, methods
    drive(["wait=850", dump("restart")])
    assert (root / "methods").read_text().splitlines() == methods
    assert "Open Repository" in tree("restart") and "main.rs" not in tree("restart")
    print("Verified SSH refresh, lost write reply, explicit reconnect, review and offline restart")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--relay"]:
        relay()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("binary", type=Path, nargs="?", default=Path("target/release/jiji-desktop"))
        args = parser.parse_args()
        with tempfile.TemporaryDirectory(prefix="jiji-ssh-") as workspace:
            check(Path(workspace).resolve(), args.binary.resolve())
