//! Checks everything on the disks in small steps, while files change
//!
//! A scrub reads the pool as it was at its start. Blocks that are freed after that aren't used again before it ends, so they
//! still have what they had. If the pool gets too full for that, the scrub ends without a result.

use crate::pool::{Pool, SNAPSHOT};
use crate::snapshot::Snapshot;
use crate::space::Bits;
use crate::store::{Ptr, UNIT};
use crate::tree::below;
use crate::{Error, Result};
use alloc::rc::Rc;
use alloc::vec::Vec;

/// What a scrub has found so far
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Scrubbed {
    pub blocks: u64,
    /// Copies that were wrong, and were replaced
    pub repaired: u64,
    /// Blocks without a right copy
    pub damaged: u64,
    /// Whether the units in use are the ones that something points to. This is only known at the end.
    pub space_is_right: bool,
}

/// What is still to be read
enum Work {
    /// A node of a tree, and the commit up to which its blocks belong to something else too
    Node(Ptr, u64),
    Data(Ptr),
}

pub struct Scrub {
    /// Blocks aren't used again for as long as this exists.
    token: Rc<()>,
    /// The units in use that nothing was found for yet
    left: Bits,
    work: Vec<Work>,
    found: Scrubbed,
    /// How many units were in use, and how many of them were read
    units: u64,
    read: u64,
    /// Something can't be right about the units in use.
    wrong: bool,
    /// What is below a damaged node isn't known.
    hidden: bool,
}

impl Scrub {
    pub fn found(&self) -> &Scrubbed {
        &self.found
    }

    pub fn is_done(&self) -> bool {
        self.work.is_empty()
    }

    /// How many bytes have to be read, and how many of them were
    pub fn progress(&self) -> (u64, u64) {
        (self.units * UNIT as u64, self.read * UNIT as u64)
    }
}

impl Pool {
    /// There can be one at a time.
    pub fn start_scrub(&mut self) -> Result<Scrub> {
        if self.store.space.keeps() {
            return Err(Error::Busy);
        }
        self.commit()?;
        let table = self.table.save(&mut self.store)?;
        let mut work: Vec<Work> = table.map(|root| Work::Node(root, 0)).into_iter().collect();
        for (id, info) in self.list()? {
            work.extend(info.root.map(|root| Work::Node(root, info.since)));
            work.extend(self.loose(id)?.into_iter().map(Work::Data));
        }
        for (id, value) in self.all_of(SNAPSHOT)? {
            let s = Snapshot::read(id, &value)?;
            work.extend(s.root.map(|root| Work::Node(root, s.since)));
        }
        // Blocks that a snapshot has are in all later states until they die, so newer roots only add newer blocks.
        work.retain(|w| !matches!(w, Work::Node(root, since) if root.birth <= *since));
        let (token, left, units, right) = self.store.space.keep(&mut self.store.raw)?;
        Ok(Scrub { token, left, work, found: Scrubbed::default(), units, read: 0, wrong: !right, hidden: false })
    }

    /// Reads about so many bytes more.
    pub fn scrub_on(&mut self, scrub: &mut Scrub, bytes: usize) -> Result<()> {
        if !self.store.space.is_kept(&scrub.token) {
            return Err(Error::NoSpace);
        }
        let before = self.store.repaired;
        let end = scrub.read + bytes.div_ceil(UNIT) as u64;
        while scrub.read < end {
            let Some(work) = scrub.work.pop() else { break };
            let (Work::Node(ptr, _) | Work::Data(ptr)) = work;
            scrub.found.blocks += 1;
            scrub.read += ptr.units as u64;
            // Every unit in use belongs to one block.
            scrub.wrong |= !scrub.left.clear(ptr.at, ptr.units as u64);
            let whole = match self.store.fetch(&ptr, true) {
                Ok(_) => true,
                Err(Error::Damaged) => false,
                Err(e) => return Err(e),
            };
            scrub.found.damaged += !whole as u64;
            let Work::Node(_, since) = work else { continue };
            // An encrypted node has its pointers at its end, for those who don't have the key.
            let next = match whole {
                true if ptr.node => {
                    self.store.pointers(&ptr).map(|all| all.into_iter().map(|p| (p, p.node)).collect::<Vec<_>>())
                }
                true => self.store.read(&ptr).and_then(|data| below(&data)),
                false => Err(Error::Damaged),
            };
            match next {
                Ok(next) => {
                    let next = next.into_iter().rev().filter(|(p, _)| p.birth > since);
                    scrub.work.extend(next.map(|(p, node)| if node { Work::Node(p, since) } else { Work::Data(p) }));
                }
                Err(Error::Damaged) => {
                    scrub.hidden = true;
                    scrub.found.damaged += whole as u64;
                }
                Err(e) => return Err(e),
            }
        }
        scrub.found.repaired += self.store.repaired - before;
        scrub.found.space_is_right = scrub.is_done() && !scrub.wrong && (scrub.hidden || scrub.left.is_empty());
        Ok(())
    }

    /// All of it at once
    pub fn scrub(&mut self) -> Result<Scrubbed> {
        let mut scrub = self.start_scrub()?;
        self.scrub_on(&mut scrub, usize::MAX / 2)?;
        Ok(scrub.found)
    }
}
