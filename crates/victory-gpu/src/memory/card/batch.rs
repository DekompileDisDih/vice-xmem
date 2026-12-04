use std::collections::BTreeMap;

/// Disjoint dword ranges written since the last global UAV barrier. The key
/// identifies the committed destination allocation, not a guest address.
#[derive(Default)]
pub(super) struct Batch(BTreeMap<(usize, u32), u32>);

impl Batch {
    /// Records a job and returns whether it needs a barrier before it.
    pub(super) fn push(&mut self, page: usize, first: u32, end: u32) -> bool {
        let first = first / 4;
        let end = end.div_ceil(4);
        // The last range starting before the new end is the only one that
        // can overlap: ranges for this page have been disjoint so far.
        let overlap = self
            .0
            .range((page, 0)..(page, end))
            .next_back()
            .is_some_and(|(_, &previous_end)| previous_end > first);
        if overlap {
            self.0.clear();
        }
        self.0.insert((page, first), end);
        overlap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_bytes_of_the_same_dword_need_a_barrier() {
        let mut batch = Batch::default();
        assert!(!batch.push(1, 0, 1));
        assert!(!batch.push(2, 0, 4));
        assert!(!batch.push(1, 4, 8));
        assert!(batch.push(1, 1, 2));
        assert!(!batch.push(1, 4, 8));
        assert!(batch.push(1, 0, 8));
    }

    #[test]
    fn batched_merges_match_serial_merges() {
        let mut random = 17u32;
        let mut next = || {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random
        };
        for _ in 0..256 {
            let mut batch = Batch::default();
            let mut serial = [[[1u8; 64]; 2]; 4];
            let mut merged = serial;
            let mut pending: Vec<(usize, usize, usize, bool, usize)> = Vec::new();
            let apply = |pages: &mut [[[u8; 64]; 2]; 4],
                         (p, first, end, fresh, seed): (usize, usize, usize, bool, usize)| {
                let [out, previous] = &mut pages[p];
                for at in first..end {
                    let value = (seed ^ at) as u8;
                    if fresh || previous[at] != value {
                        previous[at] = value;
                        out[at] = value;
                    }
                }
            };
            for _ in 0..200 {
                let p = (next() % 4) as usize;
                let first = (next() % 64) as usize;
                let end = first + 1 + (next() as usize % (64 - first));
                let job = (p, first, end, next().is_multiple_of(3), next() as usize);
                apply(&mut serial, job);
                let overlap = pending.iter().any(|&(old, a, b, _, _)| {
                    p == old && first / 4 < b.div_ceil(4) && a / 4 < end.div_ceil(4)
                });
                assert_eq!(batch.push(p, first as u32, end as u32), overlap);
                if overlap {
                    for job in pending.drain(..).rev() {
                        apply(&mut merged, job);
                    }
                }
                pending.push(job);
            }
            for job in pending.into_iter().rev() {
                apply(&mut merged, job);
            }
            assert_eq!(merged, serial);
        }
    }
}
