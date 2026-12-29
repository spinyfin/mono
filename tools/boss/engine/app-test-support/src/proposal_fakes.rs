//! Mutable branch answer shared with variant-specific verifier adapters.
#[derive(Default)]
pub struct HeadRef(std::sync::Mutex<Option<String>>);
impl HeadRef {
    pub fn set_head_ref(&self, branch: &str) {
        *self.0.lock().unwrap() = Some(branch.to_owned());
    }
    pub fn head_ref(&self) -> anyhow::Result<String> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("head ref not configured"))
    }
}
