//! The work list of a partition search, which finds a subset of a failed batch that works: it tries
//! one group of changes after another on top of those already accepted, and splits a group that
//! fails.

use cooldown_core::Change;

/// The groups of a failed batch that are still to be tried, the earliest changes first.
pub(crate) struct PartitionSearch {
    /// Taken from the end, so a group's left half comes before its right one.
    groups: Vec<Vec<Change>>,
    /// The changes of the last trial that failed with a group to split.
    failed: Vec<Change>,
    /// Whether the trial that failed before it applied the same changes, so the failure is unlikely
    /// to be a passing one.
    confirmed: bool,
}

/// One trial of a partition search.
pub(crate) struct PartitionTrial {
    /// The changes the trial adds to the accepted ones.
    pub(crate) group: Vec<Change>,
    /// Every change the trial applies: the accepted ones, then `group`.
    pub(crate) changes: Vec<Change>,
}

impl PartitionSearch {
    /// Searches `batch`, which failed as a whole.
    pub(crate) fn new(batch: Vec<Change>) -> Self {
        let mut search = PartitionSearch {
            groups: Vec::new(),
            failed: batch.clone(),
            confirmed: false,
        };
        search.push_halves(batch);
        search
    }

    /// The next trial on top of `accepted`, or `None` when every group is decided.
    ///
    /// Once every change before a group was accepted, the accepted changes and the group are the
    /// set that failed before.
    /// It is tried a second time, since the failure may have been a passing one, such as a
    /// registry error, and the group may only work as a whole.
    /// After that the group is split without a trial, down to single changes, which are always
    /// tried.
    pub(crate) fn next_trial(&mut self, accepted: &[Change]) -> Option<PartitionTrial> {
        loop {
            let group = self.groups.pop()?;
            let changes: Vec<Change> = accepted.iter().chain(&group).cloned().collect();
            if group.len() == 1 || !self.confirmed || changes != self.failed {
                return Some(PartitionTrial { group, changes });
            }
            self.push_halves(group);
        }
    }

    /// Splits the group of `trial`, which failed with more than one change in it.
    pub(crate) fn split(&mut self, trial: PartitionTrial) {
        self.confirmed = trial.changes == self.failed;
        self.failed = trial.changes;
        self.push_halves(trial.group);
    }

    /// Queues `group` to be tried next.
    pub(crate) fn push(&mut self, group: Vec<Change>) {
        if !group.is_empty() {
            self.groups.push(group);
        }
    }

    fn push_halves(&mut self, mut group: Vec<Change>) {
        let right = group.split_off(group.len() / 2);
        self.push(right);
        self.push(group);
    }
}
