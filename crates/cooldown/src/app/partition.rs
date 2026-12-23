//! The work list of a partition search, the ddmin idea: it finds a deterministic subset of a failed
//! batch by trying one group after another on top of the changes already accepted, and splitting
//! each group that fails.

use cooldown_core::Change;

/// The groups of a failed batch that are still to be tried, the earliest changes first.
pub(crate) struct PartitionSearch {
    /// Taken from the end, so a group's left half comes before its right one.
    groups: Vec<Vec<Change>>,
    /// The whole set of the last trial that failed with more than one new change.
    failed: Vec<Change>,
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
        };
        search.push_halves(batch);
        search
    }

    /// The next trial on top of `accepted`, or `None` when every group is decided.
    ///
    /// Once everything before a group in the last failed set was accepted, the two make up that
    /// set again, so the group is split without a trial.
    /// A single change is always tried: its verdict must not rest on an earlier failure, which
    /// may have been a passing one.
    pub(crate) fn next_trial(&mut self, accepted: &[Change]) -> Option<PartitionTrial> {
        loop {
            let group = self.groups.pop()?;
            let changes: Vec<Change> = accepted.iter().chain(&group).cloned().collect();
            if group.len() == 1 || changes != self.failed {
                return Some(PartitionTrial { group, changes });
            }
            self.push_halves(group);
        }
    }

    /// Splits the group of `trial`, which failed with more than one change in it.
    pub(crate) fn split(&mut self, trial: PartitionTrial) {
        self.failed = trial.changes;
        self.push_halves(trial.group);
    }

    /// Queues `group` to be tried next, as a whole.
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
