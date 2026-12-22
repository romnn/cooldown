//! What became of each requirement of an earlier pnpm lock in a later one.
//!
//! A requirement goes on in every record that continues its holder.
//! An importer continues itself, and so does a snapshot both locks record alike.
//! From there each requirement that binds one package in both locks proves another pair: the record
//! it binds now continues the one it bound before, whatever version or peer context it took.
//! A record can continue as several, one per requirement that took it elsewhere, and several can
//! continue as one.
//!
//! A record that left the lock went wherever the requirements that bound it went.
//! When one of them cannot be followed, the record may also continue as any other record of its
//! package, even one that another record provably continues as.
//!
//! No record continues as one of its own release whose `resolution` differs or is missing, since an
//! artifact replaced under the same key may require anything.

use super::{Holder, Image, Record, Requirement, snapshot_package, strip_pnpm_peer_suffixes};
use std::collections::{BTreeMap, BTreeSet};

/// A requirement as a lock lists it, with the registry target its value names, if any.
type Listed<'image> = (&'image Requirement, Option<&'image Record>);

/// One requirement of the earlier lock that bound a registry release, with one outcome of it.
///
/// A requirement whose holder continues as several records has an outcome in each.
pub(super) struct Continuation<'image> {
    pub(super) requirement: &'image Requirement,
    pub(super) from: &'image Record,
    pub(super) outcome: Outcome<'image>,
}

/// What became of a requirement.
pub(super) enum Outcome<'image> {
    /// A record that continues the holder lists it, binding this target where its value names one.
    Listed(&'image Requirement, Option<&'image Record>),
    /// It left the lock.
    Dropped,
    /// Another record or dependency group lists its key, and the locks do not prove whether the
    /// requirement went there.
    Unpaired,
}

/// Every outcome of every requirement of `before` in `after`.
pub(super) fn continuations<'image>(
    before: &'image Image,
    after: &'image Image,
) -> Vec<Continuation<'image>> {
    let mut earlier = Held::new();
    for (requirement, target) in &before.bindings {
        if let Some(target) = target {
            let held = earlier.entry(&requirement.holder).or_default();
            held.push((requirement, target));
        }
    }
    let Followed {
        mut continuations,
        successors,
        lost,
    } = follow(before, after, &earlier);
    let unsettled = unsettled(before, after, &earlier, lost);

    let mut by_package: BTreeMap<(&str, &str), Vec<Listed<'_>>> = BTreeMap::new();
    for (requirement, target) in &after.bindings {
        if let Some((package, _)) = snapshot_package(&requirement.holder) {
            let slot = (package, requirement.key.as_str());
            let listed = by_package.entry(slot).or_default();
            listed.push((requirement, target.as_ref()));
        }
    }
    for (&holder, held) in &earlier {
        let successors = successors.get(holder);
        for &(requirement, from) in held {
            let elsewhere = unsettled.contains(holder)
                && snapshot_package(holder)
                    .and_then(|(package, _)| by_package.get(&(package, requirement.key.as_str())))
                    .into_iter()
                    .flatten()
                    .any(|&(listed, to)| {
                        may_bind(from, to)
                            && successors.is_none_or(|known| !known.contains(&listed.holder))
                    });
            let outcome = match (elsewhere, successors) {
                (true, _) => Outcome::Unpaired,
                (false, None) => Outcome::Dropped,
                (false, Some(_)) => continue,
            };
            continuations.push(Continuation {
                requirement,
                from,
                outcome,
            });
        }
    }
    continuations
}

/// The requirements of the earlier lock that bind a registry release, by their holder.
type Held<'image> = BTreeMap<&'image Holder, Vec<(&'image Requirement, &'image Record)>>;

/// The requirements followed from the records both locks hold.
struct Followed<'image> {
    continuations: Vec<Continuation<'image>>,
    /// The records that provably continue each holder.
    successors: BTreeMap<&'image Holder, BTreeSet<&'image Holder>>,
    /// The records of the earlier lock a followed requirement bound and cannot be followed from.
    lost: Vec<&'image Holder>,
}

fn follow<'image>(
    before: &'image Image,
    after: &'image Image,
    earlier: &Held<'image>,
) -> Followed<'image> {
    let mut later: BTreeMap<&Holder, Vec<Listed<'_>>> = BTreeMap::new();
    for (requirement, target) in &after.bindings {
        let listed = later.entry(&requirement.holder).or_default();
        listed.push((requirement, target.as_ref()));
    }
    let mut followed = Followed {
        continuations: Vec::new(),
        successors: BTreeMap::new(),
        lost: Vec::new(),
    };
    let mut work: Vec<(&Holder, &Holder)> = before
        .holders
        .iter()
        .filter(|holder| survives(before, after, holder))
        .map(|holder| (holder, holder))
        .collect();
    while let Some((holder, successor)) = work.pop() {
        let known = followed.successors.entry(holder).or_default();
        if !known.insert(successor) {
            continue;
        }
        let listed = later.get(successor).map_or(&[][..], Vec::as_slice);
        for &(requirement, from) in earlier.get(holder).into_iter().flatten() {
            let outcome = outcome(requirement, from, listed);
            let gone = match outcome {
                Outcome::Dropped => true,
                Outcome::Listed(_, Some(to)) => from.name != to.name,
                Outcome::Listed(_, None) | Outcome::Unpaired => false,
            };
            let pair = match outcome {
                Outcome::Listed(_, Some(to)) => continued(before, after, from, to),
                _ => None,
            };
            if let Some(pair) = pair {
                work.push(pair);
            } else if !gone {
                followed.lost.extend(before.snapshot(from));
            }
            followed.continuations.push(Continuation {
                requirement,
                from,
                outcome,
            });
        }
    }
    followed
}

/// The records that left the lock on a path nothing follows: the `lost` ones, those no recorded
/// requirement bound, and every record below them that left too.
fn unsettled<'image>(
    before: &'image Image,
    after: &Image,
    earlier: &Held<'image>,
    mut lost: Vec<&'image Holder>,
) -> BTreeSet<&'image Holder> {
    let bound: BTreeSet<&Holder> = earlier
        .values()
        .flatten()
        .filter_map(|(_, target)| before.snapshot(target))
        .collect();
    lost.extend(
        before
            .holders
            .iter()
            .filter(|holder| matches!(holder, Holder::Snapshot(_)) && !bound.contains(holder)),
    );
    let mut unsettled = BTreeSet::new();
    while let Some(holder) = lost.pop() {
        if !survives(before, after, holder) && unsettled.insert(holder) {
            let below = earlier.get(holder).into_iter().flatten();
            lost.extend(below.filter_map(|(_, target)| before.snapshot(target)));
        }
    }
    unsettled
}

/// Whether both locks hold `holder` as the same record.
fn survives(before: &Image, after: &Image, holder: &Holder) -> bool {
    after.holders.contains(holder)
        && match holder {
            Holder::Importer(_) => true,
            Holder::Snapshot(key) => same_resolution(before, after, key),
        }
}

/// What became of `requirement`, which bound `from`, in a record that continues its holder and
/// lists `listed`.
fn outcome<'image>(
    requirement: &Requirement,
    from: &Record,
    listed: &[Listed<'image>],
) -> Outcome<'image> {
    let mut regrouped = false;
    for &(candidate, target) in listed {
        if candidate.key == requirement.key {
            if candidate.group == requirement.group {
                return Outcome::Listed(candidate, target);
            }
            regrouped |= may_bind(from, target);
        }
    }
    if regrouped {
        Outcome::Unpaired
    } else {
        Outcome::Dropped
    }
}

/// Whether a requirement that bound `from` can be one that binds `to`, `None` where its value
/// names no registry release.
fn may_bind(from: &Record, to: Option<&Record>) -> bool {
    to.is_none_or(|to| to.name == from.name)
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
    Some((before.snapshot(from)?, after.snapshot(to)?))
}

/// Whether both locks record one `resolution` for the release the snapshot `key` is a context of.
fn same_resolution(before: &Image, after: &Image, key: &str) -> bool {
    before
        .holder_resolution(key)
        .is_some_and(|resolution| after.holder_resolution(key) == Some(resolution))
}
