//! What became of each requirement of an earlier pnpm lock in a later one.
//!
//! A requirement goes on in every record that continues its holder.
//! An importer continues itself, and so does a snapshot both locks record alike.
//! From there each requirement that binds one package in both locks proves another pair: the record
//! it binds now continues the one it bound before, whatever version or peer context it took.
//! A record can continue as several, one per requirement that took it elsewhere, and several can
//! continue as one.
//!
//! Where the lock shows what a requirement binds now without proving that it is the same package,
//! that record is only a possible successor, and so is every record below it.
//! A requirement found through a possible successor may have gone on there.
//! One that is not found is gone, and nothing below it is in doubt.

use super::{Bound, Holder, Image, Record, Requirement, snapshot_package};
use std::collections::{BTreeMap, BTreeSet};

/// A requirement as a lock lists it, with what its value names.
type Listed<'image> = (&'image Requirement, &'image Bound);

/// One requirement of the earlier lock that bound a registry release, with one place it went on.
///
/// A requirement that is gone has none, and one whose holder continues as several records can have
/// one in each.
pub(super) struct Continuation<'image> {
    pub(super) requirement: &'image Requirement,
    pub(super) from: &'image Record,
    pub(super) outcome: Outcome<'image>,
}

/// Where a requirement went on, with the release it binds there, if its value names one.
pub(super) enum Outcome<'image> {
    /// A record that continues the holder lists it, as this requirement.
    Proven(&'image Requirement, Option<&'image Record>),
    /// A record that may continue the holder lists it, or one that does lists it under another
    /// dependency group.
    Possible(Option<&'image Record>),
}

/// Every place the requirements of `before` went on in `after`.
pub(super) fn continuations<'image>(
    before: &'image Image,
    after: &'image Image,
) -> Vec<Continuation<'image>> {
    let (earlier, later) = (by_holder(before), by_holder(after));
    let holders = before.holders.iter();
    let mut proven: Vec<(&Holder, &Holder)> = holders
        .filter(|holder| survives(before, after, holder))
        .map(|holder| (holder, holder))
        .collect();
    let mut possible = Vec::new();
    let mut visited = BTreeSet::new();
    let mut continuations = Vec::new();
    // Every proven pair comes before the first possible one, so no pair is taken for less than
    // the locks prove
    while let Some(((holder, successor), is_proven)) = proven
        .pop()
        .map(|pair| (pair, true))
        .or_else(|| possible.pop().map(|pair| (pair, false)))
    {
        if !visited.insert((holder, successor)) {
            continue;
        }
        let now = later.get(successor);
        for (key, requirements) in earlier.get(holder).into_iter().flatten() {
            let listed = now
                .and_then(|keys| keys.get(key))
                .map_or(&[][..], Vec::as_slice);
            for &(requirement, from) in requirements {
                let in_its_group = listed
                    .iter()
                    .find(|(candidate, _)| candidate.group == requirement.group);
                let follows = is_proven && in_its_group.is_some();
                for &(candidate, to) in in_its_group.map_or(listed, std::slice::from_ref) {
                    if let Some(from) = &from.release {
                        let to = to.release.as_ref();
                        let outcome = if follows {
                            Outcome::Proven(candidate, to)
                        } else {
                            Outcome::Possible(to)
                        };
                        continuations.push(Continuation {
                            requirement,
                            from,
                            outcome,
                        });
                    }
                    if let (Some(holder), Some(successor)) = (&from.snapshot, &to.snapshot) {
                        if follows && one_package(before, after, from, to) {
                            proven.push((holder, successor));
                        } else if package_name(holder) == package_name(successor) {
                            possible.push((holder, successor));
                        }
                    }
                }
            }
        }
    }
    continuations
}

/// The requirements of `image` by their holder and declared key, one per dependency group.
fn by_holder(image: &Image) -> BTreeMap<&Holder, BTreeMap<&str, Vec<Listed<'_>>>> {
    let mut listed: BTreeMap<_, BTreeMap<_, Vec<_>>> = BTreeMap::new();
    for (requirement, bound) in &image.bindings {
        listed
            .entry(&requirement.holder)
            .or_default()
            .entry(requirement.key.as_str())
            .or_default()
            .push((requirement, bound));
    }
    listed
}

fn package_name(holder: &Holder) -> Option<&str> {
    snapshot_package(holder).map(|(name, _)| name)
}

/// Whether both locks hold `holder` as the same record.
fn survives(before: &Image, after: &Image, holder: &Holder) -> bool {
    after.holders.contains(holder)
        && match holder {
            Holder::Importer(_) => true,
            Holder::Snapshot(key) => same_resolution(before, after, key),
        }
}

/// Whether a requirement that bound `from` and binds `to` proves that the two are one package.
fn one_package(before: &Image, after: &Image, from: &Bound, to: &Bound) -> bool {
    let (Some(from), Some(to)) = (&from.release, &to.release) else {
        return false;
    };
    from.same_package(to)
        && (from.version != to.version || same_resolution(before, after, &from.locator))
}

/// Whether both locks record one `resolution` for the release the snapshot `key` is a context of.
/// An artifact replaced under its key may require anything.
fn same_resolution(before: &Image, after: &Image, key: &str) -> bool {
    before
        .holder_resolution(key)
        .is_some_and(|resolution| after.holder_resolution(key) == Some(resolution))
}
