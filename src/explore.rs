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
    states: States,
    pub(crate) complete: bool,
}

/// The states of a plan, by number.
#[derive(Debug)]
enum States {
    /// Every combination of digits, the first slot changing fastest. None
    /// of them is stored: a state's digits are worked out from its number.
    Every { radixes: Vec<u32>, count: usize },
    /// A sample.
    List(Vec<Vec<u32>>),
}

/// The most states one crash point is sampled at. A sample is held in
/// memory, so it has a limit of its own whatever the budget says.
pub(crate) const SAMPLED_MOST: usize = 1 << 16;

impl Plan {
    /// How many states the plan has.
    pub(crate) fn len(&self) -> usize {
        match &self.states {
            States::Every { count, .. } => *count,
            States::List(list) => list.len(),
        }
    }

    /// The digits of state number `state`.
    pub(crate) fn get(&self, state: usize) -> Option<Vec<u32>> {
        match &self.states {
            States::List(list) => list.get(state).cloned(),
            States::Every { radixes, count } => {
                if state >= *count {
                    return None;
                }
                let mut left = state;
                let digits = radixes
                    .iter()
                    .map(|radix| {
                        let radix = (*radix).max(1) as usize;
                        let digit = left % radix;
                        left /= radix;
                        digit as u32
                    })
                    .collect();
                Some(digits)
            }
        }
    }

    /// The number of the state with these digits, in a plan that has every
    /// state.
    pub(crate) fn number_of(&self, digits: &[u32]) -> Option<usize> {
        let States::Every { radixes, count } = &self.states else {
            return None;
        };
        if digits.len() != radixes.len() {
            return None;
        }
        let mut number = 0usize;
        for (digit, radix) in digits.iter().zip(radixes).rev() {
            let radix = (*radix).max(1) as usize;
            if *digit as usize >= radix {
                return None;
            }
            number = number.checked_mul(radix)?.checked_add(*digit as usize)?;
        }
        (number < *count).then_some(number)
    }

    #[cfg(test)]
    fn all(&self) -> Vec<Vec<u32>> {
        (0..self.len()).filter_map(|i| self.get(i)).collect()
    }
}

/// How many states the slots allow, saturating.
pub(crate) fn count(slots: &[Slot]) -> u128 {
    slots
        .iter()
        .fold(1u128, |n, s| n.saturating_mul(u128::from(s.radix())))
}

/// The numbers below `total` in an order the seed picks, none of them
/// stored: the place of each is worked out when it is asked for. A second
/// crash has more states than can be listed, and its share of the budget
/// is a handful of them.
#[derive(Debug)]
pub(crate) struct Shuffle {
    total: u128,
    /// Half the bits the numbers are mixed in.
    half: u32,
    keys: [u64; 4],
}

impl Shuffle {
    pub(crate) fn new(total: u128, seed: u64) -> Self {
        let bits = 128 - total.saturating_sub(1).leading_zeros();
        let mut rng = Rng::new(seed);
        Self {
            total,
            half: bits.div_ceil(2).max(1),
            keys: [rng.next(), rng.next(), rng.next(), rng.next()],
        }
    }

    /// The number in place `index`. Each number below the total is in
    /// exactly one place. `index` is to be below the total.
    pub(crate) fn at(&self, index: u128) -> u128 {
        // Four rounds that swap and mix the two halves change the numbers
        // of a power of four among themselves. One that lands past the
        // total is sent round again: it comes back inside, because the
        // first one was.
        let mask = (1u128 << self.half) - 1;
        let mut x = index;
        loop {
            let (mut left, mut right) = (x >> self.half, x & mask);
            for key in self.keys {
                let mut z = (right as u64) ^ key;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                (left, right) = (right, left ^ (u128::from(z) & mask));
            }
            x = (left << self.half) | right;
            if x < self.total || self.total == 0 {
                return x;
            }
        }
    }
}

/// How many states [`plan`] gives for `pending` within `cap`, and whether
/// they are all of them, when that can be said without building the plan:
/// with `cap` or more pending writes of bytes it is a sample of `cap`
/// states, [`SAMPLED_MOST`] at most.
///
/// Why it is exactly that many. Each of those writes is in the list of at
/// least one block, so the states number more than `cap` and the plan is a
/// sample. For each write the sample takes, among others, the state that
/// loses that write and what came after it in its blocks, and keeps the
/// rest. Two writes give two different such states: in a block both are
/// in, they keep different numbers of its operations, and in a block only
/// one is in, the other keeps all of them. So the sample is full before the
/// writes run out, and nothing is left to the seed.
pub(crate) fn plan_size_if_known(pending: &Pending, cap: usize) -> Option<(usize, bool)> {
    (cap > 0 && pending.writes_at_least(cap)).then(|| (cap.min(SAMPLED_MOST), false))
}

/// Every state when they fit `cap`; otherwise a fixed list followed by
/// seeded random states, `cap` in all and at most [`SAMPLED_MOST`]. Depends
/// only on its arguments.
pub(crate) fn plan(pending: &Pending, slots: &[Slot], cap: usize, seed: u64) -> Plan {
    let total = count(slots);
    if total <= cap as u128 {
        return Plan {
            states: States::Every {
                radixes: slots.iter().map(Slot::radix).collect(),
                count: total as usize,
            },
            complete: true,
        };
    }
    let cap = cap.min(SAMPLED_MOST);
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
    // Stable: operations a failed sync dropped share its number, and their
    // order is to be the same on every toolchain.
    ops.sort_by_key(|op| std::cmp::Reverse(op.0));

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
                    // The same tear with the file ending at it: the length
                    // moved on with the blocks that reached the disk.
                    let ends_at = touched.get(cut).and_then(|(s, _)| match &slots[*s] {
                        Slot::Block { block, .. } => Some(*block),
                        _ => None,
                    });
                    let short = len_of.get(file).and_then(|s| match &slots[*s] {
                        Slot::Len { lens, inside, .. } => inside
                            .iter()
                            .position(|(op, before)| op == j && Some(*before) == ends_at)
                            .map(|k| (*s, (lens.len() - inside.len() + k) as u32)),
                        _ => None,
                    });
                    if let Some((s, digit)) = short {
                        let mut ends = head.clone();
                        ends[s] = digit;
                        out.push(ends);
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
        states: States::List(out.list),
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

/// Every combination of digits, the first slot changing fastest: the list
/// a complete plan stands for.
#[cfg(test)]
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
        // Length (3 values: before the write, after it, and after its first
        // block) and two blocks (2 values each).
        assert_eq!(count(&slots), 12);
        let plan = plan(&p, &slots, 12, 1);
        assert!(plan.complete);
        assert_eq!(plan.len(), 12);
        // A complete plan is the same list, in the same order, as counting
        // through the digits.
        assert_eq!(plan.all(), every(&slots));
        assert_eq!(plan.get(12), None);
        let states = plan.all();
        let distinct: HashSet<_> = states.iter().collect();
        assert_eq!(distinct.len(), 12);
    }

    #[test]
    fn test_plan_with_no_slots_is_the_one_state() {
        let p = Pending::new(Tree::empty());
        let plan = plan(&p, &[], 4, 1);
        assert!(plan.complete);
        assert_eq!(plan.all(), vec![Vec::<u32>::new()]);
    }

    #[test]
    fn test_plan_over_the_cap_is_bounded_distinct_and_starts_with_the_extremes() {
        let m = Model::strict().block(4);
        let p = pending(&m, &[(0, 64), (64, 64)]);
        let slots = p.slots(&m);
        assert!(count(&slots) > 1 << 30);
        let a = plan(&p, &slots, 40, 9);
        assert!(!a.complete);
        let a = a.all();
        assert_eq!(a.len(), 40);
        let distinct: HashSet<_> = a.iter().collect();
        assert_eq!(distinct.len(), 40);
        assert!(a[0].iter().all(|d| *d == 0));
        let full: Vec<u32> = slots.iter().map(Slot::full).collect();
        assert_eq!(a[1], full);
        assert!(
            a.iter()
                .all(|s| s.iter().zip(&slots).all(|(d, sl)| *d < sl.radix()))
        );
        // Same inputs, same plan; another seed, another tail.
        assert_eq!(plan(&p, &slots, 40, 9).all(), a);
        assert_ne!(plan(&p, &slots, 40, 10).all(), a);
    }

    #[test]
    fn test_plan_includes_a_head_tear_of_the_newest_write() {
        let m = Model::strict().block(4);
        let p = pending(&m, &[(0, 64), (64, 64)]);
        let slots = p.slots(&m);
        let a = plan(&p, &slots, 64, 1).all();
        // Blocks 16..32 belong to the second write: first block kept, rest lost,
        // everything of the first write kept.
        let want: Vec<u32> = slots
            .iter()
            .map(|s| match s {
                Slot::Block { block, .. } if *block > 16 => 0,
                _ => s.full(),
            })
            .collect();
        assert!(a.contains(&want));
    }

    #[test]
    fn test_a_complete_plan_of_a_billion_states_stores_none_of_them() {
        let m = Model::strict().block(4);
        // 30 blocks and a length: 2^30 block choices for each length.
        let p = pending(&m, &[(0, 120)]);
        let slots = p.slots(&m);
        let total = count(&slots);
        assert!(total > 1 << 30);
        let plan = plan(&p, &slots, usize::MAX, 1);
        assert!(plan.complete);
        assert_eq!(plan.len() as u128, total);
        // The first is everything lost. The last has every block, and the
        // last length there is: the one that ends before the last block.
        assert!(plan.get(0).unwrap().iter().all(|d| *d == 0));
        let full: Vec<u32> = slots.iter().map(Slot::full).collect();
        let last = plan.get(plan.len() - 1).unwrap();
        assert_eq!(last[1..], full[1..]);
        assert_eq!(last[0], slots[0].radix() - 1);
        // Everything kept is one of them.
        let all_kept = (0..plan.len())
            .rev()
            .find(|i| plan.get(*i).unwrap() == full);
        assert!(all_kept.is_some());
        assert_eq!(plan.get(plan.len()), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "builds 65,536 states")]
    fn test_a_sample_has_a_limit_of_its_own() {
        let m = Model::strict().block(4);
        // More states than a usize counts.
        let p = pending(&m, &[(0, 400)]);
        let slots = p.slots(&m);
        assert!(count(&slots) > u128::from(u64::MAX));
        let plan = plan(&p, &slots, usize::MAX, 1);
        assert!(!plan.complete);
        assert_eq!(plan.len(), SAMPLED_MOST);
    }

    #[test]
    fn test_the_number_of_a_state_is_the_one_that_gives_its_digits() {
        let plan = Plan {
            states: States::Every {
                radixes: vec![3, 1, 4, 2],
                count: 24,
            },
            complete: true,
        };
        for state in 0..24 {
            let digits = plan.get(state).unwrap();
            assert_eq!(plan.number_of(&digits), Some(state));
        }
        assert_eq!(plan.number_of(&[3, 0, 0, 0]), None);
        assert_eq!(plan.number_of(&[0, 0, 0]), None);
        let sampled = Plan {
            states: States::List(vec![vec![0, 0]]),
            complete: false,
        };
        assert_eq!(sampled.number_of(&[0, 0]), None);
    }

    #[test]
    fn test_a_shuffle_puts_every_number_in_one_place() {
        for total in (1u128..=70).chain([255, 256, 257, 1000]) {
            for seed in [0u64, 1, 99] {
                let shuffle = Shuffle::new(total, seed);
                let mut places: Vec<u128> = (0..total).map(|i| shuffle.at(i)).collect();
                places.sort_unstable();
                assert_eq!(
                    places,
                    (0..total).collect::<Vec<_>>(),
                    "total {total}, seed {seed}"
                );
            }
        }
        // The seed picks the order, and the same seed the same order.
        let order = |seed| -> Vec<u128> {
            let shuffle = Shuffle::new(1000, seed);
            (0..1000).map(|i| shuffle.at(i)).collect()
        };
        assert_eq!(order(7), order(7));
        assert_ne!(order(7), order(8));
        assert_ne!(order(7), (0..1000).collect::<Vec<_>>());
    }

    #[test]
    fn test_a_shuffle_of_more_numbers_than_can_be_listed_stays_below_the_total() {
        for total in [1u128 << 40, (1u128 << 64) + 12_345, u128::MAX] {
            let shuffle = Shuffle::new(total, 3);
            let mut seen = std::collections::HashSet::new();
            for index in 0..200u128 {
                let place = shuffle.at(index);
                assert!(place < total);
                assert!(seen.insert(place), "total {total}, place {index}");
            }
        }
    }

    /// Where the size of a plan is said without building it, the plan that
    /// is built has that size: random writes, cuts, syncs and failed syncs
    /// over a few files, under each rule, for small and large budgets.
    #[test]
    fn test_a_plan_size_known_without_the_plan_is_the_size_of_the_plan() {
        let mut rng = Rng::new(0x00C0_FFEE);
        // Miri gets two rounds: a plan is slow to build there.
        let rounds = if cfg!(miri) { 2 } else { 1500 };
        let (mut known, mut unknown) = (0u32, 0u32);
        for round in 0..rounds {
            let m = match round % 4 {
                0 => Model::strict(),
                1 => Model::ordered(),
                2 => Model::unordered(),
                _ => Model::strict().stale(true),
            }
            .block([4, 16, 64][(round % 3) as usize]);
            let mut p = Pending::new(Tree::empty());
            for i in 0..rng.below(40) as usize + 1 {
                let file = 2 + rng.below(3);
                let op = match rng.below(12) {
                    0 => Op::SyncFile { file },
                    1 => Op::SyncFailed { file },
                    2 => Op::File {
                        file,
                        op: FileOp::SetLen {
                            len: rng.below(200),
                        },
                    },
                    // A write of nothing is pending and is no choice.
                    3 => Op::File {
                        file,
                        op: FileOp::Write {
                            offset: rng.below(200),
                            data: Arc::from(Vec::new()),
                        },
                    },
                    _ => Op::File {
                        file,
                        op: FileOp::Write {
                            offset: rng.below(200),
                            data: Arc::from(vec![round as u8; rng.below(90) as usize + 1]),
                        },
                    },
                };
                let event = Event {
                    op,
                    what: String::new(),
                };
                p.advance(i, &event, &m);
                for cap in [1usize, 2, 3, 5, 16, 64] {
                    let Some((size, complete)) = plan_size_if_known(&p, cap) else {
                        unknown += 1;
                        continue;
                    };
                    known += 1;
                    let slots = p.slots(&m);
                    assert!(count(&slots) > cap as u128, "round {round}, cap {cap}");
                    let built = plan(&p, &slots, cap, u64::from(round) ^ i as u64);
                    assert_eq!(built.len(), size, "round {round}, cap {cap}");
                    assert_eq!(built.complete, complete, "round {round}, cap {cap}");
                }
            }
        }
        // Both happen often enough for the test to mean something.
        assert!(
            cfg!(miri) || (known > rounds * 5 && unknown > rounds * 5),
            "{known} {unknown}"
        );
    }

    #[test]
    fn test_no_plan_size_is_known_for_a_budget_the_writes_do_not_reach() {
        let m = Model::strict().block(4);
        let p = pending(&m, &[(0, 4), (4, 4), (8, 4)]);
        assert_eq!(plan_size_if_known(&p, 3), Some((3, false)));
        assert_eq!(plan_size_if_known(&p, 4), None);
        assert_eq!(plan_size_if_known(&p, 0), None);
        assert_eq!(plan_size_if_known(&Pending::new(Tree::empty()), 1), None);
        assert_eq!(
            plan_size_if_known(&p, 3).map(|(n, _)| n),
            Some(plan(&p, &p.slots(&m), 3, 9).len())
        );
    }
}
