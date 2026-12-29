//! Shared byte-budget pagination helpers for unary gRPC list RPCs.

/// Slice `items` starting at `offset` so the encoded page stays within
/// `budget_bytes` (counting a 16-byte per-item framing margin). Always takes
/// at least one item when `offset < items.len()` so an oversized single item
/// still makes forward progress.
pub fn paginate_by_bytes<T: prost::Message>(
    items: Vec<T>,
    offset: usize,
    budget_bytes: usize,
) -> (Vec<T>, Option<u64>) {
    if offset >= items.len() {
        return (Vec::new(), None);
    }
    let total = items.len();
    let mut page = Vec::new();
    let mut used = 0usize;
    for item in items.into_iter().skip(offset) {
        let size = item.encoded_len().saturating_add(16);
        if !page.is_empty() && used.saturating_add(size) > budget_bytes {
            let next = (offset + page.len()) as u64;
            return (page, Some(next));
        }
        used = used.saturating_add(size);
        page.push(item);
    }
    let next = (offset + page.len() < total).then_some((offset + page.len()) as u64);
    (page, next)
}

#[cfg(test)]
mod tests {
    use super::paginate_by_bytes;

    #[test]
    fn offset_at_or_past_end_returns_empty() {
        let (page, next) = paginate_by_bytes(vec!["a".to_owned()], 1, 1024);
        assert!(page.is_empty());
        assert_eq!(next, None);

        let (page, next) = paginate_by_bytes(vec!["a".to_owned()], 5, 1024);
        assert!(page.is_empty());
        assert_eq!(next, None);
    }

    #[test]
    fn splits_across_pages_and_always_takes_oversized_item() {
        // Each non-empty string encodes as at least 2 bytes plus 16 bytes overhead.
        let items = vec!["a".repeat(20), "b".repeat(20), "c".repeat(20)];
        let (p1, n1) = paginate_by_bytes(items.clone(), 0, 10);
        assert_eq!(p1, vec!["a".repeat(20)]);
        assert_eq!(n1, Some(1));

        let (p2, n2) = paginate_by_bytes(items.clone(), 1, 10);
        assert_eq!(p2, vec!["b".repeat(20)]);
        assert_eq!(n2, Some(2));

        let (p3, n3) = paginate_by_bytes(items, 2, 10);
        assert_eq!(p3, vec!["c".repeat(20)]);
        assert_eq!(n3, None);
    }

    #[test]
    fn fits_multiple_items_within_budget() {
        let items = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        // Encoded len is 3 bytes each + 16 overhead = 19 bytes; budget 40 fits 2 items.
        let (p1, n1) = paginate_by_bytes(items.clone(), 0, 40);
        assert_eq!(p1, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(n1, Some(2));

        let (p2, n2) = paginate_by_bytes(items, 2, 40);
        assert_eq!(p2, vec!["c".to_owned()]);
        assert_eq!(n2, None);
    }
}
