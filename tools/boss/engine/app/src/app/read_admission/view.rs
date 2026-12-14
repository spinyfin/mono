//! Request view identity for admission diagnostics and response freshness.
use boss_protocol::FrontendRequest;
/// Opaque identity of the request's response view, for diagnostics.
pub(in crate::app) fn key_id(request: &FrontendRequest) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key(request).hash(&mut hasher);
    hasher.finish()
}

pub(in crate::app) fn key(request: &FrontendRequest) -> String {
    // Refresh changes how a listing is loaded, not its destination view.
    match request {
        FrontendRequest::GetDriverQuotaUsage {
            since_epoch_s,
            until_epoch_s,
            ..
        } => serde_json::to_string(&FrontendRequest::GetDriverQuotaUsage {
            driver: None,
            refresh: false,
            since_epoch_s: *since_epoch_s,
            until_epoch_s: *until_epoch_s,
        }),
        FrontendRequest::ListProductDesignDocs { product_id, .. } => {
            serde_json::to_string(&FrontendRequest::ListProductDesignDocs {
                product_id: product_id.clone(),
                refresh: false,
            })
        }
        FrontendRequest::GetPrDiff { pr_url, .. } => serde_json::to_string(&FrontendRequest::GetPrDiff {
            pr_url: pr_url.clone(),
            refresh: false,
        }),
        // Sequence ids and snapshot/delta encoding do not change the product view,
        // but Done-section selection and boundaries do.
        FrontendRequest::GetWorkTree {
            product_id,
            done_sections,
            ..
        } => serde_json::to_string(&FrontendRequest::GetWorkTree {
            product_id: product_id.clone(),
            fetch_seq: None,
            delta: false,
            done_sections: done_sections
                .as_ref()
                .map(boss_protocol::DoneSectionSelection::canonicalized),
        }),
        _ => serde_json::to_string(request),
    }
    .expect("serializable request")
}
