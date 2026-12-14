//! Less regular inputs for the release benchmark.
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

fn stream(root: &Path, program: &str, args: &[&str], data: &[u8]) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .spawn()?;
    let input = child.stdin.take().unwrap().write_all(data);
    let status = child.wait()?;
    input?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{program} exited with {status}")))
    }
}

/// Recreate the 37-file change from the original comparison. These fixed
/// commits contain regular files, no symlinks, submodules or deletions.
/// Extract over the initial version so that only the edited files differ.
pub fn historical(root: &Path, edited: bool) -> io::Result<()> {
    let revision = if edited {
        "319bb1d4ad74ae4e7f85ad08d28e6b6748628905"
    } else {
        "1212c0c5816e27c69f4c78866fb7534553679951"
    };
    let archive = Command::new("git")
        .args(["--no-replace-objects", "archive", "--format=tar", revision])
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .output()?;
    if !archive.status.success() {
        return Err(io::Error::other(format!(
            "The real case requires a Jiji clone with revision {revision}"
        )));
    }
    stream(root, "tar", &["-xf", "-"], &archive.stdout)
}

/// Create 1,499 ancestors before the normal base commit.
pub fn history(root: &Path) -> io::Result<()> {
    let mut commands = Vec::new();
    for n in 1..1500 {
        let title = format!("Edit version {n}");
        writeln!(
            commands,
            "commit refs/heads/main\ncommitter Benchmark <bench@example.invalid> {} +0000\ndata {}\n{title}\nM 100644 inline history.txt\ndata {}\n{title}\n",
            1_700_000_000 + n,
            title.len(),
            title.len(),
        )?;
    }
    // Keep all 1,499 commits, trees and blobs loose until the benchmark
    // explicitly requests a repack.
    stream(
        root,
        "git",
        &[
            "-c",
            "fastimport.unpackLimit=10000",
            "fast-import",
            "--quiet",
        ],
        &commands,
    )
}

/// Exercise the minified-code path with one changed token near the center.
pub fn minified(root: &Path, edited: bool) -> io::Result<()> {
    let mut text = String::from("const VALUE=[");
    text.push_str(&"0,1,2,3,".repeat(16_384));
    text.push(if edited { '8' } else { '4' });
    text.push_str(&",5,6,7,8".repeat(16_384));
    text.push_str("];\n");
    std::fs::write(root.join("bundle.js"), text)
}
