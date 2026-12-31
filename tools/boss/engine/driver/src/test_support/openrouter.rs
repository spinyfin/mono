//! Thread-scoped OpenRouter fixture inputs for synchronous/current-thread tests.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct OpenRouterInputs {
    pub token_file: PathBuf,
    pub endpoint: Option<String>,
}

thread_local! {
    static INPUTS: RefCell<Option<OpenRouterInputs>> = const { RefCell::new(None) };
}

pub(crate) fn inputs() -> Option<OpenRouterInputs> {
    INPUTS.with(|value| value.borrow().clone())
}

pub struct OpenRouterInputsOverride {
    prior: Option<OpenRouterInputs>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn openrouter_inputs_override(token_file: &Path, endpoint: Option<&str>) -> OpenRouterInputsOverride {
    let value = OpenRouterInputs {
        token_file: token_file.to_owned(),
        endpoint: endpoint.map(str::to_owned),
    };
    OpenRouterInputsOverride {
        prior: INPUTS.with(|slot| slot.replace(Some(value))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for OpenRouterInputsOverride {
    fn drop(&mut self) {
        INPUTS.with(|slot| slot.replace(self.prior.take()));
    }
}

thread_local! {
    static ENABLED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn enabled_override() -> Option<bool> {
    ENABLED.with(|value| value.get())
}

pub struct EnabledOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn enabled(enabled: bool) -> EnabledOverride {
    EnabledOverride {
        prior: ENABLED.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for EnabledOverride {
    fn drop(&mut self) {
        ENABLED.with(|value| value.set(self.prior));
    }
}

thread_local! {
    static HOST_CHECK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn host_check_override() -> Option<bool> {
    HOST_CHECK.with(|value| value.get())
}

pub struct HostCheckOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn host_check(enabled: bool) -> HostCheckOverride {
    HostCheckOverride {
        prior: HOST_CHECK.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for HostCheckOverride {
    fn drop(&mut self) {
        HOST_CHECK.with(|value| value.set(self.prior));
    }
}
