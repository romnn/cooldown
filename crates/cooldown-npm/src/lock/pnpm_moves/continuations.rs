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
//!
//! Every value names one record ([`Holder::named`]), a workspace link an importer and any other
//! value a snapshot, so no kind of value ends a path.
//! Where the later lock does not hold the record a value names, or the value cannot be read,
//! nothing shows what the earlier record went on as, and every requirement below it may have gone
//! on to any version.

use super::{Bound, Holder, Image, Record, Requirement, snapshot_package};
use std::collections::{BTreeMap, BTreeSet};

/// A requirement as a lock lists it, with what its value names.
type Listed<'image> = (&'image Requirement, &'image Bound);

/// A record of the earlier lock with the record of the later lock it goes on as, `None` where the
/// later lock holds none.
type Pair<'image> = (&'image Holder, Option<&'image Holder>);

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
    /// dependency group, or the later lock does not hold the record the holder went on as.
    Possible(Option<&'image Record>),
}

/// Every place the requirements of `before` went on in `after`.
pub(super) fn continuations<'image>(
    before: &'image Image,
    after: &'image Image,
) -> Vec<Continuation<'image>> {
    let (earlier, later) = (by_holder(before), by_holder(after));
    let holders = before.holders.iter();
    let mut proven: Vec<Pair<'_>> = holders
        .filter(|holder| survives(before, after, holder))
        .map(|holder| (holder, Some(holder)))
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
        let held = earlier.get(holder).into_iter().flatten();
        let Some(successor) = successor else {
            // No record shows where these requirements went on, nor those of the records below.
            for &(requirement, from) in held.flat_map(|(_, requirements)| requirements) {
                continuations.extend(from.release.as_ref().map(|from| Continuation {
                    requirement,
                    from,
                    outcome: Outcome::Possible(None),
                }));
                possible.extend(from.holder.as_ref().map(|below| (below, None)));
            }
            continue;
        };
        let now = later.get(successor);
        for (key, requirements) in held {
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
                    let Some(below) = &from.holder else {
                        continue;
                    };
                    let named = to.holder.as_ref();
                    if named.is_some_and(|named| !may_be_one_package(below, named)) {
                        // The key binds another package now, which continues nothing.
                        continue;
                    }
                    let next = named.and_then(|named| after.holders.get(named));
                    if next.is_some() && follows && one_package(before, after, from, to) {
                        proven.push((below, next));
                    } else {
                        possible.push((below, next));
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

/// Whether the locks leave open that two records are one package: two snapshots of one name, or
/// any pair with an importer, whose package a lock does not name.
fn may_be_one_package(holder: &Holder, successor: &Holder) -> bool {
    package_name(holder)
        .zip(package_name(successor))
        .is_none_or(|(earlier, later)| earlier == later)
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
