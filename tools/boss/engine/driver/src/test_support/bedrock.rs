//! Thread-scoped Bedrock fixture inputs for synchronous/current-thread tests.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct BedrockInputs {
    pub token_file: PathBuf,
    pub endpoint: Option<String>,
}

thread_local! {
    static INPUTS: RefCell<Option<BedrockInputs>> = const { RefCell::new(None) };
}

pub(crate) fn inputs() -> Option<BedrockInputs> {
    INPUTS.with(|value| value.borrow().clone())
}

pub struct BedrockInputsOverride {
    prior: Option<BedrockInputs>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn bedrock_inputs_override(token_file: &Path, endpoint: Option<&str>) -> BedrockInputsOverride {
    let value = BedrockInputs {
        token_file: token_file.to_owned(),
        endpoint: endpoint.map(str::to_owned),
    };
    BedrockInputsOverride {
        prior: INPUTS.with(|slot| slot.replace(Some(value))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for BedrockInputsOverride {
    fn drop(&mut self) {
        INPUTS.with(|slot| slot.replace(self.prior.take()));
    }
}
