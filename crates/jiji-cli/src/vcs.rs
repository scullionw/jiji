use std::path::{Path, PathBuf};
use jiji_core::{JjBackend, RepoBackend};

pub struct LocalVcs {
    pub backend: JjBackend,
    pub path: PathBuf,
}

impl jiji_forge::WorkflowRepo for LocalVcs {
    fn backend(&self) -> &dyn RepoBackend {
        &self.backend
    }

    fn path(&self) -> &Path {
        &self.path
    }
}
