//! Optional per-user helper installation. Only the target family and a
//! verified SHA-256 influence remote commands. Neither user-entered paths
//! nor the host's command output are ever inserted into a shell script.
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{failed, validate_host, wire, Browser, Result};
use crate::process;

pub const LIMIT: usize = 96 << 20;
const DIR: &str = ".local/share/jiji/helpers";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Helper {
    digest: String,
    windows: bool,
}

fn valid_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Helper {
    fn binary(&self) -> Result<String> {
        if !valid_digest(&self.digest) {
            return Err(failed("Invalid SSH helper checksum."));
        }
        let ext = if self.windows { ".exe" } else { "" };
        Ok(format!("./{DIR}/{}/jiji-ssh{ext}", self.digest))
    }

    pub fn command(&self) -> Result<String> {
        let mut path = self.binary()?;
        if self.windows {
            path = path.replace('/', "\\");
        }
        Ok(format!("{path} remote serve"))
    }

    pub(super) fn verify(&self, host: &str, cancelled: &AtomicBool) -> Result<bool> {
        let path = self.binary()?;
        let command = if self.windows {
            format!("powershell.exe -NoLogo -NoProfile -NonInteractive -Command \"if (Test-Path -LiteralPath '{path}') {{ (Get-FileHash -Algorithm SHA256 -LiteralPath '{path}').Hash }} else {{ 'missing' }}\"")
        } else {
            // SSH passes the command to the login shell, which may be fish
            // or tcsh. Only the fixed path and validated hex digest appear here.
            format!("sh -c 'if [ -f {path} ]; then if command -v sha256sum >/dev/null; then sha256sum {path}; else shasum -a 256 {path}; fi; else echo missing; fi'")
        };
        let result = run(host, &command, cancelled)?;
        match result.split_whitespace().next() {
            Some("missing") => Ok(false),
            Some(value) if value.eq_ignore_ascii_case(&self.digest) => Ok(true),
            _ => Err(failed(
                "Unexpected checksum on the host. The helper was not started or replaced.",
            )),
        }
    }

    fn transfer(&self, host: &str, image: &[u8], cancelled: &AtomicBool) -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("install-")
            .rand_bytes(16)
            .tempdir()
            .map_err(failed)?;
        fs::write(temp.path().join("payload"), image).map_err(failed)?;
        let name = temp.path().file_name().unwrap().to_string_lossy();
        if !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
            return Err(failed("Unexpected temporary directory name."));
        }
        let staging = format!("{DIR}/{name}");
        let dest = format!(
            "{staging}/jiji-ssh{}",
            if self.windows { ".exe" } else { "" }
        );
        let mut batch = format!(
            "-mkdir .local\n-mkdir .local/share\n-mkdir .local/share/jiji\n-mkdir {DIR}\nmkdir {staging}\n"
        );
        if !self.windows {
            batch.push_str(&format!("chmod 700 {staging}\n"));
        }
        batch.push_str(&format!("put payload {dest}\n"));
        if !self.windows {
            batch.push_str(&format!("chmod 700 {dest}\n"));
        }
        // Publish only the whole directory. An existing nonempty directory
        // survives a concurrent or interrupted installation.
        batch.push_str(&format!("rename {staging} {DIR}/{}\n", self.digest));
        let mut sftp = Command::new(process::executable("sftp").map_err(failed)?);
        sftp.current_dir(temp.path())
            .env("SSH_ASKPASS_REQUIRE", "never")
            .args(["-q", "-b", "-"])
            .args(wire::OPTIONS)
            .args(["--", host]);
        let result = process::run(
            &mut sftp,
            Some(batch.into_bytes()),
            4096,
            Duration::from_secs(180),
            cancelled,
        )
        .map_err(failed)?;
        if !result.success() {
            return Err(failed(format!(
                "The SFTP transfer did not complete. Check that SFTP is enabled. {}",
                result.text().trim()
            )));
        }
        Ok(())
    }
}

fn run(host: &str, command: &str, cancelled: &AtomicBool) -> Result<String> {
    let output = process::run(
        &mut wire::ssh(host, command)?,
        None,
        4096,
        Duration::from_secs(24),
        cancelled,
    )
    .map_err(failed)?;
    if !output.success() {
        return Err(failed(format!(
            "Check SSH access and the host's tools. {}",
            output.text().trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn platform(host: &str, cancelled: &AtomicBool) -> Result<&'static str> {
    validate_host(host)?;
    detect_platform(|cmd| run(host, cmd, cancelled))
}

fn detect_platform(mut probe: impl FnMut(&str) -> Result<String>) -> Result<&'static str> {
    let unsupported = || failed("Unsupported SSH host. Install jiji on its PATH.");
    match probe("uname -sm").as_deref() {
        Ok("Linux x86_64") => return Ok("linux-x86_64"),
        Ok("Linux aarch64" | "Linux arm64") => return Ok("linux-aarch64"),
        Ok("Darwin arm64") => return Ok("macos-aarch64"),
        Ok("Darwin x86_64") => return Ok("macos-x86_64"),
        Ok(name)
            if !["MINGW", "MSYS", "CYGWIN", "Windows"]
                .iter()
                .any(|p| name.starts_with(p)) =>
        {
            return Err(unsupported());
        }
        _ => {}
    }
    let windows = probe("powershell.exe -NoLogo -NoProfile -NonInteractive -Command \"[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture\"")?;
    match windows.as_str() {
        "X64" => Ok("windows-x86_64"),
        "Arm64" => Ok("windows-aarch64"),
        _ => Err(unsupported()),
    }
}

fn receipt_path(host: &str, data: &Path) -> PathBuf {
    data.join("ssh-helpers")
        .join(format!("{:x}.json", Sha256::digest(host.as_bytes())))
}

pub(super) fn receipt(host: &str, data: &Path) -> Result<Option<Helper>> {
    validate_host(host)?;
    let path = receipt_path(host, data);
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(failed),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(e)),
    }
}

fn save(host: &str, data: &Path, helper: Option<&Helper>) -> Result<()> {
    validate_host(host)?;
    let path = receipt_path(host, data);
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir).map_err(failed)?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(failed)?;
    serde_json::to_writer(&mut file, &helper).map_err(failed)?;
    file.flush().map_err(failed)?;
    file.persist(path).map_err(failed)?;
    Ok(())
}

/// Use the CLI on PATH for subsequent connections. No host files change.
pub fn use_path(host: &str, data: &Path) -> Result<()> {
    save(host, data, None)
}

pub fn read_image(source: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.is_empty() || bytes.len() > LIMIT {
        return Err(failed("Choose a nonempty helper binary up to 96 MiB."));
    }
    Ok(bytes)
}

/// Verify the bytes locally before opening an installer connection. Verify
/// again remotely before launch. Save a receipt only after the handshake.
pub fn install(
    host: &str,
    data: &Path,
    image: &[u8],
    expected: &str,
    windows: bool,
    cancelled: &AtomicBool,
) -> Result<Browser> {
    validate_host(host)?;
    let digest = format!("{:x}", Sha256::digest(image));
    if image.is_empty() || image.len() > LIMIT || !digest.eq_ignore_ascii_case(expected) {
        return Err(failed(
            "SSH helper size or SHA-256 mismatch. No installation attempted.",
        ));
    }
    let helper = Helper { digest, windows };
    if !helper.verify(host, cancelled)? {
        helper.transfer(host, image, cancelled)?;
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(failed("Installation cancelled."));
        }
    }
    let client = Browser::launch(host, Some(helper.clone()))?;
    save(host, data, Some(&helper))?;
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_windows_candidates_need_powershell() {
        for system in ["FreeBSD amd64", "Linux armv7l"] {
            let result = detect_platform(|cmd| {
                assert_eq!(cmd, "uname -sm");
                Ok(system.into())
            });
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("Unsupported SSH host"));
        }
        for uname in [Ok("MINGW64_NT x86_64".into()), Err(failed("No uname"))] {
            let mut answers = [uname, Ok("X64".into())].into_iter();
            assert_eq!(
                detect_platform(|_| answers.next().unwrap()).unwrap(),
                "windows-x86_64"
            );
        }
    }

    #[test]
    fn no_command_can_come_from_a_filename_or_tampered_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let host = "example.invalid";
        let forged = Helper {
            digest: "0123;do-something".into(),
            windows: false,
        };
        save(host, dir.path(), Some(&forged)).unwrap();
        assert!(receipt(host, dir.path())
            .unwrap()
            .unwrap()
            .command()
            .is_err());
        let digest = "a".repeat(64);
        let windows = Helper {
            digest: digest.clone(),
            windows: true,
        };
        assert_eq!(
            windows.command().unwrap(),
            format!(".\\.local\\share\\jiji\\helpers\\{digest}\\jiji-ssh.exe remote serve")
        );
        use_path(host, dir.path()).unwrap();
        assert!(receipt(host, dir.path()).unwrap().is_none());
        assert!(install(
            host,
            dir.path(),
            b"bad",
            &digest,
            false,
            &AtomicBool::new(false)
        )
        .is_err());
    }
}
