//! Stable releases embed the SHA-256 of each helper in the signed client.
//! The server can identify its platform, never choose the download URL.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jiji_core::remote::{deploy, Browser};

const HELPERS: Option<&str> = option_env!("JIJI_SSH_HELPERS");

pub struct Plan {
    pub host: String,
    pub platform: &'static str,
    pub sha256: String,
    url: String,
}

pub fn supported() -> bool {
    HELPERS.is_some_and(|table| !table.is_empty())
}

fn select(host: String, platform: &'static str, helpers: &str) -> Result<Plan, String> {
    let hashes: BTreeMap<String, String> =
        serde_json::from_str(helpers).map_err(|_| "This build has no helper manifest.")?;
    let sha256 = hashes
        .get(platform)
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| {
            format!("No helper for {platform} in this release. Put jiji on the host's PATH.")
        })?
        .clone();
    let suffix = if platform.starts_with("windows-") {
        ".exe"
    } else {
        ""
    };
    let version = env!("CARGO_PKG_VERSION");
    let url = format!("https://github.com/scullionw/jiji/releases/download/app-v{version}/jiji-ssh-{platform}{suffix}");
    Ok(Plan {
        host,
        platform,
        sha256,
        url,
    })
}

pub fn prepare(host: String, cancel: &AtomicBool) -> Result<Plan, String> {
    let helpers = HELPERS.ok_or("This build requires a manually installed helper.")?;
    let platform = deploy::platform(&host, cancel).map_err(|e| e.to_string())?;
    select(host, platform, helpers)
}

pub fn install(plan: Plan, cancel: &AtomicBool) -> Result<Browser, String> {
    let client = reqwest::blocking::Client::builder()
        .https_only(true)
        .user_agent(concat!("Jiji/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(&plan.url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Could not download the helper: {e}"))?;
    let image = deploy::read_image(response).map_err(|e| e.to_string())?;
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    deploy::install(
        &plan.host,
        &jiji_forge::prefs::data_dir(),
        &image,
        &plan.sha256,
        plan.platform.starts_with("windows-"),
        cancel,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pinned_targets_from_the_matching_release_can_be_installed() {
        let sha = "a".repeat(64);
        let helpers = format!(
            r#"{{"windows-x86_64":"{sha}","macos-aarch64":"{sha}","linux-x86_64":"invalid"}}"#
        );
        let plan = select("test".into(), "windows-x86_64", &helpers).unwrap();
        assert!(plan.url.ends_with(&format!(
            "app-v{}/jiji-ssh-windows-x86_64.exe",
            env!("CARGO_PKG_VERSION")
        )));
        assert_eq!(plan.sha256, sha);
        let plan = select("test".into(), "macos-aarch64", &helpers).unwrap();
        assert!(plan.url.ends_with("/jiji-ssh-macos-aarch64"));
        assert!(select("test".into(), "linux-aarch64", &helpers).is_err());
        assert!(select("test".into(), "linux-x86_64", &helpers).is_err());
    }
}
