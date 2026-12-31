//! Canonical physical mappings independent of refcount-induced extent boundaries.

// Keep physical order; never merge across a gap. Reject arithmetic wrap and
// empty intervals rather than guessing at a malformed or unsupported map.
pub(crate) fn append(runs: &mut Vec<(u64, u64)>, start: u64, len: u64) -> Option<()> {
    start.checked_add(len)?;
    if len == 0 { return None; }
    if let Some((lcn, n)) = runs.last_mut() {
        if lcn.checked_add(*n)? == start {
            *n = n.checked_add(len)?;
            return Some(());
        }
    }
    runs.push((start, len));
    Some(())
}

#[cfg(test)]
mod tests {
    use super::append;
    #[test]
    fn extent_boundaries_not_identity_but_gaps_and_order_are() {
        let mut a = vec![];
        for (l, n) in [(50, 3), (76, 5)] { append(&mut a, l, n).unwrap(); }
        let mut b = vec![];
        for (l, n) in [(50, 1), (51, 2), (76, 2), (78, 3)] { append(&mut b, l, n).unwrap(); }
        assert_eq!(a, b);
        assert_ne!(a, vec![(76, 5), (50, 3)]);
        assert_ne!(a, vec![(50, 8)]);
        assert_eq!(append(&mut b, u64::MAX, 1), None);
        assert_eq!(append(&mut b, 50, 0), None);
    }
}
