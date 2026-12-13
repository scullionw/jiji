//! Desktop integrations: which editor CLIs exist on this machine,
//! launching one on a file (optionally at a line), and opening a directory
//! in the user's terminal.

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct AppInfo {
    pub id: &'static str,
    pub label: &'static str,
}

/// (id, binary on PATH, label). Order is the default preference order.
const EDITORS: &[(&str, &str, &str)] = &[
    ("zed", "zed", "Zed"),
    ("vscode", "code", "VS Code"),
    ("cursor", "cursor", "Cursor"),
    ("sublime", "subl", "Sublime Text"),
];

/// Finder supplies a minimal PATH. Give jj's signers and merge tools the
/// same search path as our editors, preserving the caller's precedence.
pub fn extend_gui_path() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let mut dirs = search_dirs();
    let local = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".local/bin"));
    let bins = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    for dir in bins.into_iter().chain(local) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if let Ok(path) = std::env::join_paths(dirs) {
        std::env::set_var("PATH", path);
    }
}

fn search_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default()
}

#[cfg(unix)]
pub(super) fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub(super) fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn find_binary(name: &str) -> Option<PathBuf> {
    jiji_core::process::executable(name).ok()
}

/// Editor CLIs present on this machine, in preference order.
pub fn detect_editors() -> Vec<AppInfo> {
    EDITORS
        .iter()
        .filter(|(_, binary, _)| find_binary(binary).is_some())
        .map(|&(id, _, label)| AppInfo { id, label })
        .collect()
}

/// Open `path` (a file or directory) in the given editor, jumping to
/// `line` when the editor CLI supports it.
pub fn open_in_editor(editor: &str, path: &str, line: Option<u32>) -> Result<(), String> {
    if jiji_core::remote::is_remote(path) {
        return Err("External tools require a local path.".to_owned());
    }
    crate::headless::allow_launch()?;
    let (id, binary, label) = EDITORS
        .iter()
        .find(|(id, ..)| *id == editor)
        .ok_or_else(|| format!("unknown editor '{editor}'"))?;
    let program =
        find_binary(binary).ok_or_else(|| format!("{label} command-line tool not found"))?;
    let mut cmd = Command::new(program);
    match line {
        // zed and subl take path:line directly; code and cursor need -g.
        Some(line) => {
            if matches!(*id, "vscode" | "cursor") {
                cmd.arg("-g");
            }
            cmd.arg(format!("{path}:{line}"));
        }
        None => {
            cmd.arg(path);
        }
    }
    cmd.spawn()
        .map_err(|err| format!("failed to launch {label}: {err}"))?;
    Ok(())
}

/// (id, app bundle, label). Bundle names are what `open -a` addresses.
#[cfg(target_os = "macos")]
const TERMINALS: &[(&str, &str, &str)] = &[
    ("terminal", "Terminal", "Terminal"),
    ("iterm", "iTerm", "iTerm"),
    ("ghostty", "Ghostty", "Ghostty"),
    ("wezterm", "WezTerm", "WezTerm"),
    ("kitty", "kitty", "kitty"),
    ("alacritty", "Alacritty", "Alacritty"),
];

#[cfg(windows)]
const TERMINALS: &[(&str, &str, &str)] = &[
    ("wt", "wt", "Windows Terminal"),
    ("pwsh", "pwsh", "PowerShell"),
    ("powershell", "powershell", "Windows PowerShell"),
    ("cmd", "cmd", "Command Prompt"),
];

#[cfg(not(any(windows, target_os = "macos")))]
const TERMINALS: &[(&str, &str, &str)] = &[
    ("default", "x-terminal-emulator", "Default terminal"),
    ("gnome", "gnome-terminal", "GNOME Terminal"),
    ("kgx", "kgx", "GNOME Console"),
    ("konsole", "konsole", "Konsole"),
    ("ghostty", "ghostty", "Ghostty"),
    ("wezterm", "wezterm", "WezTerm"),
    ("kitty", "kitty", "kitty"),
    ("alacritty", "alacritty", "Alacritty"),
    ("xterm", "xterm", "xterm"),
];

#[cfg(not(target_os = "macos"))]
fn terminal_app_exists(binary: &str) -> bool {
    find_binary(binary).is_some()
}

#[cfg(target_os = "macos")]
fn terminal_app_exists(bundle: &str) -> bool {
    let name = format!("{bundle}.app");
    let mut dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/Applications/Utilities"),
        PathBuf::from("/System/Applications/Utilities"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join("Applications"));
    }
    dirs.iter().any(|dir| dir.join(&name).exists())
}

/// Terminal apps present on this machine, in preference order.
pub fn detect_terminals() -> Vec<AppInfo> {
    TERMINALS
        .iter()
        .filter(|(_, program, _)| terminal_app_exists(program))
        .map(|&(id, _, label)| AppInfo { id, label })
        .collect()
}

/// Open a directory in the given terminal app (None: the platform's own).
pub fn open_in_terminal(path: &str, terminal: Option<&str>) -> Result<(), String> {
    if jiji_core::remote::is_remote(path) {
        return Err("External tools require a local path.".to_owned());
    }
    crate::headless::allow_launch()?;
    #[cfg(target_os = "macos")]
    {
        let id = terminal.unwrap_or("terminal");
        let (id, bundle, label) = TERMINALS
            .iter()
            .find(|(tid, ..)| *tid == id)
            .ok_or_else(|| format!("unknown terminal '{id}'"))?;
        let mut cmd = Command::new("open");
        match *id {
            // Ghostty, WezTerm, kitty, and Alacritty are not document-based:
            // a dropped folder does nothing, but each takes a directory
            // flag. -n forces a fresh instance so --args reaches it while
            // the app is already running.
            "ghostty" => {
                cmd.args(["-na", bundle, "--args"])
                    .arg(format!("--working-directory={path}"));
            }
            "wezterm" => {
                cmd.args(["-na", bundle, "--args", "start", "--cwd"])
                    .arg(path);
            }
            "kitty" => {
                cmd.args(["-na", bundle, "--args", "--directory"]).arg(path);
            }
            "alacritty" => {
                cmd.args(["-na", bundle, "--args", "--working-directory"])
                    .arg(path);
            }
            // Terminal and iTerm open a folder like a document.
            _ => {
                cmd.args(["-a", bundle]).arg(path);
            }
        }
        cmd.spawn()
            .map_err(|err| format!("failed to open {label}: {err}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let (id, bin, label) = TERMINALS
            .iter()
            .filter(|(id, ..)| terminal.is_none_or(|want| want == *id))
            .find_map(|&(id, name, label)| find_binary(name).map(|bin| (id, bin, label)))
            .ok_or("No matching terminal found on PATH.")?;
        let mut cmd = Command::new(bin);
        match id {
            "wt" => {
                cmd.arg("-d").arg(path);
            }
            "konsole" => {
                cmd.arg("--workdir").arg(path);
            }
            "gnome" | "kgx" | "ghostty" | "alacritty" => {
                cmd.arg(format!("--working-directory={path}"));
            }
            "wezterm" => {
                cmd.args(["start", "--cwd"]).arg(path);
            }
            "kitty" => {
                cmd.arg("--directory").arg(path);
            }
            _ => {}
        }
        #[cfg(windows)]
        if id != "wt" {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x00000010); // CREATE_NEW_CONSOLE
        }
        cmd.current_dir(path)
            .spawn()
            .map_err(|err| format!("failed to open {label}: {err}"))?;
        Ok(())
    }
}
