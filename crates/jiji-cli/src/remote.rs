use std::io;

use jiji_core::remote;

use crate::{Output, Result};

#[derive(Debug, clap::Subcommand)]
pub enum Remote {
    /// Serve one workspace for the desktop over SSH. Never opens a listener.
    Serve,
    /// Install a trusted helper binary on the SSH host using SFTP
    Install {
        host: String,
        /// Local helper binary built for the host's OS and architecture
        #[arg(long)]
        from: std::path::PathBuf,
        /// SHA-256 from the trusted build or release
        #[arg(long)]
        sha256: String,
        /// Use a Windows executable and PowerShell checksum verification
        #[arg(long)]
        windows: bool,
    },
    /// Forget an installed helper locally and use jiji on the host's PATH
    UsePath { host: String },
    /// Check the helper and list child folders on a trusted SSH host
    Browse {
        host: String,
        #[arg(default_value = "~")]
        folder: String,
    },
}

pub(crate) fn execute(action: Remote, out: &mut Output) -> Result<i32> {
    match action {
        Remote::Serve => remote::serve(io::stdin().lock(), io::stdout().lock())?,
        Remote::UsePath { host } => {
            remote::deploy::use_path(&host, &jiji_forge::prefs::data_dir())?;
            out.emit(
                &serde_json::json!({"use_path": true}),
                "Using jiji on the host's PATH.\n",
            )?;
        }
        Remote::Install {
            host,
            from,
            sha256,
            windows,
        } => {
            let image = remote::deploy::read_image(std::fs::File::open(from)?)?;
            let client = remote::deploy::install(
                &host,
                &jiji_forge::prefs::data_dir(),
                &image,
                &sha256,
                windows,
                &std::sync::atomic::AtomicBool::new(false),
            )?;
            out.emit(
                &serde_json::json!({"host": host, "platform": client.platform(), "sha256": sha256}),
                format!("Verified helper for {} on {host}.\n", client.platform()),
            )?;
        }
        Remote::Browse { host, folder } => {
            let client = remote::Browser::in_profile(&host, &jiji_forge::prefs::data_dir())?;
            let folder = client.browse(&folder)?;
            let mut lines = vec![format!("{} · {}", client.platform(), folder.path)];
            lines.extend(folder.children.iter().map(|(name, _)| format!("  {name}/")));
            out.emit(&folder, lines.join("\n") + "\n")?;
        }
    }
    Ok(0)
}
