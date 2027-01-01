use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EventKind {
    Opened,
    Closed,
    Reopened,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssueEvent {
    pub id: String,
    pub issue_id: String,
    pub repository: String,
    pub occurred_at_ms: i64,
    pub kind: EventKind,
}

#[derive(Debug, Eq, PartialEq)]
pub enum MetricsError {
    InvalidPeriod,
    ConflictingEvent(String),
    MultipleOpenings(String),
}

#[derive(Debug, PartialEq)]
pub struct EventCounts {
    pub opened: usize,
    pub closed: usize,
    pub reopened: usize,
    pub calendar_days: u32,
    pub complete: bool,
}

impl EventCounts {
    pub fn opened_per_day(&self) -> f64 {
        self.opened as f64 / f64::from(self.calendar_days)
    }

    pub fn closed_per_day(&self) -> f64 {
        self.closed as f64 / f64::from(self.calendar_days)
    }

    pub fn reopened_per_day(&self) -> f64 {
        self.reopened as f64 / f64::from(self.calendar_days)
    }
}

/// Count events in the half-open interval supplied in the viewer's local time zone.
///
/// The caller must compute both boundaries from local calendar dates, including
/// daylight-saving changes, and indicate whether its event history is complete.
pub fn count_events(
    events: &[IssueEvent],
    repositories: &[String],
    start_ms: i64,
    end_ms: i64,
    calendar_days: u32,
    history_complete: bool,
) -> Result<EventCounts, MetricsError> {
    if start_ms >= end_ms || calendar_days == 0 {
        return Err(MetricsError::InvalidPeriod);
    }

    let mut unique_events = HashMap::new();
    for event in events {
        if let Some(previous) = unique_events.insert(&event.id, event) {
            if previous != event {
                return Err(MetricsError::ConflictingEvent(event.id.clone()));
            }
        }
    }

    let mut openings = HashSet::new();
    let mut counts = EventCounts {
        opened: 0,
        closed: 0,
        reopened: 0,
        calendar_days,
        complete: history_complete,
    };

    for event in unique_events.values() {
        if !repositories
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(&event.repository))
            || event.occurred_at_ms < start_ms
            || event.occurred_at_ms >= end_ms
        {
            continue;
        }

        match event.kind {
            EventKind::Opened => {
                if !openings.insert(&event.issue_id) {
                    return Err(MetricsError::MultipleOpenings(event.issue_id.clone()));
                }
                counts.opened += 1;
            }
            EventKind::Closed => counts.closed += 1,
            EventKind::Reopened => counts.reopened += 1,
        }
    }

    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, issue: &str, repo: &str, time: i64, kind: EventKind) -> IssueEvent {
        IssueEvent {
            id: id.into(),
            issue_id: issue.into(),
            repository: repo.into(),
            occurred_at_ms: time,
            kind,
        }
    }

    #[test]
    fn counts_repeated_closures_and_half_open_boundaries() {
        let events = vec![
            event("before", "a", "org/one", 99, EventKind::Opened),
            event("open", "b", "org/one", 100, EventKind::Opened),
            event("close1", "b", "org/one", 110, EventKind::Closed),
            event("reopen", "b", "org/one", 120, EventKind::Reopened),
            event("close2", "b", "org/one", 130, EventKind::Closed),
            event("end", "c", "org/one", 200, EventKind::Opened),
        ];
        let counts = count_events(&events, &["ORG/ONE".into()], 100, 200, 7, true).unwrap();
        assert_eq!((counts.opened, counts.closed, counts.reopened), (1, 2, 1));
        assert_eq!(counts.closed_per_day(), 2.0 / 7.0);
        assert!(counts.complete);
    }

    #[test]
    fn deduplicates_repeated_pages_and_counts_transferred_issues_once() {
        let opening = event("open", "issue", "org/one", 100, EventKind::Opened);
        let events = vec![
            opening.clone(),
            opening,
            event("close", "issue", "org/two", 150, EventKind::Closed),
            event("other", "other", "org/three", 150, EventKind::Closed),
        ];
        let counts = count_events(
            &events,
            &["org/one".into(), "org/two".into()],
            100,
            200,
            30,
            false,
        )
        .unwrap();
        assert_eq!((counts.opened, counts.closed, counts.reopened), (1, 1, 0));
        assert!(!counts.complete);
    }

    #[test]
    fn rejects_conflicting_event_data_and_invalid_periods() {
        let events = vec![
            event("same", "a", "org/one", 100, EventKind::Opened),
            event("same", "a", "org/one", 101, EventKind::Opened),
        ];
        assert_eq!(
            count_events(&events, &["org/one".into()], 100, 200, 7, true),
            Err(MetricsError::ConflictingEvent("same".into()))
        );
        assert_eq!(
            count_events(&[], &[], 200, 100, 7, true),
            Err(MetricsError::InvalidPeriod)
        );
        assert_eq!(
            count_events(&[], &[], 100, 200, 0, true),
            Err(MetricsError::InvalidPeriod)
        );
    }

    #[test]
    fn rejects_multiple_distinct_openings_for_one_issue() {
        let events = vec![
            event("open1", "a", "org/one", 100, EventKind::Opened),
            event("open2", "a", "org/one", 101, EventKind::Opened),
        ];
        assert_eq!(
            count_events(&events, &["org/one".into()], 100, 200, 7, true),
            Err(MetricsError::MultipleOpenings("a".into()))
        );
    }
}
