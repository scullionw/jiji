use std::io;

use jiji_core::remote;

use crate::{Output, Result};

#[derive(Debug, clap::Subcommand)]
pub enum Remote {
    /// Serve one workspace for the desktop over SSH. Never opens a listener.
    Serve,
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
        Remote::Browse { host, folder } => {
            let client = remote::Browser::connect(&host)?;
            let folder = client.browse(&folder)?;
            let mut lines = vec![format!("{} · {}", client.platform(), folder.path)];
            lines.extend(folder.children.iter().map(|(name, _)| format!("  {name}/")));
            out.emit(&folder, lines.join("\n"))?;
        }
    }
    Ok(0)
}
