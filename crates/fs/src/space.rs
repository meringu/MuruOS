//! Which units of the disk are in use
//!
//! A bit for each unit, in groups of one block. Each group has two places on the disk, which are written in turns, so that the
//! bits of the last commit are still there if the next one is cut off. A free of one commit can only be used again two
//! commits later, because the last two starts have to stay complete.

use crate::store::{Raw, UNIT};
use crate::sum::sum;
use crate::{Error, Result};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::ops::Range;

const WORDS: usize = (UNIT - 16) / 8;
/// How many units a group has
pub const GROUP: u64 = WORDS as u64 * 64;

struct Group {
    bits: Box<[u64; WORDS]>,
    /// Which of the two places has the bits of the last commit
    slot: u64,
    dirty: bool,
}

pub struct Space {
    /// Where the groups are on the disk, and how many units there are for all purposes
    start: u64,
    units: u64,
    groups: Vec<Option<Group>>,
    /// The commit that the groups are read from
    from: u64,
    /// Where to look next
    next: u64,
    pub free: u64,
    /// Free, but not to be used yet: where, how many, and in which commit they were freed
    held: BTreeMap<u64, (u64, u64)>,
    pub held_units: u64,
    /// While this exists, nothing that is freed is used again.
    keeper: Weak<()>,
}

/// A bit for each unit, in memory. In boxes, since one large piece of memory can be hard to find.
#[allow(clippy::vec_box)]
pub struct Bits(Vec<Box<[u64; WORDS]>>);

impl Bits {
    /// Removes units. False if not all of them were there.
    pub fn clear(&mut self, at: u64, units: u64) -> bool {
        let mut all = true;
        for unit in at..at.saturating_add(units) {
            let Some(group) = self.0.get_mut((unit / GROUP) as usize) else { return false };
            let (word, bit) = (&mut group[(unit % GROUP / 64) as usize], 1 << (unit % 64));
            all &= *word & bit != 0;
            *word &= !bit;
        }
        all
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|group| group.iter().all(|word| *word == 0))
    }
}

pub fn groups(units: u64) -> u64 {
    units.div_ceil(GROUP)
}

impl Space {
    pub fn new(start: u64, units: u64, from: u64, free: u64) -> Space {
        let groups = (0..groups(units)).map(|_| None).collect();
        Space { start, units, groups, from, next: 0, free, held: BTreeMap::new(), held_units: 0, keeper: Weak::new() }
    }

    /// Everything free but the first units and the last ones, for a new pool
    pub fn empty(start: u64, units: u64, last: u64) -> Space {
        let mut space = Space::new(start, units, 0, units);
        let first = space.first();
        for group in &mut space.groups {
            *group = Some(Group { bits: Box::new([0; WORDS]), slot: 1, dirty: true });
        }
        for unit in (0..first).chain(units - last..units).chain(units..space.groups.len() as u64 * GROUP) {
            space.mark_known(unit);
        }
        space.free = units - first - last;
        space
    }

    fn mark_known(&mut self, unit: u64) -> bool {
        let group = self.groups[(unit / GROUP) as usize].as_mut().expect("it was made in memory");
        let (word, bit) = ((unit % GROUP / 64) as usize, 1 << (unit % 64));
        let new = group.bits[word] & bit == 0;
        group.bits[word] |= bit;
        new
    }

    pub fn units(&self) -> u64 {
        self.units
    }

    /// Where the log is
    pub fn log(&self) -> Range<u64> {
        let start = self.start + 2 * groups(self.units);
        start..start + (self.units / 64).clamp(4, 2048)
    }

    /// The first unit that blocks can have
    pub fn first(&self) -> u64 {
        self.log().end
    }

    fn group(&mut self, raw: &mut Raw, n: usize) -> Result<&mut Group> {
        if self.groups[n].is_none() {
            let mut best: Option<(u64, Group)> = None;
            for slot in 0..2 {
                // A disk of a mirror can have an older one, so all of them are asked.
                for disk in 0..raw.disks.len() {
                    let mut data = alloc::vec![0; UNIT];
                    if raw.read_from(disk, self.start + 2 * n as u64 + slot, &mut data).is_err() {
                        continue;
                    }
                    let word = |i: usize| u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
                    let commit = word(1);
                    let fits = word(0) == sum(&data[8..]) && commit <= self.from;
                    if fits && best.as_ref().is_none_or(|b| b.0 < commit) {
                        let mut bits = Box::new([0; WORDS]);
                        bits.iter_mut().enumerate().for_each(|(i, w)| *w = word(i + 2));
                        best = Some((commit, Group { bits, slot, dirty: false }));
                    }
                }
            }
            self.groups[n] = Some(best.ok_or(Error::Damaged)?.1);
        }
        Ok(self.groups[n].as_mut().unwrap())
    }

    /// Finds units that follow each other.
    pub fn take(&mut self, raw: &mut Raw, units: u64) -> Result<u64> {
        let all = self.groups.len() as u64;
        let first = self.next / GROUP;
        // The first group again at the end, for what is before `next`.
        for i in 0..=all {
            let n = (first + i) % all;
            let from = if i == 0 { self.next % GROUP } else { 0 };
            if let Some(at) = self.find(raw, n, from, units)? {
                self.set(raw, at, units, true)?;
                self.next = (at + units) % self.units;
                return Ok(at);
            }
        }
        Err(Error::NoSpace)
    }

    fn find(&mut self, raw: &mut Raw, n: u64, mut at: u64, units: u64) -> Result<Option<u64>> {
        let bits = self.group(raw, n as usize)?.bits.clone();
        let mut run = 0;
        while at < GROUP {
            let word = bits[(at / 64) as usize];
            if word == u64::MAX && at % 64 == 0 {
                (run, at) = (0, at + 64);
                continue;
            }
            run = if word >> (at % 64) & 1 == 0 { run + 1 } else { 0 };
            at += 1;
            if run == units {
                let start = n * GROUP + at - units;
                match self.held.range(..start + units).next_back() {
                    Some((&held, &(count, _))) if held + count > start => {
                        (run, at) = (0, held + count - n * GROUP);
                    }
                    _ => return Ok(Some(start)),
                }
            }
        }
        Ok(None)
    }

    fn set(&mut self, raw: &mut Raw, at: u64, units: u64, used: bool) -> Result<()> {
        let group = self.group(raw, (at / GROUP) as usize)?;
        for unit in at % GROUP..at % GROUP + units {
            let (word, bit) = ((unit / 64) as usize, 1u64 << (unit % 64));
            // A unit that is freed twice, or taken twice, means that the pool is damaged.
            if (group.bits[word] & bit != 0) == used {
                return Err(Error::Damaged);
            }
            group.bits[word] ^= bit;
        }
        group.dirty = true;
        self.free = if used { self.free - units } else { self.free + units };
        Ok(())
    }

    /// Gives units back. `at_once` if no commit has ever had them.
    pub fn give(&mut self, raw: &mut Raw, at: u64, units: u64, commit: u64, at_once: bool) -> Result<()> {
        self.set(raw, at, units, false)?;
        if !at_once {
            self.held.insert(at, (units, commit));
            self.held_units += units;
        } else {
            raw.discard(at, units);
        }
        Ok(())
    }

    /// Writes the groups that have changed to their other places.
    pub fn save(&mut self, raw: &mut Raw, commit: u64) -> Result<()> {
        for (n, group) in self.groups.iter_mut().enumerate() {
            let Some(group) = group.as_mut().filter(|g| g.dirty) else { continue };
            let mut data = alloc::vec![0; UNIT];
            data[8..16].copy_from_slice(&commit.to_le_bytes());
            for (to, word) in data[16..].as_chunks_mut::<8>().0.iter_mut().zip(group.bits.iter()) {
                *to = word.to_le_bytes();
            }
            let sum = sum(&data[8..]);
            data[..8].copy_from_slice(&sum.to_le_bytes());
            raw.write(self.start + 2 * n as u64 + (1 - group.slot), &data)?;
        }
        Ok(())
    }

    /// After the start of a commit is on the disk
    pub fn saved(&mut self, raw: &mut Raw, commit: u64) {
        for group in self.groups.iter_mut().flatten().filter(|g| g.dirty) {
            (group.slot, group.dirty) = (1 - group.slot, false);
        }
        self.from = commit;
        let kept = self.keeps();
        let held = &mut self.held_units;
        self.held.retain(|&at, &mut (units, freed)| {
            let keep = kept || freed >= commit;
            if !keep {
                *held -= units;
                raw.discard(at, units);
            }
            keep
        });
    }

    /// From now on nothing that is freed is used again, for as long as the token exists or until `let_go`. Gives the units that
    /// blocks have now, how many those are, and whether their number is right.
    pub fn keep(&mut self, raw: &mut Raw) -> Result<(Rc<()>, Bits, u64, bool)> {
        let mut used = Vec::new();
        for n in 0..self.groups.len() {
            used.push(self.group(raw, n)?.bits.clone());
        }
        let mut used = Bits(used);
        let (first, end) = (self.first(), self.units - crate::pool::places_at_end());
        let mut right = used.clear(0, first);
        right &= used.clear(end, self.groups.len() as u64 * GROUP - end);
        let units = used.0.iter().flat_map(|group| group.iter()).map(|word| word.count_ones() as u64).sum();
        right &= end - first == self.free + units;
        let token = Rc::new(());
        self.keeper = Rc::downgrade(&token);
        Ok((token, used, units, right))
    }

    pub fn keeps(&self) -> bool {
        self.keeper.strong_count() > 0
    }

    pub fn is_kept(&self, token: &Rc<()>) -> bool {
        core::ptr::eq(self.keeper.as_ptr(), Rc::as_ptr(token))
    }

    /// Lets everything that was freed be used again. Says whether anything kept it from that.
    pub fn let_go(&mut self) -> bool {
        let kept = self.keeps();
        self.keeper = Weak::new();
        kept
    }
}
