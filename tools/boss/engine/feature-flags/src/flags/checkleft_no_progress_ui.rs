// Feature flag `checkleft_no_progress_ui`. See the crate README, "Adding a flag".

use crate::{FeatureFlagSpec, FeatureFlagsStore};

/// Key of the flag that turns off checkleft's progress UI in worker sessions.
pub const CHECKLEFT_NO_PROGRESS_UI_FLAG: &str = "checkleft_no_progress_ui";

/// Environment variable checkleft reads as the counterpart of `--show-progress`.
pub const CHECKLEFT_SHOW_PROGRESS_ENV: &str = "CHECKLEFT_SHOW_PROGRESS";

/// The `(name, value)` to set in a worker's spawn environment, or `None` when
/// the flag is off and checkleft keeps auto-detecting.
pub fn worker_env(flags: &FeatureFlagsStore) -> Option<(String, String)> {
    flags
        .is_enabled(CHECKLEFT_NO_PROGRESS_UI_FLAG)
        .then(|| (CHECKLEFT_SHOW_PROGRESS_ENV.to_owned(), "false".to_owned()))
}

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 237;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CHECKLEFT_NO_PROGRESS_UI_FLAG,
    description: "Spawn workers with CHECKLEFT_SHOW_PROGRESS=false so checkleft does not \
         draw its progress spinner into agent transcripts. Applies to workers spawned after \
         the change. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set checkleft_no_progress_ui false`.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::{CHECKLEFT_NO_PROGRESS_UI_FLAG, worker_env};
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn worker_env_is_set_by_default_and_absent_when_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert_eq!(
            worker_env(&store),
            Some(("CHECKLEFT_SHOW_PROGRESS".to_owned(), "false".to_owned()))
        );

        store.set(CHECKLEFT_NO_PROGRESS_UI_FLAG, false).unwrap();
        assert_eq!(worker_env(&store), None);
    }
}
