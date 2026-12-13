//! A single paused or active search per workspace. A visible candidate
//! stays alive when the dialog gives way to its diff.
use super::*;
use jiji_core::bisect::{Checkout, Checkpoint, Step};
use jiji_core::jj::BisectSearch;

#[derive(Debug)]
pub(crate) struct Stage {
    pub search: BisectSearch,
    pub checkout: Option<Checkout>,
    pub issue: Option<String>,
}

impl Stage {
    pub fn prepare(search: BisectSearch) -> Arc<Self> {
        let mut stage = Self {
            search,
            checkout: None,
            issue: None,
        };
        if stage.search.current().is_some() {
            match stage.search.checkout() {
                Ok(dir) => stage.checkout = Some(dir),
                Err(e) => stage.issue = Some(e.to_string()),
            }
        }
        Arc::new(stage)
    }

    pub fn label(&self, id: &str) -> Option<&'static str> {
        match self.search.step() {
            Step::Test { candidate, .. } if candidate.commit.starts_with(id) => {
                return Some("Test")
            }
            Step::Done { bad, .. } if bad.iter().any(|r| r.commit.starts_with(id)) => {
                return Some("Bad")
            }
            _ => {}
        }
        self.search
            .checkpoint()
            .answers
            .iter()
            .find(|(commit, _)| commit.starts_with(id))
            .map(|(_, m)| m.label())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(checkout) = self.checkout.take() {
            // Disposing of a build tree can be much slower than drawing the
            // next frame, particularly if a test installed dependencies.
            let _ = std::thread::Builder::new()
                .name("bisect-cleanup".into())
                .spawn(move || drop(checkout));
        }
    }
}

impl AppModel {
    pub fn saved_bisect(&self, path: &str) -> Option<Checkpoint> {
        self.store.pref(&format!("bisect:{path}"))
    }

    pub(crate) fn set_bisect(
        &mut self,
        path: &str,
        stage: Option<Arc<Stage>>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tab_for_path(path) else {
            return;
        };
        tab.ui.bisect = stage.clone();
        if !self.is_demo(path) {
            let key = format!("bisect:{path}");
            if let Some(stage) = stage {
                self.store.set_pref(&key, stage.search.checkpoint());
            } else {
                self.store.clear_pref(&key);
            }
        }
        cx.notify();
    }
}
