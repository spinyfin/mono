//! Transcript fixture roots without process environment mutation.
use std::cell::RefCell;
use std::path::{Path, PathBuf};

thread_local! {
    static ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

pub(crate) fn root() -> Option<PathBuf> {
    ROOT.with(|slot| slot.borrow().clone())
}

pub struct ThreadTranscriptStoreOverride {
    prior: Option<PathBuf>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Use only on synchronous or current-thread runtimes.
pub fn transcript_store_thread_override(path: &Path) -> ThreadTranscriptStoreOverride {
    ThreadTranscriptStoreOverride {
        prior: ROOT.with(|slot| slot.replace(Some(path.to_owned()))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for ThreadTranscriptStoreOverride {
    fn drop(&mut self) {
        ROOT.with(|slot| slot.replace(self.prior.take()));
    }
}
