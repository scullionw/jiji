//! Clone into a private directory next to the destination. A failed or
//! cancelled clone must never remove a folder someone else created.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{process, BackendError, RepoBackend};

fn error(text: impl ToString) -> BackendError {
    BackendError::MutationFailed(text.to_string())
}

/// Only a suggestion for the destination field. Always let the user see and
/// edit the final path, and refuse an existing directory even if empty.
pub fn suggested_name(source: &str) -> Option<&str> {
    let leaf = source
        .trim()
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()?;
    let name = leaf.strip_suffix(".git").unwrap_or(leaf);
    (!name.is_empty()
        && !name.starts_with('.')
        && !name.chars().any(char::is_control)
        && !name.contains(['?', '#', '@', '%']))
    .then_some(name)
}

fn source_path(source: &str) -> Result<(String, bool), BackendError> {
    let source = source.trim();
    let invalid =
        || error("Enter an HTTPS or SSH Git URL without credentials, or a local Git folder.");
    if source.is_empty() || source.starts_with('-') || source.chars().any(char::is_control) {
        return Err(invalid());
    }
    if source.contains("://") {
        let url = url::Url::parse(source).map_err(|_| invalid())?;
        if url.query().is_some()
            || url.fragment().is_some()
            || url.password().is_some()
            || source.contains('\\')
        {
            return Err(invalid());
        }
        match url.scheme() {
            "file" => {
                let dir = url.to_file_path().map_err(|_| invalid())?;
                return local_source(&dir);
            }
            "https" if url.username().is_empty() => {}
            "ssh" if !url.username().starts_with('-') => {}
            _ => return Err(invalid()),
        }
        if url.host_str().is_none_or(|host| host.starts_with('-')) || url.path().len() <= 1 {
            return Err(invalid());
        }
        return Ok((url.into(), true));
    }

    let path = Path::new(source);
    if path.is_absolute()
        || !source.contains(':')
        || source.starts_with("./")
        || source.starts_with("../")
    {
        return local_source(path);
    }
    // SCP syntax. No remote helpers (e.g. a name followed by "::").
    let (user_host, path) = source.split_once(':').ok_or_else(invalid)?;
    let (user, host) = user_host.split_once('@').unwrap_or(("git", user_host));
    if path.is_empty()
        || path.starts_with(':')
        || path.contains(['?', '#'])
        || [user, host].iter().any(|part| {
            part.is_empty()
                || part.starts_with('-')
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        return Err(invalid());
    }
    Ok((source.to_owned(), true))
}

fn local_source(source: &Path) -> Result<(String, bool), BackendError> {
    let dir = crate::canonicalize_path(source)
        .map_err(|_| error("The local Git folder could not be opened."))?;
    if !dir.is_dir() {
        return Err(error("The local source must be a Git folder."));
    }
    let value = dir
        .to_str()
        .ok_or_else(|| error("Choose a UTF-8 source path."))?;
    Ok((value.to_owned(), false))
}

pub fn clone_into(
    backend: &dyn RepoBackend,
    source: &str,
    destination: &Path,
    allow_network: bool,
    cancel: &AtomicBool,
) -> Result<PathBuf, BackendError> {
    let (source, remote) = source_path(source)?;
    if remote && !allow_network {
        return Err(error("Network cloning is unavailable in offline mode."));
    }
    let absolute = std::path::absolute(destination).map_err(error)?;
    let name = absolute
        .file_name()
        .ok_or_else(|| error("Choose a new folder name."))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| error("Choose an existing parent folder."))?;
    let parent =
        crate::canonicalize_path(parent).map_err(|_| error("Choose an existing parent folder."))?;
    let dest = parent.join(name);
    if dest.to_str().is_none() {
        return Err(error("Choose a UTF-8 destination."));
    }
    if dest.symlink_metadata().is_ok() {
        return Err(error("This path already exists. Choose a new folder."));
    }
    let stage = tempfile::Builder::new()
        .prefix(".jiji-clone-")
        .tempdir_in(&parent)
        .map_err(error)?;
    let work = stage.path().join("work");
    let hooks = stage.path().join("hooks");
    std::fs::create_dir(&hooks).map_err(error)?;
    let git = process::executable("git").map_err(error)?;
    let mut hook_option = std::ffi::OsString::from("core.hooksPath=");
    hook_option.push(hooks);
    let mut cmd = Command::new(git);
    cmd.current_dir(stage.path())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_ALLOW_PROTOCOL",
            if remote { "https:ssh" } else { "file" },
        )
        .arg("-c")
        .arg(hook_option)
        .args([
            "clone",
            "--quiet",
            "--no-local",
            "--no-recurse-submodules",
            "--template=",
            "--",
        ])
        .arg(&source)
        .arg(&work);
    let output =
        process::run(&mut cmd, None, 8192, Duration::from_secs(1800), cancel).map_err(error)?;
    if let Some(why) = output.stopped {
        return Err(error(why));
    }
    if !output.success() {
        // Git diagnostic output can contain credentials from helpers and
        // rewritten URLs. Never embed it in user-visible error reports.
        return Err(error("Git could not clone the repository. Check the address, access and disk space. Authenticate with Git first. For SSH, verify the host key and load your key into the agent."));
    }
    if work.join(".jj").symlink_metadata().is_ok() {
        return Err(error("The cloned tree contains a reserved .jj entry."));
    }
    if cancel.load(Ordering::Acquire) {
        return Err(error("Cancelled"));
    }
    backend.init_colocated(&work)?;
    if cancel.load(Ordering::Acquire) {
        return Err(error("Cancelled"));
    }
    publish_to_new_directory(&work, &dest).map_err(error)?;
    Ok(dest)
}

/// Atomically rename a staged directory without replacing existing files or folders.
#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
pub fn publish_to_new_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(windows)]
pub fn publish_to_new_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    fn wide(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut path: Vec<_> = path.as_os_str().encode_wide().collect();
        if path.contains(&0) {
            return Err(Error::new(ErrorKind::InvalidInput, "NUL in path"));
        }
        path.push(0);
        Ok(path)
    }

    // std::fs::rename can replace an empty directory. MoveFileW requires
    // a new name even if the destination appeared while Git was cloning.
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: both buffers are NUL-terminated and live through the call.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub fn publish_to_new_directory(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "Exclusive directory rename unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocols_and_destination_suggestions() {
        for good in [
            "git@host:group/path.git",
            "ssh://git@host:2222/group/path",
            "https://host/group/path.git/",
        ] {
            assert!(source_path(good).unwrap().1);
            assert_eq!(suggested_name(good), Some("path"));
        }
        for bad in [
            "-u",
            "remote::stuff",
            "ext::git",
            "git@-host:project",
            "bad\nurl",
            "https://host/repo?token=secret",
            "https://secret@host/repo",
            "ssh://git:secret@host/project",
        ] {
            let err = source_path(bad).unwrap_err();
            assert!(!err.to_string().contains("secret"));
        }
        for bad in [
            ".git",
            "..",
            "https://example/.git",
            "https://host/name?secret",
        ] {
            assert!(suggested_name(bad).is_none());
        }
    }

    #[test]
    fn never_replace_an_existing_destination_even_if_it_appears_late() {
        let parent = tempfile::tempdir().unwrap();
        let work = parent.path().join("new");
        let dest = parent.path().join("mine");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("staged"), "new").unwrap();
        std::fs::create_dir(&dest).unwrap();
        assert!(publish_to_new_directory(&work, &dest).is_err());
        assert!(dest.read_dir().unwrap().next().is_none());
        let file = parent.path().join("file");
        std::fs::write(&file, "existing").unwrap();
        assert!(publish_to_new_directory(&work, &file).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "existing");
        assert!(work.join("staged").is_file());
    }
}
