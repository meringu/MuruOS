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
}

pub fn groups(units: u64) -> u64 {
    units.div_ceil(GROUP)
}

impl Space {
    pub fn new(start: u64, units: u64, from: u64, free: u64) -> Space {
        let groups = (0..groups(units)).map(|_| None).collect();
        Space { start, units, groups, from, next: 0, free, held: BTreeMap::new(), held_units: 0 }
    }

    /// Everything free but the first units and the last ones, for a new pool or to count again.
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

    pub fn start(&self) -> u64 {
        self.start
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

    /// Marks units in a space from `empty`. False if one was in use already.
    pub fn count(&mut self, at: u64, units: u64) -> bool {
        if at.checked_add(units).is_none_or(|end| end > self.units) {
            return false;
        }
        let new = (at..at + units).filter(|&unit| self.mark_known(unit)).count() as u64 == units;
        self.free = self.free.saturating_sub(units);
        new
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
        let held = &mut self.held_units;
        self.held.retain(|&at, &mut (units, freed)| {
            let keep = freed >= commit;
            if !keep {
                *held -= units;
                raw.discard(at, units);
            }
            keep
        });
    }

    /// Whether another space has the same units in use
    pub fn same(&mut self, raw: &mut Raw, other: &Space) -> Result<bool> {
        for (n, counted) in other.groups.iter().enumerate() {
            let counted = counted.as_ref().expect("it was made in memory");
            if self.group(raw, n)?.bits != counted.bits {
                return Ok(false);
            }
        }
        Ok(self.free == other.free)
    }
}
