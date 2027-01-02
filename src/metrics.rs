//! Pure counting rules over the retained evidence for a set of repositories.

use std::collections::{BTreeSet, HashSet};

/// A set of the states that labels denote, one bit each.
pub type States = u8;
pub const NEEDS_HUMAN: States = 1;
pub const IN_PROGRESS: States = 2;
pub const AVAILABLE: States = 4;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChangeKind {
    Closed,
    Reopened,
    /// Carries the states that the added label denotes.
    Labeled(States),
    Unlabeled(States),
    Transferred,
}

#[derive(Clone, Copy, Debug)]
pub struct Change {
    pub at: i64,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, Default)]
pub struct IssueRecord {
    pub number: u64,
    pub node_id: String,
    pub created_at: i64,
    pub open: bool,
    pub labelled: States,
    /// Latest time the issue was observed in this repository.
    pub last_seen_at: i64,
    /// When the issue was found to have been deleted or transferred away.
    pub gone_at: Option<i64>,
    pub moved_to: Option<String>,
    /// Chronological. Label changes are only those of labels that denote a state.
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, Default)]
pub struct RepositoryRecord {
    pub issues: Vec<IssueRecord>,
    pub pull_requests: Vec<u64>,
    pub inventory_complete: bool,
    pub history_complete: bool,
}

/// The open issues in one state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Level {
    pub count: u64,
    /// Count immediately before the period started; `None` when it cannot be established.
    pub baseline: Option<u64>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Totals {
    pub closed: u64,
    pub needs_human: Level,
    pub in_progress: Level,
    pub available: Level,
    pub closed_complete: bool,
    pub current_complete: bool,
}

impl RepositoryRecord {
    /// Issues and pull requests share one number sequence, so a missing number is
    /// something that was never observed, such as an issue deleted before first use.
    pub fn has_unexplained_gaps(&self) -> bool {
        let numbers: BTreeSet<u64> = self
            .issues
            .iter()
            .map(|issue| issue.number)
            .chain(self.pull_requests.iter().copied())
            .collect();
        numbers
            .last()
            .is_some_and(|highest| numbers.len() as u64 != *highest)
    }
}

impl IssueRecord {
    /// Replays one boolean property and returns its value just before `start`, or
    /// `None` when the events do not add up to the currently observed value.
    fn value_before(
        &self,
        start: i64,
        initial: bool,
        effect: impl Fn(ChangeKind) -> Option<bool>,
        current: bool,
    ) -> Option<bool> {
        let mut value = initial;
        let mut before = initial;
        for change in &self.changes {
            let Some(next) = effect(change.kind) else {
                continue;
            };
            if next == value {
                return None;
            }
            value = next;
            if change.at < start {
                before = value;
            }
        }
        (value == current).then_some(before)
    }

    fn open_before(&self, start: i64) -> Option<bool> {
        let effect = |kind| match kind {
            ChangeKind::Reopened => Some(true),
            ChangeKind::Closed => Some(false),
            _ => None,
        };
        self.value_before(start, true, effect, self.open)
    }

    fn labelled_before(&self, start: i64, state: States) -> Option<bool> {
        let effect = |kind| match kind {
            ChangeKind::Labeled(states) if states & state != 0 => Some(true),
            ChangeKind::Unlabeled(states) if states & state != 0 => Some(false),
            _ => None,
        };
        self.value_before(start, false, effect, self.labelled & state != 0)
    }

    fn transferred_in(&self, when: impl Fn(i64) -> bool) -> bool {
        self.changes
            .iter()
            .any(|change| change.kind == ChangeKind::Transferred && when(change.at))
    }
}

pub fn evaluate(repositories: &[RepositoryRecord], start: i64) -> Totals {
    let issues = || {
        repositories
            .iter()
            .flat_map(|repository| &repository.issues)
    };
    let present: HashSet<&str> = issues()
        .filter(|issue| issue.gone_at.is_none())
        .map(|issue| issue.node_id.as_str())
        .collect();
    let arrived_before: HashSet<&str> = issues()
        .filter(|issue| issue.gone_at.is_none() && issue.transferred_in(|at| at < start))
        .map(|issue| issue.node_id.as_str())
        .collect();
    let counted_in_source: HashSet<&str> = issues()
        .filter(|issue| issue.gone_at.is_some() && issue.last_seen_at >= start)
        .filter(|issue| issue.created_at < start)
        .filter_map(|issue| issue.moved_to.as_deref())
        .collect();

    let inventory = repositories.iter().all(|r| r.inventory_complete);
    let history = repositories.iter().all(|r| r.history_complete);
    let gapless = repositories.iter().all(|r| !r.has_unexplained_gaps());

    let mut totals = Totals {
        current_complete: inventory,
        ..Totals::default()
    };
    let mut unobserved_removal = false;
    const STATES: [States; 3] = [NEEDS_HUMAN, IN_PROGRESS, AVAILABLE];
    let mut levels = STATES.map(|_| Level {
        count: 0,
        baseline: Some(0),
    });
    let mut closures = HashSet::new();

    for issue in issues() {
        let identity = issue.moved_to.as_deref().unwrap_or(&issue.node_id);
        for change in &issue.changes {
            if change.kind == ChangeKind::Closed
                && change.at >= start
                && closures.insert((identity, change.at))
            {
                totals.closed += 1;
            }
        }

        let moved_within = issue
            .moved_to
            .as_deref()
            .is_some_and(|destination| present.contains(destination));
        if !moved_within {
            unobserved_removal |= issue.gone_at.is_some_and(|at| at >= start);
        }
        if issue.gone_at.is_none() && issue.open {
            for (level, state) in levels.iter_mut().zip(STATES) {
                level.count += u64::from(issue.labelled & state != 0);
            }
        }

        let absent_at_start = issue.created_at >= start
            || issue.gone_at.is_some_and(|at| at < start)
            || issue.transferred_in(|at| at >= start)
            || counted_in_source.contains(issue.node_id.as_str())
            || issue
                .moved_to
                .as_deref()
                .is_some_and(|destination| arrived_before.contains(destination));
        if absent_at_start {
            continue;
        }
        let observed_through_start = issue.gone_at.is_none() || issue.last_seen_at >= start;
        match observed_through_start
            .then(|| issue.open_before(start))
            .flatten()
        {
            None => levels.iter_mut().for_each(|level| level.baseline = None),
            Some(false) => {}
            Some(true) => {
                for (level, state) in levels.iter_mut().zip(STATES) {
                    level.baseline = level
                        .baseline
                        .zip(issue.labelled_before(start, state))
                        .map(|(count, labelled)| count + u64::from(labelled));
                }
            }
        }
    }

    totals.closed_complete = inventory && history && gapless && !unobserved_removal;
    if !(inventory && history && gapless) {
        levels.iter_mut().for_each(|level| level.baseline = None);
    }
    [totals.needs_human, totals.in_progress, totals.available] = levels;
    totals
}

#[cfg(test)]
mod tests {
    use super::ChangeKind::*;
    use super::*;

    const START: i64 = 100;

    const LABEL: ChangeKind = Labeled(NEEDS_HUMAN);

    fn issue(number: u64, created_at: i64, changes: &[(i64, ChangeKind)]) -> IssueRecord {
        let mut open = true;
        let mut labelled = 0;
        for (_, kind) in changes {
            match kind {
                Closed => open = false,
                Reopened => open = true,
                Labeled(states) => labelled |= states,
                Unlabeled(states) => labelled &= !states,
                Transferred => {}
            }
        }
        IssueRecord {
            number,
            node_id: format!("I{number}"),
            created_at,
            open,
            labelled,
            last_seen_at: 1_000,
            changes: changes
                .iter()
                .map(|&(at, kind)| Change { at, kind })
                .collect(),
            ..IssueRecord::default()
        }
    }

    fn level(count: u64, baseline: Option<u64>) -> Level {
        Level { count, baseline }
    }

    fn repository(issues: Vec<IssueRecord>) -> RepositoryRecord {
        RepositoryRecord {
            issues,
            pull_requests: Vec::new(),
            inventory_complete: true,
            history_complete: true,
        }
    }

    #[test]
    fn counts_every_transition_and_treats_the_boundary_as_inside_the_period() {
        let totals = evaluate(
            &[repository(vec![
                issue(1, 99, &[(99, LABEL), (START, Closed)]),
                issue(2, START, &[(110, Closed), (120, Reopened), (130, Closed)]),
            ])],
            START,
        );
        assert_eq!(totals.closed, 3);
        assert_eq!(totals.needs_human, level(0, Some(1)));
        assert!(totals.closed_complete);
    }

    #[test]
    fn each_state_is_counted_from_its_own_label() {
        let totals = evaluate(
            &[repository(vec![
                issue(
                    1,
                    10,
                    &[
                        (20, Labeled(AVAILABLE)),
                        (110, Unlabeled(AVAILABLE)),
                        (110, Labeled(IN_PROGRESS)),
                    ],
                ),
                issue(2, 10, &[(20, Labeled(IN_PROGRESS | NEEDS_HUMAN))]),
                issue(3, 10, &[(20, Labeled(AVAILABLE)), (30, Closed)]),
            ])],
            START,
        );
        assert_eq!(totals.available, level(0, Some(1)));
        assert_eq!(totals.in_progress, level(2, Some(1)));
        assert_eq!(totals.needs_human, level(1, Some(1)));
    }

    #[test]
    fn history_that_disagrees_with_a_current_label_gives_no_baseline_for_that_state() {
        let mut renamed = issue(1, 10, &[]);
        renamed.labelled = NEEDS_HUMAN;
        let totals = evaluate(&[repository(vec![renamed])], START);
        assert_eq!(totals.needs_human, level(1, None));
        assert_eq!(totals.in_progress, level(0, Some(0)));
    }

    #[test]
    fn a_missing_number_or_unloaded_history_makes_baselines_unknown() {
        let mut gap = repository(vec![issue(1, 10, &[]), issue(3, 20, &[])]);
        let totals = evaluate(std::slice::from_ref(&gap), START);
        assert_eq!(totals.needs_human.baseline, None);
        assert!(!totals.closed_complete && totals.current_complete);

        gap.pull_requests.push(2);
        assert_eq!(
            evaluate(std::slice::from_ref(&gap), START)
                .needs_human
                .baseline,
            Some(0)
        );

        gap.history_complete = false;
        assert_eq!(evaluate(&[gap], START).needs_human.baseline, None);
    }

    #[test]
    fn a_removed_issue_counts_at_the_boundary_only_if_observed_through_it() {
        let mut removed = issue(1, 10, &[(20, LABEL)]);
        removed.gone_at = Some(200);
        removed.last_seen_at = 150;
        let totals = evaluate(&[repository(vec![removed.clone()])], START);
        assert_eq!(totals.needs_human, level(0, Some(1)));

        removed.last_seen_at = 50;
        let totals = evaluate(&[repository(vec![removed.clone()])], START);
        assert_eq!(totals.needs_human.baseline, None);

        removed.gone_at = Some(60);
        let totals = evaluate(&[repository(vec![removed])], START);
        assert_eq!(totals.needs_human.baseline, Some(0));
    }

    #[test]
    fn a_transfer_within_the_selection_is_not_counted_twice() {
        let moved = |changes: &[(i64, ChangeKind)]| {
            let mut source = issue(1, 10, changes);
            source.gone_at = Some(160);
            source.last_seen_at = 150;
            source.moved_to = Some("new".into());
            let mut destination = issue(1, 10, changes);
            destination.node_id = "new".into();
            destination.changes.push(Change {
                at: 155,
                kind: Transferred,
            });
            [repository(vec![source]), repository(vec![destination])]
        };

        let totals = evaluate(&moved(&[(20, LABEL)]), START);
        assert_eq!(totals.needs_human, level(1, Some(1)));

        let totals = evaluate(&moved(&[(20, LABEL), (130, Closed)]), 120);
        assert_eq!((totals.closed, totals.needs_human.baseline), (1, Some(1)));
    }
}
