//! The references of a message, and the fields that name them.
//!
//! A message names a reference by its position, counted from 0, in a field that the schema marks
//! `(heph.ref)`. On both sides, at every protocol number, a message and its references have to fit
//! each other exactly. A position past the end, one that two fields name, and a reference that no
//! field names each fail the call. Every reference is still ended, since whoever finds the fault
//! owns them.

use crate::codec::{Bad, What};
use std::collections::BTreeSet;

/// The references of a message, as a session holds them.
pub trait Refs: Default + Send + 'static {
    /// How many the message has.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Those at `positions`, in this order; the others are ended. Each position is there, and none
    /// is asked for twice.
    #[must_use = "what is not kept is ended"]
    fn arrange(self, positions: &[usize]) -> Self;
}

/// The positions that the fields of one message name. The first 64 are kept without an allocation.
#[derive(Debug, Default)]
pub struct Positions {
    count: usize,
    low: u64,
    high: BTreeSet<u32>,
    highest: Option<(&'static str, u32)>,
    twice: Option<(&'static str, u32)>,
}

impl Positions {
    /// A field that is set names this position.
    #[doc(hidden)]
    pub fn add(&mut self, at: &'static str, position: u32) {
        self.count += 1;
        let is_new = match 1_u64.checked_shl(position) {
            Some(bit) => {
                let is_new = self.low & bit == 0;
                self.low |= bit;
                is_new
            }
            None => self.high.insert(position),
        };
        if !is_new && self.twice.is_none() {
            self.twice = Some((at, position));
        }
        if self.highest.is_none_or(|(_, highest)| highest < position) {
            self.highest = Some((at, position));
        }
    }

    fn names(&self, position: u32) -> bool {
        match 1_u64.checked_shl(position) {
            Some(bit) => self.low & bit != 0,
            None => self.high.contains(&position),
        }
    }

    /// Fails unless each of a message's `length` references is named, and once.
    pub(crate) fn check(&self, length: usize) -> Result<(), Bad> {
        self.check_named(length)?;
        // The named positions are all different and all there, so `count` references are named.
        if self.count == length {
            return Ok(());
        }
        let unnamed = (0..).find(|position| !self.names(*position));
        let what = What::UnnamedReference(unnamed.unwrap_or(u32::MAX));
        let at = "the message";
        Err(Bad { at, what })
    }

    /// Fails unless each position is one of `length` references, and is named once. A reference that
    /// no field names is no fault: a converter may leave out the field that did.
    pub(crate) fn check_named(&self, length: usize) -> Result<(), Bad> {
        let is_there = |position| usize::try_from(position).is_ok_and(|at| at < length);
        if let Some((at, position)) = self.highest
            && !is_there(position)
        {
            let what = What::NoReference(position);
            return Err(Bad { at, what });
        }
        if let Some((at, position)) = self.twice {
            let what = What::SharedReference(position);
            return Err(Bad { at, what });
        }
        Ok(())
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }
}

/// For a payload that has no field that could name one.
pub(crate) fn none(refs: &impl Refs) -> Result<(), Bad> {
    Positions::default().check(refs.len())
}

/// What a message that is about to be sent does with its references.
#[doc(hidden)]
#[derive(Debug)]
#[must_use = "the references do not fit the message before it is applied"]
pub struct Named {
    /// By the message as it was given.
    pub(crate) given: Positions,
    /// Those that are left, where a fallback left out a field that names one.
    pub(crate) kept: Option<Vec<usize>>,
}

impl Named {
    /// Checks the references that came with the message, and ends those that it lost.
    pub(crate) fn apply<R: Refs>(self, refs: R) -> Result<R, Bad> {
        self.given.check(refs.len())?;
        Ok(match self.kept {
            None => refs,
            Some(kept) => refs.arrange(&kept),
        })
    }
}

/// Gives a field its new position, the next one, and notes the one it had.
#[doc(hidden)]
pub fn renumber(position: &mut u32, kept: &mut Vec<usize>) {
    // One that is too large is past the end of any list, which the check says before this is used.
    let old = usize::try_from(*position).unwrap_or(usize::MAX);
    *position = u32::try_from(kept.len()).unwrap_or(u32::MAX);
    kept.push(old);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(named: &[u32], length: usize) -> Option<What> {
        let mut positions = Positions::default();
        named
            .iter()
            .for_each(|position| positions.add("f", *position));
        positions.check(length).err().map(|bad| bad.what)
    }

    #[test]
    fn each_reference_is_named_once() {
        let all: Vec<u32> = (0..200).rev().collect();
        for good in [&[][..], &[0], &[1, 0], &all] {
            assert_eq!(check(good, good.len()), None, "{good:?}");
        }
        for (named, length, what) in [
            (&[0][..], 0, What::NoReference(0)),
            (&[0, 7], 2, What::NoReference(7)),
            (&[u32::MAX], 1, What::NoReference(u32::MAX)),
            (&[63, 64], 64, What::NoReference(64)),
            (&[0, 0], 2, What::SharedReference(0)),
            (&[0, 0], 1, What::SharedReference(0)),
            (&[], 1, What::UnnamedReference(0)),
            (&[0, 2], 3, What::UnnamedReference(1)),
            (
                all.get(1..).expect("more than one"),
                200,
                What::UnnamedReference(199),
            ),
        ] {
            assert_eq!(check(named, length), Some(what), "{named:?} of {length}");
        }
        let mut twice = all;
        twice.push(150);
        assert_eq!(check(&twice, 201), Some(What::SharedReference(150)));
    }
}
