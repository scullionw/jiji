#!/usr/bin/env python3
"""Test helper installation with OpenSSH's local SFTP transport, no listener."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile


def check(binary, helper, root):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JJ_", "JIJI_", "GIT_"))}
    home = root / "host"
    home.mkdir()
    tools = root / "bin"
    tools.mkdir()
    sftp = shutil.which("sftp")
    server = next((p for p in ["/usr/libexec/sftp-server", "/usr/lib/openssh/sftp-server",
                               "/usr/libexec/openssh/sftp-server"] if Path(p).is_file()), None)
    assert sftp and server, "Install OpenSSH client and SFTP server"
    env.update(HOME=str(home), JIJI_DATA_DIR=str(root / "profile"), JIJI_OFFLINE="1",
               JJ_CONFIG=str(root / "config.toml"), GIT_CONFIG_GLOBAL=os.devnull,
               GIT_CONFIG_NOSYSTEM="1", PATH=str(tools) + os.pathsep + env["PATH"])
    # A substitute for ssh runs the client-generated command only in the
    # synthetic host's home. sftp's -D connects to the real local server.
    wrappers = {
        "ssh": 'for arg in "$@"; do script=$arg; done\ncd "$HOME"\nexec "$LOGIN_SHELL" -c "$script"\n',
        "sftp": 'echo called >> "$HOME/transfers"\nexec ' +
                shlex.join([sftp, "-F", "/dev/null", "-D", server + " -d " + str(home)]) +
                ' "$@"\n',
    }
    for name, script in wrappers.items():
        program = tools / name
        program.write_text("#!/bin/sh\nset -eu\n" + script)
        program.chmod(0o700)

    def run(*args, fail=False):
        result = subprocess.run([binary, "--json", "remote", *args], env=env, cwd=root,
                                timeout=45, capture_output=True, text=True)
        assert bool(result.returncode) == fail, (args, result.stdout, result.stderr)
        return json.loads(result.stderr if fail else result.stdout)

    def install(digest, fail=False):
        return run("install", "local-test", "--from", helper, "--sha256", digest, fail=fail)

    env["LOGIN_SHELL"] = "/bin/sh"
    digest = hashlib.sha256(helper.read_bytes()).hexdigest()
    assert "mismatch" in str(install("0" * 64, fail=True))
    assert not (home / "transfers").exists()
    assert install(digest)["sha256"] == digest
    path = home / ".local" / "share" / "jiji" / "helpers" / digest / "jiji-ssh"
    assert hashlib.sha256(path.read_bytes()).hexdigest() == digest
    assert path.stat().st_mode & 0o777 == 0o700
    assert run("browse", "local-test")["path"] == str(home)
    for shell in ("tcsh", "fish"):
        if program := shutil.which(shell):
            env["LOGIN_SHELL"] = program
            assert run("browse", "local-test")["path"] == str(home)
            print(f"Verified helper startup under {shell}")
    env["LOGIN_SHELL"] = "/bin/sh"
    assert install(digest)["sha256"] == digest
    assert (home / "transfers").read_text() == "called\n"
    path.write_bytes(b"changed on host")
    assert "checksum" in str(install(digest, fail=True))
    assert "checksum" in str(run("browse", "local-test", fail=True))
    assert path.read_bytes() == b"changed on host"
    assert run("use-path", "local-test")["use_path"]
    print("Verified helper checksum, atomic SFTP upload, reuse, mismatch rejection and PATH reset")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, default=Path("target/debug/jiji"))
    parser.add_argument("--helper", type=Path, default=Path("target/release/jiji-ssh"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="test-ssh-install-") as work:
        check(args.cli.resolve(), args.helper.resolve(), Path(work).resolve())
