//! Pure counting rules over the retained evidence for a set of repositories.

use std::collections::{BTreeSet, HashSet};

pub const ATTENTION_LABEL: &str = "wayfinder:grilling";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChangeKind {
    Closed,
    Reopened,
    Labeled,
    Unlabeled,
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
    pub attention: bool,
    /// Latest time the issue was observed in this repository.
    pub last_seen_at: i64,
    /// When the issue was found to have been deleted or transferred away.
    pub gone_at: Option<i64>,
    pub moved_to: Option<String>,
    /// Chronological. Label changes are only those of the attention label.
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, Default)]
pub struct RepositoryRecord {
    pub issues: Vec<IssueRecord>,
    pub pull_requests: Vec<u64>,
    pub inventory_complete: bool,
    pub history_complete: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Totals {
    pub opened: u64,
    pub closed: u64,
    pub reopened: u64,
    pub backlog: u64,
    pub attention: u64,
    pub opened_complete: bool,
    pub events_complete: bool,
    pub current_complete: bool,
    /// Count immediately before the period started; `None` when it cannot be established.
    pub backlog_baseline: Option<u64>,
    pub attention_baseline: Option<u64>,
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
        on: ChangeKind,
        off: ChangeKind,
        current: bool,
    ) -> Option<bool> {
        let mut value = initial;
        let mut before = initial;
        for change in &self.changes {
            let next = match change.kind {
                kind if kind == on => true,
                kind if kind == off => false,
                _ => continue,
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
        self.value_before(
            start,
            true,
            ChangeKind::Reopened,
            ChangeKind::Closed,
            self.open,
        )
    }

    fn labelled_before(&self, start: i64) -> Option<bool> {
        self.value_before(
            start,
            false,
            ChangeKind::Labeled,
            ChangeKind::Unlabeled,
            self.attention,
        )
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
        opened_complete: inventory && gapless,
        ..Totals::default()
    };
    let mut unobserved_removal = false;
    let mut backlog_baseline = Some(0);
    let mut attention_baseline = Some(0);
    let mut events = HashSet::new();

    for issue in issues() {
        let identity = issue.moved_to.as_deref().unwrap_or(&issue.node_id);
        for change in &issue.changes {
            if change.at >= start && events.insert((identity, change.kind, change.at)) {
                match change.kind {
                    ChangeKind::Closed => totals.closed += 1,
                    ChangeKind::Reopened => totals.reopened += 1,
                    _ => {}
                }
            }
        }

        let moved_within = issue
            .moved_to
            .as_deref()
            .is_some_and(|destination| present.contains(destination));
        if !moved_within {
            totals.opened += u64::from(issue.created_at >= start);
            unobserved_removal |= issue.gone_at.is_some_and(|at| at >= start);
        }
        if issue.gone_at.is_none() && issue.open {
            totals.backlog += 1;
            totals.attention += u64::from(issue.attention);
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
        if issue.gone_at.is_some() && issue.last_seen_at < start {
            backlog_baseline = None;
            attention_baseline = None;
            continue;
        }
        match issue.open_before(start) {
            None => {
                backlog_baseline = None;
                attention_baseline = None;
            }
            Some(false) => {}
            Some(true) => {
                backlog_baseline = backlog_baseline.map(|count| count + 1);
                attention_baseline = match issue.labelled_before(start) {
                    None => None,
                    Some(labelled) => attention_baseline.map(|count| count + u64::from(labelled)),
                };
            }
        }
    }

    totals.events_complete = inventory && history && gapless && !unobserved_removal;
    if inventory && history && gapless {
        totals.backlog_baseline = backlog_baseline;
        totals.attention_baseline = attention_baseline;
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::ChangeKind::*;
    use super::*;

    const START: i64 = 100;

    fn issue(number: u64, created_at: i64, changes: &[(i64, ChangeKind)]) -> IssueRecord {
        let mut open = true;
        let mut attention = false;
        for (_, kind) in changes {
            match kind {
                Closed => open = false,
                Reopened => open = true,
                Labeled => attention = true,
                Unlabeled => attention = false,
                Transferred => {}
            }
        }
        IssueRecord {
            number,
            node_id: format!("I{number}"),
            created_at,
            open,
            attention,
            last_seen_at: 1_000,
            changes: changes
                .iter()
                .map(|&(at, kind)| Change { at, kind })
                .collect(),
            ..IssueRecord::default()
        }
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
                issue(1, 99, &[(99, Labeled), (START, Closed)]),
                issue(2, START, &[(110, Closed), (120, Reopened), (130, Closed)]),
            ])],
            START,
        );
        assert_eq!((totals.opened, totals.closed, totals.reopened), (1, 3, 1));
        assert_eq!((totals.backlog, totals.backlog_baseline), (0, Some(1)));
        assert_eq!((totals.attention, totals.attention_baseline), (0, Some(1)));
        assert!(totals.events_complete);
    }

    #[test]
    fn history_that_disagrees_with_the_current_label_gives_no_attention_baseline() {
        let mut renamed = issue(1, 10, &[]);
        renamed.attention = true;
        let totals = evaluate(&[repository(vec![renamed])], START);
        assert_eq!(totals.attention, 1);
        assert_eq!(totals.attention_baseline, None);
        assert_eq!(totals.backlog_baseline, Some(1));
    }

    #[test]
    fn a_missing_number_or_unloaded_history_makes_baselines_unknown() {
        let mut gap = repository(vec![issue(1, 10, &[]), issue(3, 20, &[])]);
        let totals = evaluate(std::slice::from_ref(&gap), START);
        assert_eq!(totals.backlog_baseline, None);
        assert!(!totals.events_complete && totals.current_complete);

        gap.pull_requests.push(2);
        assert_eq!(
            evaluate(std::slice::from_ref(&gap), START).backlog_baseline,
            Some(2)
        );

        gap.history_complete = false;
        assert_eq!(evaluate(&[gap], START).backlog_baseline, None);
    }

    #[test]
    fn a_removed_issue_counts_at_the_boundary_only_if_observed_through_it() {
        let mut removed = issue(1, 10, &[(20, Labeled)]);
        removed.gone_at = Some(200);
        removed.last_seen_at = 150;
        let totals = evaluate(&[repository(vec![removed.clone()])], START);
        assert_eq!(totals.attention_baseline, Some(1));
        assert_eq!(totals.attention, 0);

        removed.last_seen_at = 50;
        let totals = evaluate(&[repository(vec![removed.clone()])], START);
        assert_eq!(totals.attention_baseline, None);

        removed.gone_at = Some(60);
        let totals = evaluate(&[repository(vec![removed])], START);
        assert_eq!(totals.attention_baseline, Some(0));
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

        let totals = evaluate(&moved(&[(20, Labeled)]), START);
        assert_eq!((totals.attention, totals.attention_baseline), (1, Some(1)));

        let totals = evaluate(&moved(&[(130, Closed)]), 120);
        assert_eq!((totals.closed, totals.backlog_baseline), (1, Some(1)));
    }
}
