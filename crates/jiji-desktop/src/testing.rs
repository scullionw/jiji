//! What the tests that drive the model or a window share.
//!
//! These run the real model and the real views on GPUI's test context:
//! nothing reaches the screen, and tasks run when a test lets them. Repos
//! are real ones made for the test, with no remotes, or the mock backend's
//! fabricated one. The forge is GitHub as a test captured it (`forge`), or
//! none at all; the real one finds no token under test
//! (`host::forge::GitHub`), so nothing here reads the user's credentials
//! or reaches the network.

pub mod forge;

use std::path::Path;

use gpui::{
    AnyWindowHandle, App, AppContext as _, Entity, InputEvent as _, KeyUpEvent, Keystroke,
    TestAppContext,
};

use crate::app::AppModel;
use crate::host::Host;
use crate::store::Store;

/// Press and release each of `keys` (space-separated, as GPUI's
/// `simulate_keystrokes` takes them) the way a keyboard does: a focused
/// control is pressed by Space or Return on the release, which
/// `simulate_keystrokes` never sends.
pub fn press(window: AnyWindowHandle, keys: &str, cx: &mut TestAppContext) {
    for key in keys.split(' ') {
        let keystroke = Keystroke::parse_with_os(key, gpui::OperatingSystem::Mac).unwrap();
        cx.update_window(window, |_, window, cx| {
            window.dispatch_keystroke(keystroke.clone(), cx);
            window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
}

/// Pure logic tests need no workspace on disk.
pub fn snapshot() -> jiji_core::RepoSnapshot {
    jiji_core::mock::mock_snapshot(Path::new("/mock/repo"))
}

/// Own the folder until the test finishes, including during unwinding.
pub struct Scratch(tempfile::TempDir);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.0.path()
    }
}

pub fn scratch(name: &str) -> Scratch {
    // Use the path jj will report, even if TMPDIR includes a symlink.
    let base = jiji_core::canonicalize_path(std::env::temp_dir()).unwrap();
    Scratch(
        tempfile::Builder::new()
            .prefix(name)
            .tempdir_in(base)
            .unwrap(),
    )
}

/// Write the script in a child. On Linux a concurrent test can fork while
/// this process has the file open for writing. Even with close-on-exec,
/// that short-lived copy of the descriptor can make exec fail with ETXTBSY.
#[cfg(unix)]
pub fn executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    assert!(std::process::Command::new("sh")
        .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
        .arg(path)
        .arg(body)
        .status()
        .unwrap()
        .success());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Key bindings and actions, as `main` registers them. Motion holds
/// still, as in a scripted run: a test about motion lets it run itself.
pub fn bind(cx: &mut App) {
    crate::ui::motion::hold(cx);
    crate::ui::tooltip::init(cx);
    crate::shortcuts::bind_all(cx);
    crate::shell::register_app_actions(cx);
}

/// The app as `main` sets it up — key bindings, actions, the model — with
/// its preferences and recents under `dir`.
pub fn install(dir: &Path, cx: &mut TestAppContext) -> Entity<AppModel> {
    cx.update(|cx| {
        bind(cx);
        AppModel::install(Store::at(dir.join("data")), "Menlo".into(), cx)
    })
}

/// The app over the mock backend (`JIJI_MOCK_BACKEND=1`), whose fabricated
/// repo — conflicts, a merge tool, diffs of every kind — sits at
/// `dir/repo`, with no forge to reach. Returns the repo's path.
pub fn install_mock(dir: &Path, cx: &mut TestAppContext) -> (Entity<AppModel>, String) {
    install_mock_over(dir, Box::new(crate::host::forge::Offline), cx)
}

/// `install_mock` with `forge` behind the repo's GitHub remote. Upstream
/// checks are off: the mock's fetch would record an operation of its own.
pub fn install_mock_over(
    dir: &Path,
    forge: Box<dyn crate::host::forge::Forge>,
    cx: &mut TestAppContext,
) -> (Entity<AppModel>, String) {
    install_backend(dir, jiji_core::MockBackend::default(), forge, cx)
}

/// `install_mock` over the mock repository as a fetch left it
/// (`JIJI_MOCK_BACKEND=behind`): trunk has moved on past every stack, the
/// local `main` is a commit behind `main@origin`, and a teammate's commit
/// is on `diff-model`.
pub fn install_mock_behind(dir: &Path, cx: &mut TestAppContext) -> (Entity<AppModel>, String) {
    let backend = jiji_core::MockBackend::behind_trunk();
    install_backend(dir, backend, Box::new(crate::host::forge::Offline), cx)
}

fn install_backend(
    dir: &Path,
    backend: jiji_core::MockBackend,
    forge: Box<dyn crate::host::forge::Forge>,
    cx: &mut TestAppContext,
) -> (Entity<AppModel>, String) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".jj")).unwrap();
    let data = dir.join("data");
    let mut store = Store::at(data.clone());
    store.set_pref("upstream.interval", &0u32);
    let model = cx.update(|cx| {
        bind(cx);
        let host = Host::with_backend(Box::new(backend), forge, data);
        AppModel::install_over(host, store, "Menlo".into(), cx)
    });
    (model, repo.to_string_lossy().into_owned())
}

/// A plain Git repository at `dir/name`: what the app offers to set jj up
/// in. Returns its path as the app names it.
pub fn git_repo(dir: &Path, name: &str) -> String {
    let root = dir.join(name);
    let made = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(&root)
        .status()
        .expect("git runs");
    assert!(made.success(), "git init {}", root.display());
    root.to_string_lossy().into_owned()
}

/// A jj repository at `dir/name`, colocated with Git and holding nothing
/// but its empty working copy.
pub fn jj_repo(dir: &Path, name: &str) -> String {
    use jiji_core::RepoBackend as _;
    let root = git_repo(dir, name);
    jiji_core::JjBackend::default()
        .init_colocated(Path::new(&root))
        .expect("jj sets up in a fresh Git repository");
    root
}
