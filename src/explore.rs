//! Which crash states are checked at one crash point.

use std::collections::{BTreeMap, HashSet};

use crate::{
    disk::Ino,
    model::{Pending, Slot},
    rng::Rng,
};

/// The states to check at one crash point, and whether they are all of them.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) states: Vec<Vec<u32>>,
    pub(crate) complete: bool,
}

/// How many states the slots allow, saturating.
pub(crate) fn count(slots: &[Slot]) -> u128 {
    slots
        .iter()
        .fold(1u128, |n, s| n.saturating_mul(u128::from(s.radix())))
}

/// Every state when they fit `cap`; otherwise a fixed list followed by
/// seeded random states, `cap` in all. Depends only on its arguments.
pub(crate) fn plan(pending: &Pending, slots: &[Slot], cap: usize, seed: u64) -> Plan {
    let total = count(slots);
    if total <= cap as u128 {
        return Plan {
            states: every(slots),
            complete: true,
        };
    }
    let mut out = Picked::new(cap);
    let full: Vec<u32> = slots.iter().map(Slot::full).collect();
    let none = vec![0u32; slots.len()];
    let mix = |names: bool, lens: bool, blocks: bool, stale: bool| -> Vec<u32> {
        slots
            .iter()
            .map(|s| {
                let keep = match s {
                    Slot::Names { .. } => names,
                    Slot::Len { .. } => lens,
                    Slot::Block { .. } => blocks,
                    Slot::Stale { .. } => stale,
                };
                if keep { s.full() } else { 0 }
            })
            .collect()
    };
    out.push(none.clone());
    out.push(full.clone());
    out.push(mix(false, true, true, false)); // data without names
    out.push(mix(true, false, false, false)); // names without data
    out.push(mix(true, true, false, false)); // names and lengths, no bytes
    out.push(mix(true, true, false, true)); // and stale bytes in their place

    // Where each pending file operation sits: its blocks, and its file's
    // length slot.
    let mut blocks_of: BTreeMap<(Ino, u32), Vec<(usize, u32)>> = BTreeMap::new();
    let mut len_of: BTreeMap<Ino, usize> = BTreeMap::new();
    for (s, slot) in slots.iter().enumerate() {
        match slot {
            Slot::Block { file, ops, .. } => {
                for (pos, j) in ops.iter().enumerate() {
                    blocks_of
                        .entry((*file, *j))
                        .or_default()
                        .push((s, pos as u32));
                }
            }
            Slot::Len { file, .. } => {
                let _ = len_of.insert(*file, s);
            }
            Slot::Names { .. } | Slot::Stale { .. } => {}
        }
    }
    // Every pending operation, newest first: a crash point differs from the
    // one before it by its newest operations.
    let mut ops: Vec<(usize, Target)> = Vec::new();
    for (file, list) in &pending.files {
        for (j, (event, _)) in list.iter().enumerate() {
            ops.push((*event, Target::File(*file, j as u32)));
        }
    }
    for (s, slot) in slots.iter().enumerate() {
        if let Slot::Names { ops: list } = slot {
            for (pos, i) in list.iter().enumerate() {
                if let Some((event, _)) = pending.names.get(*i as usize) {
                    ops.push((*event, Target::Name(s, pos as u32)));
                }
            }
        }
    }
    ops.sort_unstable_by_key(|op| std::cmp::Reverse(op.0));

    for (_, target) in &ops {
        if out.is_full() {
            break;
        }
        match target {
            Target::Name(s, pos) => {
                let mut lost = full.clone();
                lost[*s] = *pos;
                out.push(lost);
                let mut alone = mix(false, true, true, false);
                alone[*s] = *pos + 1;
                out.push(alone);
            }
            Target::File(file, j) => {
                let empty = Vec::new();
                let touched = blocks_of.get(&(*file, *j)).unwrap_or(&empty);
                let mut lost = full.clone();
                for (s, pos) in touched {
                    lost[*s] = *pos;
                }
                let mut alone = mix(true, false, false, false);
                for (s, pos) in touched {
                    alone[*s] = *pos + 1;
                }
                if let Some(s) = len_of.get(file) {
                    if let Slot::Len { after, .. } = &slots[*s] {
                        alone[*s] = after.get(*j as usize).copied().unwrap_or(0);
                    }
                }
                // Tears: the head of the write reaches the disk and the tail
                // does not, and the other way round.
                let n = touched.len();
                let mut cuts = vec![1, n / 2, n.saturating_sub(1)];
                cuts.retain(|c| *c > 0 && *c < n);
                cuts.dedup();
                for cut in cuts {
                    let mut head = lost.clone();
                    for (s, pos) in &touched[..cut] {
                        head[*s] = *pos + 1;
                    }
                    out.push(head);
                    let mut tail = lost.clone();
                    for (s, pos) in &touched[cut..] {
                        tail[*s] = *pos + 1;
                    }
                    out.push(tail);
                }
                out.push(lost);
                out.push(alone);
            }
        }
    }

    // Seeded random states for the rest: uniform, mostly kept, mostly lost.
    let mut rng = Rng::new(seed);
    let mut tries = cap.saturating_mul(8);
    while !out.is_full() && tries > 0 {
        tries -= 1;
        let bias = rng.below(3);
        let state: Vec<u32> = slots
            .iter()
            .map(|s| {
                let any = rng.below(u64::from(s.radix())) as u32;
                match (bias, rng.below(4)) {
                    (1, 1..) => s.full(),
                    (2, 1..) => 0,
                    _ => any,
                }
            })
            .collect();
        out.push(state);
    }
    Plan {
        states: out.list,
        complete: false,
    }
}

#[derive(Debug, Clone, Copy)]
enum Target {
    /// A pending operation of a file: the file and its index in the list.
    File(Ino, u32),
    /// A pending name change: its slot and its position in it.
    Name(usize, u32),
}

/// Distinct states, at most `cap`.
struct Picked {
    cap: usize,
    list: Vec<Vec<u32>>,
    seen: HashSet<Vec<u32>>,
}

impl Picked {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            list: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn is_full(&self) -> bool {
        self.list.len() >= self.cap
    }

    fn push(&mut self, state: Vec<u32>) {
        if !self.is_full() && self.seen.insert(state.clone()) {
            self.list.push(state);
        }
    }
}

/// Every combination of digits, the first slot changing fastest.
fn every(slots: &[Slot]) -> Vec<Vec<u32>> {
    let mut out = Vec::new();
    let mut digits = vec![0u32; slots.len()];
    loop {
        out.push(digits.clone());
        let mut at = 0;
        loop {
            let Some(slot) = slots.get(at) else {
                return out;
            };
            if digits[at] + 1 < slot.radix() {
                digits[at] += 1;
                break;
            }
            digits[at] = 0;
            at += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        disk::{Event, FileOp, Op, Tree},
        model::Model,
    };

    fn pending(model: &Model, writes: &[(u64, usize)]) -> Pending {
        let mut p = Pending::new(Tree::empty());
        for (i, (offset, len)) in writes.iter().enumerate() {
            let event = Event {
                op: Op::File {
                    file: 2,
                    op: FileOp::Write {
                        offset: *offset,
                        data: Arc::from(vec![7u8; *len]),
                    },
                },
                what: String::new(),
            };
            p.advance(i, &event, model);
        }
        p
    }

    #[test]
    fn test_plan_checks_every_state_when_they_fit() {
        let m = Model::strict().block(4);
        let p = pending(&m, &[(0, 8)]);
        let slots = p.slots(&m);
        // Length (2 values) and two blocks (2 values each).
        assert_eq!(count(&slots), 8);
        let plan = plan(&p, &slots, 8, 1);
        assert!(plan.complete);
        assert_eq!(plan.states.len(), 8);
        let distinct: HashSet<_> = plan.states.iter().collect();
        assert_eq!(distinct.len(), 8);
    }

    #[test]
    fn test_plan_with_no_slots_is_the_one_state() {
        let p = Pending::new(Tree::empty());
        let plan = plan(&p, &[], 4, 1);
        assert!(plan.complete);
        assert_eq!(plan.states, vec![Vec::<u32>::new()]);
    }

    #[test]
    fn test_plan_over_the_cap_is_bounded_distinct_and_starts_with_the_extremes() {
        let m = Model::strict().block(4);
        let p = pending(&m, &[(0, 64), (64, 64)]);
        let slots = p.slots(&m);
        assert!(count(&slots) > 1 << 30);
        let a = plan(&p, &slots, 40, 9);
        assert!(!a.complete);
        assert_eq!(a.states.len(), 40);
        let distinct: HashSet<_> = a.states.iter().collect();
        assert_eq!(distinct.len(), 40);
        assert!(a.states[0].iter().all(|d| *d == 0));
        let full: Vec<u32> = slots.iter().map(Slot::full).collect();
        assert_eq!(a.states[1], full);
        assert!(
            a.states
                .iter()
                .all(|s| s.iter().zip(&slots).all(|(d, sl)| *d < sl.radix()))
        );
        // Same inputs, same plan; another seed, another tail.
        assert_eq!(plan(&p, &slots, 40, 9).states, a.states);
        assert_ne!(plan(&p, &slots, 40, 10).states, a.states);
    }

    #[test]
    fn test_plan_includes_a_head_tear_of_the_newest_write() {
        let m = Model::strict().block(4);
        let p = pending(&m, &[(0, 64), (64, 64)]);
        let slots = p.slots(&m);
        let a = plan(&p, &slots, 64, 1);
        // Blocks 16..32 belong to the second write: first block kept, rest lost,
        // everything of the first write kept.
        let want: Vec<u32> = slots
            .iter()
            .map(|s| match s {
                Slot::Block { block, .. } if *block > 16 => 0,
                _ => s.full(),
            })
            .collect();
        assert!(a.states.contains(&want));
    }
}
