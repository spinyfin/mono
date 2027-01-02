//! Shared runtime policy for owner-question placement in both board views.
use crate::{Connection, Result, WorkDb};

const KEY: &str = "owner_question_placement";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    crate::placement_switch::enabled(conn, KEY)
}

impl WorkDb {
    /// Mirror the kill switch and invalidate retained board projections in
    /// the same transaction, so toggling it requires no task edit or restart.
    pub fn set_owner_question_placement(&self, enabled: bool) -> Result<()> {
        crate::placement_switch::set(self, KEY, enabled)
    }
}
