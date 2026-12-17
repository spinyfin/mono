// Kill switch for the rules that expire Boss-created bookmarks.
use crate::FeatureFlagSpec;

pub const EXPIRED_BOOKMARK_CLEANUP_FLAG: &str = "expired_bookmark_cleanup";
pub const RANK: u32 = 1042;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: EXPIRED_BOOKMARK_CLEANUP_FLAG,
    description: "Forget preserved-archive/* bookmarks 30 days after their work item is closed, even while an inspection item is open, and let resolve-rebase forget temporary bookmarks older than a day. DEFAULT ON. OFF restores the older cleanup: archives go with a closed chain's tip after 14 days unless an inspection item is open, and leftovers stay. Forgotten bookmarks are not restored.",
    category: "recovery",
    default_enabled: true,
    capability_id: None,
};
