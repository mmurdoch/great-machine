//! End-to-end behaviour against controlled GitHub responses. Expected values are worked
//! out from each scenario by hand. No network beyond loopback and no credentials are used.
//! Account switches and identity-verification failures are deliberately checked manually.

#[path = "support/fake_github.rs"]
mod fake_github;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use fake_github::{TOKEN, World, now};
use great_machine::engine::{Config, Credentials, Engine};
use great_machine::metrics::{AVAILABLE, ChangeKind, IN_PROGRESS, NEEDS_HUMAN};
use great_machine::store::Labels;
use great_machine::{Clock, store, web};
use serde_json::{Value, json};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const LABEL: &str = "needs human";

struct Harness {
    world: Arc<Mutex<World>>,
    engine: Arc<Engine>,
    clock: Clock,
    // Last, so that it is removed after the engine has closed its database.
    directory: Directory,
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn harness(world: World, config: Config) -> Harness {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "dashboard-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let database = store::open(&directory.join("test.db")).unwrap();
    let token = world.token.clone();
    let world = Arc::new(Mutex::new(world));
    let address = fake_github::serve(world.clone(), 0).await;
    let clock = Clock::default();
    let engine = Engine::new(
        &format!("http://{address}"),
        Credentials::Shared(token),
        database,
        clock.clone(),
        config,
    )
    .unwrap();
    Harness {
        world,
        engine: Arc::new(engine),
        clock,
        directory: Directory(directory),
    }
}

impl Harness {
    async fn select(world: World, config: Config, names: &[&str]) -> Self {
        let harness = harness(world, config).await;
        harness.engine.refresh_identity().await;
        for name in names {
            harness.engine.add_repository(name).await.unwrap();
        }
        harness
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    async fn sync(&self) {
        self.engine.refresh_identity().await;
        self.engine.sync_all().await;
    }

    /// Moves past the reconciliation interval and synchronises.
    async fn reconcile(&self) {
        self.clock.advance(61_000);
        self.sync().await;
    }

    fn view_from(&self, days: u32, start: i64) -> Value {
        self.engine.dashboard(days, start).unwrap()
    }

    /// A period whose first day began half a day less than `days` days ago.
    fn view(&self, days: u32) -> Value {
        let start = self.clock.now() - i64::from(days) * DAY + 12 * HOUR;
        self.view_from(days, start)
    }
}

fn titles(view: &Value) -> Vec<&str> {
    view["attention"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["title"].as_str().unwrap())
        .collect()
}

fn status<'a>(view: &'a Value, name: &str) -> &'a str {
    view["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|repository| repository["name"] == name)
        .unwrap()["status"]
        .as_str()
        .unwrap()
}

fn blocking<'a>(view: &'a Value, title: &str) -> &'a Value {
    &view["attention"]
        .as_array()
        .unwrap()
        .iter()
        .find(|issue| issue["title"] == title)
        .unwrap()["blocking"]
}

fn totals(view: &Value) -> [Value; 4] {
    ["attention", "closed", "inProgress", "available"]
        .map(|name| view["summary"][name]["value"].clone())
}

fn changes(view: &Value) -> [Value; 3] {
    ["attention", "inProgress", "available"].map(|name| view["summary"][name]["change"].clone())
}

/// Two repositories with one issue each needing a person.
fn pair() -> World {
    let mut world = World::default();
    let at = now();
    world.repository("acme/public", false);
    world.repository("acme/secret", true);
    world.open("acme/public", "Public question", &[LABEL], at - 2 * DAY);
    world.open("acme/secret", "Private question", &[LABEL], at - 2 * DAY);
    world
}

#[tokio::test]
async fn reports_expected_counts_rates_and_signed_changes_for_each_period() {
    let mut world = World::default();
    let at = now();
    let (a, b) = ("acme/a", "acme/b");
    world.repository(a, false);
    world.repository(b, true);

    world.open(a, "Question from twenty days ago", &[LABEL], at - 20 * DAY);
    let repeated = world.open(a, "Closed twice", &["bug"], at - 40 * DAY);
    world.close(a, repeated, at - 35 * DAY);
    world.reopen(a, repeated, at - 5 * DAY);
    world.close(a, repeated, at - 3 * DAY);
    world.open(a, "New question", &[LABEL], at - 2 * DAY);
    let pull = world.pull_request(a, at - 2 * DAY);
    world.close(a, pull, at - DAY);
    let answered = world.open(a, "Answered", &[LABEL], at - 45 * DAY);
    world.close(a, answered, at - DAY);
    let older = world.open(b, "Older issue", &["ready"], at - 31 * DAY);
    world.unlabel(b, older, "ready", at - 10 * DAY);
    world.label(b, older, "In Progress", at - 10 * DAY);
    world.open(b, "Up for grabs", &["ready"], at - 2 * DAY);

    let harness = Harness::select(world, Config::default(), &[a, b]).await;
    harness.sync().await;

    let view = harness.view(30);
    assert_eq!(totals(&view), [2, 2, 1, 1].map(Value::from));
    assert_eq!(changes(&view), [1, 1, 0].map(Value::from));
    assert_eq!(view["summary"]["closed"]["perDay"], 2.0 / 30.0);
    assert_eq!(view["summary"]["closed"]["complete"], true);

    let view = harness.view(7);
    assert_eq!(totals(&view), [2, 2, 1, 1].map(Value::from));
    assert_eq!(changes(&view), [0, 0, 1].map(Value::from));

    let view = harness.view(90);
    assert_eq!(totals(&view), [2, 3, 1, 1].map(Value::from));
    assert_eq!(changes(&view), [2, 1, 1].map(Value::from));

    assert_eq!(
        titles(&view),
        ["Question from twenty days ago", "New question"]
    );
    let first = &view["attention"][0];
    assert_eq!(first["url"], "https://github.com/acme/a/issues/1");
    assert_eq!(first["reason"], LABEL);
}

#[tokio::test]
async fn the_viewers_local_start_decides_what_is_inside_the_period() {
    let mut world = World::default();
    let midnight = (now() - 6 * DAY) / 1000 * 1000;
    world.repository("acme/a", false);
    let before = world.open("acme/a", "Before", &["ready"], midnight - DAY);
    world.close("acme/a", before, midnight - 1000);
    let on = world.open("acme/a", "On the boundary", &["ready"], midnight - DAY);
    world.close("acme/a", on, midnight);

    let harness = Harness::select(world, Config::default(), &["acme/a"]).await;
    harness.sync().await;

    let view = harness.view_from(7, midnight);
    assert_eq!(view["summary"]["closed"]["value"], 1);
    assert_eq!(view["summary"]["available"]["change"], -1);
    assert!(harness.engine.dashboard(7, midnight - 10 * DAY).is_err());
    assert!(harness.engine.dashboard(14, midnight).is_err());
}

#[tokio::test]
async fn loading_and_partial_history_are_unknown_rather_than_zero() {
    let mut world = World::default();
    let at = now();
    world.repository("acme/a", false);
    let old = world.open("acme/a", "Question", &[LABEL], at - 50 * DAY);
    for _ in 0..60 {
        world.close("acme/a", old, at - 40 * DAY);
        world.reopen("acme/a", old, at - 40 * DAY);
    }
    let config = Config {
        history_pages_per_sync: 1,
        ..Config::default()
    };
    let harness = Harness::select(world, config, &["acme/a"]).await;

    let view = harness.view(30);
    assert_eq!(status(&view, "acme/a"), "loading");
    assert_eq!(totals(&view), [(); 4].map(|()| Value::Null));
    assert_eq!(changes(&view), [(); 3].map(|()| Value::Null));

    harness.sync().await;
    let view = harness.view(30);
    assert_eq!(status(&view, "acme/a"), "ok");
    assert_eq!(view["repositories"][0]["historyComplete"], false);
    assert_eq!(view["summary"]["attention"]["value"], 1);
    assert_eq!(view["summary"]["closed"]["value"], Value::Null);
    assert_eq!(view["summary"]["closed"]["complete"], false);
    assert_eq!(changes(&view), [(); 3].map(|()| Value::Null));
    assert_eq!(
        view["summary"]["attention"]["changeNote"],
        "history is still loading"
    );

    harness.sync().await;
    let view = harness.view(30);
    assert_eq!(view["repositories"][0]["historyComplete"], true);
    assert_eq!(changes(&view), [0, 0, 0].map(Value::from));
    assert_eq!(view["summary"]["closed"]["value"], 0);
    assert_eq!(view["summary"]["closed"]["complete"], true);
}

#[tokio::test]
async fn an_issue_removed_before_first_use_leaves_baselines_unavailable() {
    let mut world = pair();
    let removed = world.open("acme/public", "Removed", &[], now() - DAY);
    world.open("acme/public", "Later", &[], now() - DAY);
    world.delete("acme/public", removed);
    let harness = Harness::select(world, Config::default(), &["acme/public"]).await;
    harness.sync().await;

    let view = harness.view(7);
    assert_eq!(view["summary"]["attention"]["value"], 1);
    assert_eq!(changes(&view), [(); 3].map(|()| Value::Null));
    assert_eq!(
        view["summary"]["attention"]["changeNote"],
        "history is incomplete"
    );
    assert_eq!(view["summary"]["closed"]["complete"], false);
}

#[tokio::test]
async fn follows_label_and_state_changes_and_keeps_evidence_of_deleted_issues() {
    let mut world = World::default();
    let at = now();
    world.repository("acme/a", false);
    let kept = world.open("acme/a", "Kept", &[LABEL], at - 20 * DAY);
    let deleted = world.open("acme/a", "Deleted later", &[LABEL], at - 20 * DAY);
    let harness = Harness::select(world, Config::default(), &["acme/a"]).await;
    harness.sync().await;

    harness.world().close("acme/a", kept, now());
    harness.sync().await;
    assert_eq!(titles(&harness.view(7)), ["Deleted later"]);

    harness.world().reopen("acme/a", kept, now());
    harness.sync().await;
    assert_eq!(titles(&harness.view(7)), ["Kept", "Deleted later"]);

    harness.world().unlabel("acme/a", kept, LABEL, now());
    harness.sync().await;
    assert_eq!(titles(&harness.view(7)), ["Deleted later"]);

    harness.world().delete("acme/a", deleted);
    harness.reconcile().await;
    let view = harness.view(7);
    assert!(titles(&view).is_empty());
    // Both carried the label when the period started, including the one since deleted.
    assert_eq!(view["summary"]["attention"]["change"], -2);
    assert_eq!(view["summary"]["closed"]["complete"], false);
}

#[tokio::test]
async fn a_changed_attention_label_replaces_the_previous_labels_issues_and_history() {
    let mut world = World::default();
    let at = now();
    world.repository("acme/a", false);
    world.open("acme/a", "Previous", &[LABEL], at - 20 * DAY);
    world.open("acme/a", "First", &["Triage"], at - 20 * DAY);
    world.open("acme/a", "Second", &["Triage"], at - 2 * DAY);
    let deleted = world.open("acme/a", "Deleted", &[], at - 20 * DAY);
    let harness = Harness::select(world, Config::default(), &["acme/a"]).await;
    harness.sync().await;
    assert_eq!(titles(&harness.view(7)), ["Previous"]);
    let attention_change = || harness.view(7)["summary"]["attention"]["change"].clone();
    assert_eq!(attention_change(), 0);

    let labels = |needs_human: &str| Labels {
        needs_human: needs_human.to_owned(),
        ..Labels::default()
    };
    assert!(harness.engine.set_labels(&labels("  ")).is_err());
    harness.engine.set_labels(&labels(" triage ")).unwrap();
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/a"), "loading");
    assert!(titles(&view).is_empty());

    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(titles(&view), ["First", "Second"]);
    assert_eq!(view["attention"][0]["reason"], "triage");
    assert_eq!(attention_change(), 1);

    // Whether an issue that is gone carried the next label can no longer be established.
    harness.world().delete("acme/a", deleted);
    harness.reconcile().await;
    assert_eq!(attention_change(), 1);
    harness.engine.set_labels(&labels(LABEL)).unwrap();
    harness.sync().await;
    assert_eq!(titles(&harness.view(7)), ["Previous"]);
    assert_eq!(attention_change(), Value::Null);
}

#[tokio::test]
async fn a_changed_label_reloads_and_keeps_the_other_states_evidence() {
    let mut world = World::default();
    let at = now();
    world.repository("acme/a", false);
    world.open("acme/a", "Doing", &["doing"], at - 20 * DAY);
    let deleted = world.open("acme/a", "Deleted", &[LABEL, "ready"], at - 20 * DAY);
    let harness = Harness::select(world, Config::default(), &["acme/a"]).await;
    harness.sync().await;
    harness.world().delete("acme/a", deleted);
    harness.reconcile().await;
    assert_eq!(changes(&harness.view(7)), [-1, 0, -1].map(Value::from));

    let labels = Labels {
        in_progress: "Doing".to_owned(),
        ..Labels::default()
    };
    harness.engine.set_labels(&labels).unwrap();
    assert_eq!(status(&harness.view(7), "acme/a"), "loading");

    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(view["summary"]["inProgress"]["value"], 1);
    assert_eq!(
        changes(&view),
        [Value::from(-1), Value::Null, Value::from(-1)]
    );
    let expected = json!({"needsHuman": LABEL, "inProgress": "Doing", "available": "ready"});
    assert_eq!(view["labels"], expected);
    let reopened = store::open(&harness.directory.0.join("test.db")).unwrap();
    assert_eq!(json!(store::labels(&reopened).unwrap()), expected);
}

#[test]
fn a_database_from_before_labels_were_configurable_discards_the_fixed_labels_history() {
    let directory = Directory(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("upgrade-{}", std::process::id())),
    );
    std::fs::create_dir_all(&directory.0).unwrap();
    let path = directory.0.join("test.db");
    let database = store::open(&path).unwrap();
    database
        .execute_batch(
            "DROP TABLE labels;
             INSERT INTO events VALUES (1, 1, 1, 'labeled', 5, 1), (1, 2, 1, 'closed', 6, 0);",
        )
        .unwrap();
    drop(database);

    let database = store::open(&path).unwrap();
    let kinds: String = database
        .query_row("SELECT group_concat(kind) FROM events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(kinds, "closed");
}

#[test]
fn a_database_from_before_every_state_was_counted_keeps_only_attention_evidence() {
    let directory = Directory(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("states-{}", std::process::id())),
    );
    std::fs::create_dir_all(&directory.0).unwrap();
    let path = directory.0.join("test.db");
    let database = store::open(&path).unwrap();
    database
        .execute_batch(
            "ALTER TABLE issues RENAME COLUMN labelled TO attention;
             ALTER TABLE events DROP COLUMN labelled;
             INSERT INTO issues
             VALUES (1, 1, 'I_1', 'Gone', 'url', 1, 1, 0, 5, 9, NULL, 0, 0);
             INSERT INTO events VALUES (1, 1, 1, 'labeled', 5);",
        )
        .unwrap();
    drop(database);

    let database = store::open(&path).unwrap();
    let issue = store::record(&database, 1).unwrap().issues.remove(0);
    // Labelled without history, the other states have no baseline.
    assert_eq!(issue.labelled, NEEDS_HUMAN | IN_PROGRESS | AVAILABLE);
    assert_eq!(issue.changes.len(), 1);
    assert_eq!(issue.changes[0].kind, ChangeKind::Labeled(NEEDS_HUMAN));
}

#[tokio::test]
async fn compares_a_long_issue_list_a_page_at_a_time_while_staying_current() {
    let mut world = World::default();
    let at = now();
    world.repository("acme/a", false);
    for index in 0..250 {
        world.open(
            "acme/a",
            &format!("Issue {index}"),
            &["ready"],
            at - 20 * DAY,
        );
    }
    let harness = Harness::select(world, Config::default(), &["acme/a"]).await;
    harness.sync().await;
    let available = || harness.view(7)["summary"]["available"]["value"].clone();
    assert_eq!(available(), 250);

    // Deleted from the last of three pages.
    harness.world().delete("acme/a", 240);
    harness.reconcile().await;
    assert_eq!(available(), 250);
    harness.world().close("acme/a", 1, now());
    harness.sync().await;
    assert_eq!(available(), 249, "changes show during the comparison");
    harness.sync().await;
    assert_eq!(available(), 248);
}

#[tokio::test]
async fn a_transferred_issue_is_counted_once() {
    let mut world = pair();
    let moving = world.open("acme/public", "Moving", &[LABEL], now() - 20 * DAY);
    let harness = Harness::select(world, Config::default(), &["acme/public", "acme/secret"]).await;
    harness.sync().await;
    assert_eq!(harness.view(7)["summary"]["attention"]["value"], 3);

    harness
        .world()
        .transfer("acme/public", moving, "acme/secret", now());
    harness.reconcile().await;

    let view = harness.view(7);
    assert_eq!(view["summary"]["attention"]["value"], 3);
    assert_eq!(view["summary"]["attention"]["change"], 2);
    assert_eq!(titles(&view).iter().filter(|t| **t == "Moving").count(), 1);
}

#[tokio::test]
async fn hides_and_excludes_a_repository_while_access_is_denied() {
    let harness = Harness::select(pair(), Config::default(), &["acme/public", "acme/secret"]).await;
    harness.sync().await;
    assert_eq!(harness.view(7)["summary"]["attention"]["value"], 2);

    harness.world().denied.insert("acme/secret".into());
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/secret"), "denied");
    assert_eq!(view["summary"]["excluded"], json!(["acme/secret"]));
    assert_eq!(view["summary"]["attention"]["value"], 1);
    assert_eq!(view["summary"]["attention"]["complete"], false);
    assert_eq!(titles(&view), ["Public question"]);
    assert!(!view.to_string().contains("Private question"));

    harness.world().denied.clear();
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/secret"), "ok");
    assert_eq!(view["summary"]["attention"]["value"], 2);
    assert_eq!(view["summary"]["attention"]["complete"], true);
}

#[tokio::test]
async fn hides_data_when_access_cannot_be_confirmed_or_confirmation_expires() {
    let harness = Harness::select(pair(), Config::default(), &["acme/public", "acme/secret"]).await;
    harness.sync().await;

    harness.world().failing.push("/repos/acme/secret".into());
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/secret"), "unconfirmed");
    assert!(!view.to_string().contains("Private question"));
    assert_eq!(titles(&view), ["Public question"]);

    harness.clock.advance(31_000);
    harness.engine.refresh_identity().await;
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/public"), "unconfirmed");
    assert!(titles(&view).is_empty());
    assert_eq!(totals(&view), [(); 4].map(|()| Value::Null));
}

#[tokio::test]
async fn shows_last_known_data_as_stale_after_a_failed_update_and_recovers() {
    let harness = Harness::select(pair(), Config::default(), &["acme/public"]).await;
    harness.sync().await;
    let first = harness.view(7)["repositories"][0]["lastSuccessAt"]
        .as_i64()
        .unwrap();

    harness.world().failing.push("acme/public/issues".into());
    harness.clock.advance(5_000);
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/public"), "stale");
    assert_eq!(view["summary"]["stale"], true);
    assert_eq!(view["attention"][0]["stale"], true);
    assert_eq!(view["repositories"][0]["lastSuccessAt"], first);
    assert_eq!(view["summary"]["attention"]["value"], 1);
    assert_eq!(view["summary"]["attention"]["complete"], true);
    assert_eq!(view["summary"]["attention"]["change"], 1);

    harness.world().failing.clear();
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(status(&view, "acme/public"), "ok");
    assert!(view["repositories"][0]["lastSuccessAt"].as_i64().unwrap() > first);
}

#[tokio::test]
async fn a_rate_limit_backs_off_goes_stale_then_hides_and_recovers() {
    let harness = Harness::select(pair(), Config::default(), &["acme/public", "acme/secret"]).await;
    harness.sync().await;

    harness.world().rate_limit = Some(120);
    harness.sync().await;
    let view = harness.view(7);
    // The refused check could not confirm access; the other repository was not asked.
    assert_eq!(status(&view, "acme/public"), "unconfirmed");
    assert_eq!(status(&view, "acme/secret"), "stale");
    assert_eq!(titles(&view), ["Private question"]);
    assert_eq!(harness.world().limited, 1);

    harness.clock.advance(31_000);
    harness.sync().await;
    assert!(titles(&harness.view(7)).is_empty());
    assert_eq!(harness.world().limited, 1, "no requests during the backoff");

    harness.world().rate_limit = None;
    harness.clock.advance(120_000);
    harness.sync().await;
    assert_eq!(titles(&harness.view(7)).len(), 2);
}

#[tokio::test]
async fn reports_blocked_unblocked_and_unknown_without_exposing_hidden_blockers() {
    let mut world = pair();
    let at = now();
    let blocker = world.open("acme/public", "Open blocker", &[], at - DAY);
    let hidden = world.open("acme/secret", "Hidden blocker", &[], at - DAY);
    let blocked = world.open("acme/public", "Blocked locally", &[LABEL], at - DAY);
    world.block("acme/public", blocked, "acme/public", blocker);
    let across = world.open("acme/public", "Blocked elsewhere", &[LABEL], at - DAY);
    world.block("acme/public", across, "acme/secret", hidden);
    let harness = Harness::select(world, Config::default(), &["acme/public", "acme/secret"]).await;
    harness.sync().await;

    let view = harness.view(7);
    assert_eq!(blocking(&view, "Public question")["status"], "unblocked");
    let local = blocking(&view, "Blocked locally");
    assert_eq!(local["status"], "blocked");
    assert_eq!(
        local["blockers"][0]["url"],
        "https://github.com/acme/public/issues/2"
    );
    assert_eq!(
        blocking(&view, "Blocked elsewhere")["blockers"][0]["title"],
        "Hidden blocker"
    );

    harness.world().denied.insert("acme/secret".into());
    harness.sync().await;
    let view = harness.view(7);
    let across = blocking(&view, "Blocked elsewhere");
    assert_eq!(across["status"], "blocked");
    assert_eq!(across["blockers"], json!([]));
    assert_eq!(across["detailsUnavailable"], true);
    assert!(!view.to_string().contains("Hidden blocker"));

    harness.world().close("acme/public", blocker, now());
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(blocking(&view, "Blocked locally")["status"], "unblocked");

    // A dependency added later is noticed from its event, without waiting for a reconcile.
    let another = harness
        .world()
        .open("acme/public", "New blocker", &[], now());
    harness
        .world()
        .block("acme/public", 1, "acme/public", another);
    harness.sync().await;
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(blocking(&view, "Public question")["status"], "blocked");

    harness.world().failing.push("/dependencies/".into());
    harness.clock.advance(31_000);
    harness.sync().await;
    let view = harness.view(7);
    assert_eq!(blocking(&view, "Blocked locally")["status"], "unknown");
    assert_eq!(status(&view, "acme/public"), "stale");
}

#[tokio::test]
async fn the_api_rejects_other_origins_and_never_exposes_the_credential() {
    let harness = harness(pair(), Config::default()).await;
    harness.engine.refresh_identity().await;
    let static_files = harness.directory.0.join("web");
    std::fs::create_dir_all(&static_files).unwrap();
    std::fs::write(
        static_files.join("index.html"),
        "<title>Great Machine</title>",
    )
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = web::router(harness.engine.clone(), static_files, port);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let origin = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let dashboard = format!(
        "{origin}/api/dashboard?days=7&start={}",
        now() - 6 * DAY - 12 * HOUR
    );
    let repositories = format!("{origin}/api/repositories");
    let add = |repository: &str| {
        http.post(&repositories)
            .json(&json!({"repository": repository}))
    };
    let mut seen = String::new();

    let rejected = [
        http.get(&dashboard).header("host", "attacker.example"),
        http.get(&dashboard)
            .header("origin", "https://attacker.example"),
        http.get(&dashboard).header("sec-fetch-site", "cross-site"),
        add("acme/secret"),
        add("acme/secret").header("origin", &origin),
        add("acme/secret").header("x-great-machine", "1"),
        add("acme/secret")
            .header("origin", "https://attacker.example")
            .header("x-great-machine", "1"),
    ];
    for request in rejected {
        assert_eq!(request.send().await.unwrap().status(), 403);
    }
    let response = http.get(&dashboard).send().await.unwrap();
    let view: Value = response.json().await.unwrap();
    assert_eq!(view["repositories"], json!([]), "nothing was selected");

    let marked = |request: reqwest::RequestBuilder| {
        request
            .header("origin", &origin)
            .header("x-great-machine", "1")
    };
    for input in ["acme/secret", "https://github.com/acme/public"] {
        assert_eq!(marked(add(input)).send().await.unwrap().status(), 200);
    }
    for input in ["acme/missing", "../user", "nonsense"] {
        let response = marked(add(input)).send().await.unwrap();
        assert_eq!(response.status(), 400);
        seen += &response.text().await.unwrap();
    }
    harness.sync().await;

    for url in [
        dashboard.clone(),
        format!("{repositories}/available"),
        format!("{origin}/"),
    ] {
        let response = http.get(url).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-origin")
        );
        seen += &format!("{:?}", response.headers());
        seen += &response.text().await.unwrap();
    }
    assert!(seen.contains("Private question"));
    assert!(!seen.contains(TOKEN));
    let database = std::fs::read(harness.directory.0.join("test.db")).unwrap();
    let contains = |bytes: &[u8], needle: &str| {
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    };
    assert!(contains(&database, "Private question"));
    assert!(!contains(&database, TOKEN));

    for path in ["/test.db", "/%2e%2e/test.db", "/Cargo.toml"] {
        let response = http.get(format!("{origin}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 404);
    }

    let response = http.get(&dashboard).send().await.unwrap();
    let view: Value = response.json().await.unwrap();
    let secret = view["repositories"][1]["id"].as_i64().unwrap();
    let url = format!("{repositories}/{secret}");
    assert_eq!(http.delete(&url).send().await.unwrap().status(), 403);
    assert_eq!(
        marked(http.delete(&url)).send().await.unwrap().status(),
        200
    );
    let view = harness.view(7);
    assert_eq!(titles(&view), ["Public question"]);
    assert_eq!(view["summary"]["excluded"], json!([]));
    let database = std::fs::read(harness.directory.0.join("test.db")).unwrap();
    assert!(!contains(&database, "Private question"));
}

#[cfg(windows)]
#[test]
fn the_data_directory_is_restricted_to_the_current_user() {
    let directory = std::env::temp_dir().join(format!("great-machine-acl-{}", std::process::id()));
    store::protect_directory(&directory).unwrap();
    std::fs::write(directory.join("data"), "x").unwrap();
    let output = std::process::Command::new("icacls")
        .arg(directory.join("data"))
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&output.stdout).into_owned();
    std::fs::remove_dir_all(&directory).unwrap();
    // The current user and SYSTEM only, both inherited from the protected directory.
    assert_eq!(listing.matches(":(I)(F)").count(), 2, "{listing}");
    assert_eq!(listing.matches(":(").count(), 2, "{listing}");
}
