//! Range-compacted ack cursor (`AckRangeSet`) bounding memory & JSON cursor
//! size under arbitrary out-of-order AMQP 0-9-1 acknowledgements (`18-2`).
//!
//! Stores disjoint inclusive intervals `[lo..=hi]` in a `BTreeMap<u64, u64>`
//! (`lo -> hi`). Even if offset 0 stays unacked while offsets `1..=100_000` are
//! acked out of order, they coalesce into a single `(1, 100_000)` interval (16 B).

use std::collections::BTreeMap;

use super::broker_store::QueueCursor;

/// Hard upper bound on disjoint acked intervals kept in memory / persisted cursor.
/// If an adversarial workload creates >8,192 alternating unacked/acked holes,
/// tail intervals are dropped conservatively (at-least-once safe, `RPO=0`).
pub const MAX_ACK_RANGES: usize = 8_192;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AckRangeSet {
    ranges: BTreeMap<u64, u64>,
}

impl AckRangeSet {
    pub fn from_cursor(cur: &QueueCursor) -> Self {
        let mut set = Self::default();
        for &(lo, hi) in &cur.acked_ranges {
            if lo <= hi && hi >= cur.head_offset {
                set.insert_range(lo.max(cur.head_offset), hi);
            }
        }
        for &off in &cur.acked_offsets {
            if off >= cur.head_offset {
                set.insert(off);
            }
        }
        set
    }

    pub fn to_cursor(&self, head_offset: u64) -> QueueCursor {
        QueueCursor {
            head_offset,
            acked_offsets: Vec::new(),
            acked_ranges: self.ranges.iter().map(|(&lo, &hi)| (lo, hi)).collect(),
        }
    }

    #[inline]
    pub fn interval_count(&self) -> usize {
        self.ranges.len()
    }

    #[inline]
    pub fn contains(&self, offset: u64) -> bool {
        self.ranges
            .range(..=offset)
            .next_back()
            .is_some_and(|(_, &hi)| offset <= hi)
    }

    pub fn insert(&mut self, offset: u64) {
        self.insert_range(offset, offset);
    }

    pub fn insert_range(&mut self, mut lo: u64, mut hi: u64) {
        if lo > hi {
            return;
        }
        if let Some((&prev_lo, &prev_hi)) = self.ranges.range(..=lo).next_back() {
            if prev_hi >= hi {
                return;
            }
            if prev_hi.saturating_add(1) >= lo {
                self.ranges.remove(&prev_lo);
                lo = prev_lo;
                hi = hi.max(prev_hi);
            }
        }
        let mut to_merge = Vec::new();
        for (&next_lo, &next_hi) in self.ranges.range(lo..) {
            if next_lo <= hi.saturating_add(1) {
                hi = hi.max(next_hi);
                to_merge.push(next_lo);
            } else {
                break;
            }
        }
        for k in to_merge {
            self.ranges.remove(&k);
        }
        self.ranges.insert(lo, hi);
        while self.ranges.len() > MAX_ACK_RANGES {
            let _ = self.ranges.pop_last();
        }
    }

    /// Advance `head_offset` past any contiguous acked prefix at `<= *head_offset`.
    /// Returns `true` iff `head_offset` moved forward.
    pub fn advance_head(&mut self, head_offset: &mut u64) -> bool {
        let mut advanced = false;
        while let Some((&lo, &hi)) = self.ranges.first_key_value() {
            if lo > *head_offset {
                break;
            }
            self.ranges.pop_first();
            if hi >= *head_offset {
                *head_offset = hi.saturating_add(1);
                advanced = true;
            }
        }
        advanced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_order_hundred_thousand_acks_collapse_to_one_interval() {
        let mut head = 0u64;
        let mut set = AckRangeSet::default();
        // Offset 0 stays unacked; offsets 1..=100_000 arrive in reverse & interleaved order.
        for off in (1..=100_000u64).rev() {
            set.insert(off);
        }
        assert_eq!(set.interval_count(), 1);
        assert!(!set.contains(0));
        assert!(set.contains(1));
        assert!(set.contains(50_000));
        assert!(set.contains(100_000));
        assert!(!set.advance_head(&mut head));
        assert_eq!(head, 0);

        let cur = set.to_cursor(head);
        assert_eq!(cur.acked_ranges, vec![(1, 100_000)]);
        assert!(cur.acked_offsets.is_empty());

        // Acking offset 0 collapses the entire 100,001-message prefix in O(1).
        set.insert(0);
        assert!(set.advance_head(&mut head));
        assert_eq!(head, 100_001);
        assert_eq!(set.interval_count(), 0);
    }

    #[test]
    fn alternating_holes_respect_max_ack_ranges_cap() {
        let mut set = AckRangeSet::default();
        for i in 0..(MAX_ACK_RANGES as u64 + 200) {
            set.insert(i * 2 + 1);
        }
        assert!(set.interval_count() <= MAX_ACK_RANGES);
    }

    #[test]
    fn legacy_acked_offsets_json_migrates_seamlessly() {
        let legacy: QueueCursor =
            serde_json::from_str(r#"{"head_offset":5,"acked_offsets":[6,7,8,10]}"#).unwrap();
        let mut set = AckRangeSet::from_cursor(&legacy);
        assert_eq!(set.interval_count(), 2);
        assert!(set.contains(7));
        assert!(!set.contains(9));
        let mut head = legacy.head_offset;
        set.insert(5);
        assert!(set.advance_head(&mut head));
        assert_eq!(head, 9);
        assert!(set.contains(10));
    }
}
