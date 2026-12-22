//! Where each requirement of an earlier pnpm lock went on in a later one.
//!
//! A requirement goes on in every record that continues its holder.
//! An importer continues itself, and so does a snapshot both locks key alike.
//! From there each requirement that binds one package in both locks proves another pair: the record
//! it binds now continues the one it bound before, whatever version or peer context it took.
//! A record can continue as several, one per requirement that took it elsewhere, and several can
//! continue as one.
//!
//! No record continues as one of its own release whose `resolution` differs or is missing, since an
//! artifact replaced under the same key may require anything.

use super::{Holder, Image, Record, Requirement, strip_pnpm_peer_suffixes};
use std::collections::{BTreeMap, BTreeSet};

/// A requirement as one lock lists it, with the registry target its value names, if any.
type Listed<'image> = (&'image Requirement, Option<&'image Record>);

/// One requirement of the earlier lock in one record that continues its holder.
pub(super) struct Continuation<'image> {
    pub(super) requirement: &'image Requirement,
    /// What the requirement bound in the earlier lock.
    pub(super) from: Option<&'image Record>,
    /// The record of the later lock that continues the requirement's holder.
    pub(super) successor: &'image Holder,
    pub(super) outcome: Outcome<'image>,
}

/// What became of a requirement in a record that continues its holder.
pub(super) enum Outcome<'image> {
    /// The record lists it, binding this target where its value names one.
    Listed(&'image Requirement, Option<&'image Record>),
    /// The record no longer lists it.
    Dropped,
    /// The record lists its key only in other groups, and not one for one.
    Ambiguous,
}

/// Every requirement of the earlier lock, by whether a record of the later one continues its
/// holder.
pub(super) struct Continuations<'image> {
    pub(super) proven: Vec<Continuation<'image>>,
    /// The requirements of the holders no record provably continues.
    pub(super) unproven: Vec<Listed<'image>>,
}

impl<'image> Continuations<'image> {
    pub(super) fn of(before: &'image Image, after: &'image Image) -> Self {
        let (earlier, later) = (by_holder(before), by_holder(after));
        let mut work: Vec<(&Holder, &Holder)> = before
            .holders
            .iter()
            .filter(|holder| match holder {
                Holder::Importer(_) => true,
                Holder::Snapshot(key) => same_resolution(before, after, key),
            })
            .filter_map(|holder| Some((holder, after.holders.get(holder)?)))
            .collect();
        let mut visited = BTreeSet::new();
        let mut proven = Vec::new();
        while let Some((holder, successor)) = work.pop() {
            if !visited.insert((holder, successor)) {
                continue;
            }
            let now = later.get(successor);
            for (key, slots) in earlier.get(holder).into_iter().flatten() {
                let candidates = now
                    .and_then(|keys| keys.get(key))
                    .map_or(&[][..], Vec::as_slice);
                for &(requirement, from) in slots {
                    let outcome = outcome(requirement, slots, candidates);
                    if let (Some(from), Outcome::Listed(_, Some(to))) = (from, &outcome) {
                        work.extend(continued(before, after, from, to));
                    }
                    proven.push(Continuation {
                        requirement,
                        from,
                        successor,
                        outcome,
                    });
                }
            }
        }
        let continued: BTreeSet<&Holder> = visited.iter().map(|(holder, _)| *holder).collect();
        let unproven = before
            .bindings
            .iter()
            .filter(|(requirement, _)| !continued.contains(&requirement.holder))
            .map(|(requirement, target)| (requirement, target.as_ref()))
            .collect();
        Self { proven, unproven }
    }
}

/// The requirements of `image` by their holder and declared key, one per dependency group.
fn by_holder(image: &Image) -> BTreeMap<&Holder, BTreeMap<&str, Vec<Listed<'_>>>> {
    let mut listed: BTreeMap<_, BTreeMap<_, Vec<_>>> = BTreeMap::new();
    for (requirement, target) in &image.bindings {
        listed
            .entry(&requirement.holder)
            .or_default()
            .entry(requirement.key.as_str())
            .or_default()
            .push((requirement, target.as_ref()));
    }
    listed
}

/// What became of `requirement`, one of the `slots` a record listed under one key, where its
/// successor lists `candidates` under that key.
///
/// A requirement goes on in its own dependency group. Only when one slot and one candidate are
/// left over without theirs did the requirement change its group.
fn outcome<'image>(
    requirement: &Requirement,
    slots: &[Listed<'image>],
    candidates: &[Listed<'image>],
) -> Outcome<'image> {
    let lists =
        |listed: &[Listed<'_>], group: &str| listed.iter().any(|(listed, _)| listed.group == group);
    if let Some(&(same, target)) = candidates
        .iter()
        .find(|(candidate, _)| candidate.group == requirement.group)
    {
        return Outcome::Listed(same, target);
    }
    let left = slots
        .iter()
        .filter(|(slot, _)| !lists(candidates, slot.group))
        .count();
    let mut regrouped = candidates
        .iter()
        .filter(|(candidate, _)| !lists(slots, candidate.group));
    match (left, regrouped.next(), regrouped.next()) {
        (_, None, _) => Outcome::Dropped,
        (1, Some(&(moved, target)), None) => Outcome::Listed(moved, target),
        _ => Outcome::Ambiguous,
    }
}

/// The records `from` and `to` as a holder and its successor, when a requirement that moved between
/// them proves that one continues the other.
fn continued<'image>(
    before: &'image Image,
    after: &'image Image,
    from: &Record,
    to: &Record,
) -> Option<(&'image Holder, &'image Holder)> {
    let same_release =
        strip_pnpm_peer_suffixes(&from.locator) == strip_pnpm_peer_suffixes(&to.locator);
    if !from.same_package(to) || (same_release && !same_resolution(before, after, &from.locator)) {
        return None;
    }
    let holder = |image: &'image Image, record: &Record| {
        image.holders.get(&Holder::Snapshot(record.locator.clone()))
    };
    Some((holder(before, from)?, holder(after, to)?))
}

/// Whether both locks record one `resolution` for the release the snapshot `key` is a context of.
fn same_resolution(before: &Image, after: &Image, key: &str) -> bool {
    before
        .holder_resolution(key)
        .is_some_and(|resolution| after.holder_resolution(key) == Some(resolution))
}
