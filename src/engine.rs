//! Identity, per-repository authorization and synchronisation, and the dashboard view.
//!
//! Data is only ever served through [`Engine::dashboard`], which rechecks the identity and
//! each repository's access confirmation at the time of the request.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::DateTime;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::Clock;
use crate::github::{Client, GitHubError, Token};
use crate::metrics::{self, Change, ChangeKind, RepositoryRecord};
use crate::store::{self, IssueData, Labels};

const DAY: i64 = 86_400_000;
const HOUR: i64 = 3_600_000;

/// Durations are in milliseconds.
#[derive(Clone, Copy)]
pub struct Config {
    pub confirmation_ttl: i64,
    pub stale_after: i64,
    pub identity_recheck: i64,
    pub identity_ttl: i64,
    pub poll_interval: i64,
    /// How often the full issue list is compared, to find deleted and transferred issues.
    pub reconcile_interval: i64,
    pub reconcile_pages_per_sync: usize,
    pub history_pages_per_sync: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            confirmation_ttl: 30_000,
            stale_after: 30_000,
            identity_recheck: 20_000,
            identity_ttl: 30_000,
            poll_interval: 5_000,
            reconcile_interval: 60_000,
            reconcile_pages_per_sync: 1,
            // Small enough that current data stays fresh while a long history loads.
            history_pages_per_sync: 3,
        }
    }
}

pub enum Credentials {
    GitHubCli,
    /// A credential controlled by the caller, used with a simulated GitHub.
    Shared(Arc<Mutex<Option<String>>>),
}

impl Credentials {
    async fn token(&self) -> Option<Token> {
        match self {
            Self::Shared(token) => token.lock().unwrap().clone().map(Token::new),
            Self::GitHubCli => {
                let command = tokio::process::Command::new("gh")
                    .args(["auth", "token", "--hostname", "github.com"])
                    .kill_on_drop(true)
                    .output();
                let output = tokio::time::timeout(Duration::from_secs(5), command)
                    .await
                    .ok()?
                    .ok()?;
                let token = String::from_utf8(output.stdout).ok()?;
                let token = token.trim();
                (output.status.success() && !token.is_empty()).then(|| Token::new(token))
            }
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    NoIdentity,
    InvalidRequest(&'static str),
    GitHub(GitHubError),
    /// The account changed or the repository was removed while working.
    Stopped,
    Storage(rusqlite::Error),
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoIdentity => formatter.write_str("The GitHub account is not verified."),
            Self::InvalidRequest(message) => formatter.write_str(message),
            Self::GitHub(error) => write!(formatter, "{error}"),
            Self::Stopped => formatter.write_str("The request is no longer current."),
            Self::Storage(_) => formatter.write_str("Local storage failed."),
        }
    }
}

impl std::error::Error for EngineError {}

impl From<GitHubError> for EngineError {
    fn from(error: GitHubError) -> Self {
        Self::GitHub(error)
    }
}

impl From<rusqlite::Error> for EngineError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error)
    }
}

struct Identity {
    id: i64,
    login: String,
    token: Token,
    verified_at: i64,
}

#[derive(Default)]
enum Access {
    #[default]
    Checking,
    Confirmed(i64),
    Denied(String),
    Unconfirmed(String),
}

struct Blocker {
    repository: String,
    number: u64,
    title: String,
    url: String,
    open: bool,
}

#[derive(Clone)]
struct Listing {
    next: String,
    seen: HashSet<u64>,
}

struct IssuePage {
    numbers: Vec<u64>,
    oldest: i64,
    newest: i64,
    next: Option<String>,
}

/// What is known about a selected repository for the current identity, in this process.
#[derive(Default)]
struct Runtime {
    access: Access,
    /// When current data was last loaded successfully; `None` until it first is.
    last_success: Option<i64>,
    update_error: Option<String>,
    history_complete: bool,
    history_unavailable: bool,
    history_next: Option<String>,
    newest_event: i64,
    updated_watermark: i64,
    reconciled_at: Option<i64>,
    /// A comparison of the complete issue list that is part way through.
    listing: Option<Listing>,
    next_due: i64,
    syncing: bool,
    /// Kept in memory only, with the time each list was last confirmed.
    blockers: HashMap<u64, (i64, Vec<Blocker>)>,
}

struct State {
    db: Connection,
    identity: Option<Identity>,
    owner: Option<i64>,
    identity_problem: Option<String>,
    epoch: u64,
    repositories: HashMap<i64, Runtime>,
}

struct Context {
    identity: i64,
    epoch: u64,
    token: Token,
    repository: i64,
    name: String,
    attention_label: String,
}

pub struct Engine {
    client: Client,
    credentials: Credentials,
    clock: Clock,
    config: Config,
    state: Mutex<State>,
    identity_check: tokio::sync::Mutex<()>,
}

impl Engine {
    pub fn new(
        api: &str,
        credentials: Credentials,
        db: Connection,
        clock: Clock,
        config: Config,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: Client::new(api, clock.clone())?,
            credentials,
            clock,
            config,
            state: Mutex::new(State {
                db,
                identity: None,
                owner: None,
                identity_problem: None,
                epoch: 0,
                repositories: HashMap::new(),
            }),
            identity_check: tokio::sync::Mutex::new(()),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Runs polling until the process ends.
    pub async fn run(self: Arc<Self>) {
        let engine = self.clone();
        tokio::spawn(async move {
            loop {
                engine.refresh_identity().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        loop {
            for repository in self.take_due() {
                let engine = self.clone();
                tokio::spawn(async move {
                    engine.sync_repository(repository).await;
                    if let Some(runtime) = engine.state().repositories.get_mut(&repository) {
                        runtime.syncing = false;
                    }
                });
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub async fn refresh_identity(&self) {
        let _guard = self.identity_check.lock().await;
        let Some(token) = self.credentials.token().await else {
            self.lose_identity(
                "The GitHub CLI has no active GitHub.com credential. Run `gh auth login`.",
            );
            return;
        };
        let started = self.clock.now();
        {
            let mut state = self.state();
            match &state.identity {
                Some(identity) if identity.token == token => {
                    if started - identity.verified_at < self.config.identity_recheck {
                        return;
                    }
                }
                _ => {
                    // Stop serving the previous credential's view until the new one is verified.
                    state.identity = None;
                    self.client.clear_cache();
                }
            }
        }
        match self.client.get(&token, "/user", true).await {
            Ok(page) => {
                let (Some(id), Some(login)) =
                    (page.body["id"].as_i64(), page.body["login"].as_str())
                else {
                    self.lose_identity("GitHub did not identify the account.");
                    return;
                };
                let mut state = self.state();
                if state.owner != Some(id) {
                    state.repositories.clear();
                    state.epoch += 1;
                    state.owner = Some(id);
                }
                state.identity_problem = None;
                state.identity = Some(Identity {
                    id,
                    login: login.to_owned(),
                    token,
                    verified_at: started,
                });
            }
            Err(GitHubError::RateLimited | GitHubError::Backoff) => {
                let mut state = self.state();
                match &mut state.identity {
                    // An unchanged token still belongs to the same account.
                    Some(identity) => identity.verified_at = started,
                    None => {
                        state.identity_problem = Some(
                            "Waiting for the GitHub rate limit before verifying the account."
                                .to_owned(),
                        );
                    }
                }
            }
            Err(error) => self.lose_identity(&format!(
                "The GitHub account could not be verified: {error}."
            )),
        }
    }

    fn lose_identity(&self, problem: &str) {
        let mut state = self.state();
        if state.owner.is_some() {
            state.epoch += 1;
        }
        state.identity = None;
        state.owner = None;
        state.repositories.clear();
        state.identity_problem = Some(problem.to_owned());
        self.client.clear_cache();
    }

    fn current(&self, state: &State) -> Result<(i64, u64, Token), EngineError> {
        state
            .identity
            .as_ref()
            .filter(|identity| self.clock.now() - identity.verified_at <= self.config.identity_ttl)
            .map(|identity| (identity.id, state.epoch, identity.token.clone()))
            .ok_or(EngineError::NoIdentity)
    }

    fn take_due(&self) -> Vec<i64> {
        let mut state = self.state();
        let Ok((identity, ..)) = self.current(&state) else {
            return Vec::new();
        };
        let now = self.clock.now();
        let selections = store::selections(&state.db, identity).unwrap_or_default();
        selections
            .into_iter()
            .filter(|selection| {
                let runtime = state.repositories.entry(selection.id).or_default();
                let due = !runtime.syncing && runtime.next_due <= now;
                if due {
                    runtime.syncing = true;
                    runtime.next_due = now + self.config.poll_interval;
                }
                due
            })
            .map(|selection| selection.id)
            .collect()
    }

    /// Synchronises every selected repository once.
    pub async fn sync_all(&self) {
        let ids: Vec<i64> = {
            let state = self.state();
            let Ok((identity, ..)) = self.current(&state) else {
                return;
            };
            store::selections(&state.db, identity)
                .unwrap_or_default()
                .into_iter()
                .map(|selection| selection.id)
                .collect()
        };
        for id in ids {
            self.sync_repository(id).await;
        }
    }

    fn context(&self, repository: i64) -> Option<Context> {
        let state = self.state();
        let (identity, epoch, token) = self.current(&state).ok()?;
        let name = store::selected_name(&state.db, identity, repository).ok()??;
        let attention_label = store::labels(&state.db).ok()?.needs_human;
        Some(Context {
            identity,
            epoch,
            token,
            repository,
            name,
            attention_label,
        })
    }

    /// Records results only if they still belong to the current account and selection.
    fn apply<T>(
        &self,
        context: &Context,
        change: impl FnOnce(&Connection, &mut Runtime) -> rusqlite::Result<T>,
    ) -> Result<T, EngineError> {
        let mut state = self.state();
        let State {
            db,
            owner,
            epoch,
            repositories,
            ..
        } = &mut *state;
        if *epoch != context.epoch
            || *owner != Some(context.identity)
            || store::selected_name(db, context.identity, context.repository)?.is_none()
        {
            return Err(EngineError::Stopped);
        }
        // One transaction per batch; a commit per row would stall polling on disk.
        let transaction = db.unchecked_transaction()?;
        let result = change(
            &transaction,
            repositories.entry(context.repository).or_default(),
        )?;
        transaction.commit()?;
        Ok(result)
    }

    pub async fn sync_repository(&self, repository: i64) {
        let Some(mut context) = self.context(repository) else {
            return;
        };
        if self.client.is_backing_off() {
            // No check was made, so the last confirmation keeps running until it expires.
            self.update_failed(&context, &GitHubError::Backoff.into());
            return;
        }
        if !self.check_access(&mut context).await {
            return;
        }
        match self.refresh(&context).await {
            Ok(()) => {
                let _ = self.apply(&context, |_, runtime| {
                    runtime.update_error = None;
                    Ok(())
                });
            }
            Err(EngineError::Stopped) => {}
            Err(EngineError::GitHub(
                error @ (GitHubError::Unauthorized | GitHubError::Denied | GitHubError::NotFound),
            )) => self.refuse(&context, &error),
            Err(error) => self.update_failed(&context, &error),
        }
    }

    fn update_failed(&self, context: &Context, error: &EngineError) {
        let _ = self.apply(context, |_, runtime| {
            runtime.update_error = Some(error.to_string());
            Ok(())
        });
    }

    fn set_access(&self, context: &Context, access: Access) {
        let _ = self.apply(context, |_, runtime| {
            runtime.access = access;
            runtime.blockers.clear();
            Ok(())
        });
    }

    fn refuse(&self, context: &Context, error: &GitHubError) {
        self.set_access(context, refused(error));
        if *error == GitHubError::Unauthorized {
            // The credential may have been revoked, so verify the account again at once.
            let mut state = self.state();
            if let Some(identity) = &mut state.identity
                && identity.token == context.token
            {
                identity.verified_at = identity
                    .verified_at
                    .min(self.clock.now() - self.config.identity_recheck);
            }
        }
    }

    async fn check_access(&self, context: &mut Context) -> bool {
        let started = self.clock.now();
        let path = format!("/repos/{}", context.name);
        match self.client.get(&context.token, &path, true).await {
            Ok(page) if page.body["id"].as_i64() == Some(context.repository) => {
                let name = page.body["full_name"].as_str().unwrap_or(&context.name);
                let recorded = self.apply(context, |db, runtime| {
                    runtime.access = Access::Confirmed(started);
                    store::rename(db, context.repository, name)
                });
                context.name = name.to_owned();
                return recorded.is_ok();
            }
            Ok(_) => self.set_access(
                context,
                Access::Denied("a different repository now uses this name".to_owned()),
            ),
            Err(error @ GitHubError::Backoff) => self.update_failed(context, &error.into()),
            Err(error) => self.refuse(context, &error),
        }
        false
    }

    async fn refresh(&self, context: &Context) -> Result<(), EngineError> {
        self.refresh_issues(context).await?;
        self.refresh_history(context).await?;
        self.refresh_dependencies(context).await
    }

    /// Loads every issue first. Afterwards each sync reads recent changes, plus a few pages
    /// of the periodic comparison so that a large repository never stalls current data.
    async fn refresh_issues(&self, context: &Context) -> Result<(), EngineError> {
        let started = self.clock.now();
        let (loaded, due, listing, watermark) = self.apply(context, |_, runtime| {
            let due = runtime
                .reconciled_at
                .is_none_or(|at| started - at >= self.config.reconcile_interval);
            Ok((
                runtime.last_success.is_some(),
                due,
                runtime.listing.clone(),
                runtime.updated_watermark,
            ))
        })?;
        let path = format!("/repos/{}/issues?state=all&per_page=100", context.name);
        let complete = format!("{path}&sort=created&direction=asc");
        let mut newest = watermark;

        if loaded {
            let mut target = format!("{path}&sort=updated&direction=desc");
            loop {
                let page = self.issue_page(context, &target).await?;
                newest = newest.max(page.newest);
                match page.next {
                    Some(next) if page.oldest >= watermark => target = next,
                    _ => break,
                }
            }
        }

        if !loaded || listing.is_some() || due {
            let mut listing = listing.unwrap_or(Listing {
                next: complete,
                seen: HashSet::new(),
            });
            let mut pages = 0;
            loop {
                let page = self.issue_page(context, &listing.next).await?;
                listing.seen.extend(page.numbers);
                if !loaded {
                    newest = newest.max(page.newest);
                }
                pages += 1;
                let Some(next) = page.next else {
                    self.finish_listing(context, &listing.seen).await?;
                    break;
                };
                listing.next = next;
                if loaded && pages >= self.config.reconcile_pages_per_sync {
                    self.apply(context, |_, runtime| {
                        runtime.listing = Some(listing);
                        Ok(())
                    })?;
                    break;
                }
            }
        }

        self.apply(context, |_, runtime| {
            runtime.updated_watermark = newest;
            runtime.last_success = Some(started);
            Ok(())
        })
    }

    /// Stores one page of a repository's issues and pull requests.
    async fn issue_page(&self, context: &Context, target: &str) -> Result<IssuePage, EngineError> {
        let requested = self.clock.now();
        let page = self.client.get(&context.token, target, true).await?;
        let mut result = IssuePage {
            numbers: Vec::new(),
            oldest: i64::MAX,
            newest: 0,
            next: page.next,
        };
        let mut items = Vec::new();
        for item in array(&page.body)? {
            let updated = timestamp(&item["updated_at"])?;
            result.oldest = result.oldest.min(updated);
            result.newest = result.newest.max(updated);
            let number = item["number"].as_u64().ok_or_else(unexpected)?;
            result.numbers.push(number);
            let issue = if item["pull_request"].is_object() {
                None
            } else {
                Some(issue_data(item, number, &context.attention_label)?)
            };
            items.push((number, issue));
        }
        self.apply(context, |db, runtime| {
            runtime.access = Access::Confirmed(requested);
            for (number, issue) in &items {
                match issue {
                    Some(issue) => store::save_issue(db, context.repository, issue, requested)?,
                    None => store::save_pull_request(db, context.repository, *number)?,
                }
            }
            Ok(())
        })?;
        Ok(result)
    }

    /// Looks up stored issues absent from a complete listing: deleted or transferred.
    async fn finish_listing(
        &self,
        context: &Context,
        seen: &HashSet<u64>,
    ) -> Result<(), EngineError> {
        let known = self.apply(context, |db, _| {
            store::present_numbers(db, context.repository)
        })?;
        for number in known.into_iter().filter(|number| !seen.contains(number)) {
            self.resolve_missing(context, number).await?;
        }
        let now = self.clock.now();
        self.apply(context, |_, runtime| {
            runtime.listing = None;
            runtime.reconciled_at = Some(now);
            Ok(())
        })
    }

    async fn resolve_missing(&self, context: &Context, number: u64) -> Result<(), EngineError> {
        let path = format!("/repos/{}/issues/{number}", context.name);
        let moved_to = match self.client.get(&context.token, &path, false).await {
            Ok(page) => {
                let repository = page.body["repository_url"].as_str().unwrap_or_default();
                let here = format!("/repos/{}", context.name).to_lowercase();
                if repository.to_lowercase().ends_with(&here) {
                    return Ok(());
                }
                page.body["node_id"].as_str().map(str::to_owned)
            }
            Err(GitHubError::Gone | GitHubError::NotFound) => None,
            Err(error) => return Err(error.into()),
        };
        let now = self.clock.now();
        self.apply(context, |db, runtime| {
            runtime.blockers.remove(&number);
            store::mark_gone(db, context.repository, number, now, moved_to.as_deref())
        })
    }

    async fn refresh_history(&self, context: &Context) -> Result<(), EngineError> {
        let (complete, unavailable, next, known) = self.apply(context, |_, runtime| {
            Ok((
                runtime.history_complete,
                runtime.history_unavailable,
                runtime.history_next.clone(),
                runtime.newest_event,
            ))
        })?;
        if unavailable {
            return Ok(());
        }
        let first = format!("/repos/{}/issues/events?per_page=100", context.name);
        let mut target = next.unwrap_or_else(|| first.clone());
        let mut newest = known;
        let mut pages = 0;
        loop {
            let requested = self.clock.now();
            let cache = complete && target == first;
            let page = match self.client.get(&context.token, &target, cache).await {
                // GitHub refuses to page beyond a fixed depth in very large repositories.
                Err(GitHubError::Status(422)) => {
                    return self.apply(context, |_, runtime| {
                        runtime.history_unavailable = true;
                        runtime.history_complete = false;
                        Ok(())
                    });
                }
                other => other?,
            };
            let mut changes = Vec::new();
            let mut caught_up = false;
            let mut dependencies_changed = false;
            for event in array(&page.body)? {
                let id = event["id"].as_i64().ok_or_else(unexpected)?;
                caught_up |= id <= known;
                newest = newest.max(id);
                // A dependency change need not alter the issue's update time.
                dependencies_changed |= complete
                    && id > known
                    && event["event"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("blocked_by_"));
                if let Some((number, change)) = issue_change(event, &context.attention_label)? {
                    changes.push((id, number, change));
                }
            }
            pages += 1;
            let finished = page.next.is_none() || (complete && caught_up);
            self.apply(context, |db, runtime| {
                runtime.access = Access::Confirmed(requested);
                if dependencies_changed {
                    runtime.reconciled_at = None;
                    runtime.listing = None;
                }
                for (id, number, change) in &changes {
                    store::save_event(db, context.repository, *id, *number, *change)?;
                }
                if !complete {
                    runtime.newest_event = newest;
                    runtime.history_next = page.next.clone();
                    runtime.history_complete = finished;
                } else if finished {
                    runtime.newest_event = newest;
                }
                Ok(())
            })?;
            match page.next {
                Some(next) if !finished => target = next,
                _ => return Ok(()),
            }
            if !complete && pages >= self.config.history_pages_per_sync {
                return Ok(());
            }
        }
    }

    async fn refresh_dependencies(&self, context: &Context) -> Result<(), EngineError> {
        let issues = self.apply(context, |db, _| {
            store::attention_issues(db, context.repository)
        })?;
        for issue in issues {
            // The issue list already shows there is nothing to fetch.
            if issue.total_blocked_by == 0 {
                continue;
            }
            let requested = self.clock.now();
            let mut target = format!(
                "/repos/{}/issues/{}/dependencies/blocked_by?per_page=100",
                context.name, issue.number
            );
            let mut blockers = Vec::new();
            loop {
                let page = match self.client.get(&context.token, &target, true).await {
                    Err(GitHubError::NotFound | GitHubError::Gone) => {
                        self.apply(context, |_, runtime| {
                            runtime.blockers.remove(&issue.number);
                            runtime.reconciled_at = None;
                            runtime.listing = None;
                            Ok(())
                        })?;
                        break;
                    }
                    other => other?,
                };
                for item in array(&page.body)? {
                    blockers.push(blocker(item)?);
                }
                match page.next {
                    Some(next) => target = next,
                    None => {
                        self.apply(context, |_, runtime| {
                            runtime.blockers.insert(issue.number, (requested, blockers));
                            Ok(())
                        })?;
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Accepts `owner/name` or a GitHub.com repository URL.
    pub async fn add_repository(&self, input: &str) -> Result<(), EngineError> {
        let (owner, name) = parse_repository(input).ok_or(EngineError::InvalidRequest(
            "Enter owner/repository or a https://github.com/owner/repository URL.",
        ))?;
        let (identity, epoch, token) = self.current(&self.state())?;
        let started = self.clock.now();
        let path = format!("/repos/{owner}/{name}");
        let page = match self.client.get(&token, &path, false).await {
            Err(GitHubError::NotFound | GitHubError::Denied) => {
                return Err(EngineError::InvalidRequest(
                    "Repository not found, or your GitHub account cannot access it.",
                ));
            }
            other => other?,
        };
        let id = page.body["id"].as_i64().ok_or_else(unexpected)?;
        let full_name = page.body["full_name"].as_str().ok_or_else(unexpected)?;
        let mut state = self.state();
        if state.epoch != epoch || state.owner != Some(identity) {
            return Err(EngineError::Stopped);
        }
        store::select(&state.db, identity, id, full_name)?;
        let runtime = state.repositories.entry(id).or_default();
        runtime.access = Access::Confirmed(started);
        runtime.next_due = 0;
        Ok(())
    }

    pub fn remove_repository(&self, repository: i64) -> Result<(), EngineError> {
        let mut state = self.state();
        let (identity, ..) = self.current(&state)?;
        store::deselect(&state.db, identity, repository)?;
        state.repositories.remove(&repository);
        self.client.clear_cache();
        Ok(())
    }

    pub fn set_labels(&self, labels: &Labels) -> Result<(), EngineError> {
        let trimmed = |label: &str| {
            let label = label.trim();
            // GitHub allows no longer names.
            (1..=50)
                .contains(&label.chars().count())
                .then(|| label.to_owned())
                .ok_or(EngineError::InvalidRequest(
                    "Enter a label of 1 to 50 characters for each state.",
                ))
        };
        let labels = Labels {
            needs_human: trimmed(&labels.needs_human)?,
            in_progress: trimmed(&labels.in_progress)?,
            available: trimmed(&labels.available)?,
        };
        let mut state = self.state();
        self.current(&state)?;
        if store::save_labels(&state.db, &labels)? {
            // Work in progress used the previous label, so its results must not be recorded.
            state.repositories.clear();
            state.epoch += 1;
        }
        Ok(())
    }

    /// Repositories the account can access, for browsing and searching.
    pub async fn available_repositories(&self) -> Result<Value, EngineError> {
        let (identity, epoch, token) = self.current(&self.state())?;
        let mut target = "/user/repos?per_page=100&sort=full_name".to_owned();
        let mut found = Vec::new();
        loop {
            let page = self.client.get(&token, &target, true).await?;
            for item in array(&page.body)? {
                found.push((
                    item["id"].as_i64().ok_or_else(unexpected)?,
                    item["full_name"]
                        .as_str()
                        .ok_or_else(unexpected)?
                        .to_owned(),
                    item["private"].as_bool().unwrap_or(true),
                ));
            }
            match page.next {
                Some(next) => target = next,
                None => break,
            }
        }
        let state = self.state();
        if state.epoch != epoch || state.owner != Some(identity) {
            return Err(EngineError::Stopped);
        }
        let selected: HashSet<i64> = store::selections(&state.db, identity)?
            .iter()
            .map(|selection| selection.id)
            .collect();
        Ok(found
            .into_iter()
            .map(|(id, name, private)| {
                json!({"id": id, "name": name, "private": private, "selected": selected.contains(&id)})
            })
            .collect())
    }

    /// The view for a period of `days` local calendar dates whose first starts at `start`.
    pub fn dashboard(&self, days: u32, start: i64) -> Result<Value, EngineError> {
        let now = self.clock.now();
        let age = now - start;
        let span = i64::from(days) * DAY;
        if ![7, 30, 90].contains(&days) || age < span - DAY - 2 * HOUR || age > span + 2 * HOUR {
            return Err(EngineError::InvalidRequest("Unsupported period."));
        }
        let state = self.state();
        let Ok((identity, epoch, _)) = self.current(&state) else {
            return Ok(json!({
                "epoch": state.epoch,
                "identity": {"verified": false, "problem": state.identity_problem},
            }));
        };
        let login = state
            .identity
            .as_ref()
            .map(|identity| identity.login.clone());
        let labels = store::labels(&state.db)?;

        let never_checked = Runtime::default();
        let mut records = Vec::new();
        let mut repositories = Vec::new();
        let mut shown = Vec::new();
        let mut hidden = HashSet::new();
        let mut excluded = Vec::new();
        for selection in store::selections(&state.db, identity)? {
            let runtime = state
                .repositories
                .get(&selection.id)
                .unwrap_or(&never_checked);
            let (status, detail) = match &runtime.access {
                Access::Confirmed(at) if now - at <= self.config.confirmation_ttl => {
                    match runtime.last_success {
                        None => ("loading", runtime.update_error.clone()),
                        Some(last)
                            if runtime.update_error.is_some()
                                || now - last > self.config.stale_after =>
                        {
                            ("stale", runtime.update_error.clone())
                        }
                        Some(_) => ("ok", None),
                    }
                }
                Access::Confirmed(_) => (
                    "unconfirmed",
                    runtime
                        .update_error
                        .clone()
                        .or_else(|| Some("the last confirmation has expired".to_owned())),
                ),
                Access::Denied(reason) => ("denied", Some(reason.clone())),
                Access::Unconfirmed(reason) => ("unconfirmed", Some(reason.clone())),
                Access::Checking => ("loading", runtime.update_error.clone()),
            };
            let visible = status == "ok" || status == "stale";
            if visible {
                let mut record = store::record(&state.db, selection.id)?;
                record.inventory_complete = true;
                record.history_complete = runtime.history_complete;
                records.push(record);
                shown.push((selection.id, selection.full_name.clone(), status, runtime));
            } else {
                excluded.push(selection.full_name.clone());
                if status == "loading" {
                    // Authorized but not yet loaded: totals for the population are incomplete.
                    records.push(RepositoryRecord::default());
                } else {
                    hidden.insert(selection.full_name.to_lowercase());
                }
            }
            repositories.push(json!({
                "id": selection.id,
                "name": selection.full_name,
                "status": status,
                "detail": detail,
                "historyComplete": visible && runtime.history_complete,
                "historyUnavailable": visible && runtime.history_unavailable,
                "lastSuccessAt": runtime.last_success.filter(|_| visible),
            }));
        }

        let totals = metrics::evaluate(&records, start);
        let has_data = !shown.is_empty();
        let count = |value: u64, complete: bool| {
            let complete = has_data && complete && excluded.is_empty();
            // An incomplete zero is not evidence of zero.
            let value = (has_data && (complete || value > 0)).then_some(value);
            (value, complete)
        };
        let events = |value: u64, complete: bool| {
            let (value, complete) = count(value, complete);
            json!({
                "value": value,
                "complete": complete,
                "perDay": value.map(|value| value as f64 / f64::from(days)),
            })
        };
        let history_loading = shown
            .iter()
            .any(|(.., runtime)| !runtime.history_complete && !runtime.history_unavailable);
        let level = |value: u64, baseline: Option<u64>| {
            let (shown_value, complete) = count(value, totals.current_complete);
            let change = baseline
                .filter(|_| has_data && totals.current_complete)
                .map(|baseline| value as i64 - baseline as i64);
            let note = match change {
                Some(_) => None,
                None if !has_data || !totals.current_complete => {
                    Some("current data is not complete")
                }
                None if history_loading => Some("history is still loading"),
                None => Some("history is incomplete"),
            };
            json!({"value": shown_value, "complete": complete, "change": change, "changeNote": note})
        };

        let mut attention = Vec::new();
        for (id, name, status, runtime) in &shown {
            for issue in store::attention_issues(&state.db, *id)? {
                let blocking = blocking(
                    runtime
                        .blockers
                        .get(&issue.number)
                        .filter(|(at, _)| now - at <= self.config.confirmation_ttl)
                        .map(|(_, blockers)| blockers.as_slice()),
                    issue.blocked_by,
                    issue.total_blocked_by,
                    &hidden,
                );
                attention.push(json!({
                    "repository": name,
                    "number": issue.number,
                    "title": issue.title,
                    "url": issue.url,
                    "reason": labels.needs_human,
                    "stale": *status == "stale",
                    "blocking": blocking,
                }));
            }
        }

        Ok(json!({
            "epoch": epoch,
            "identity": {"verified": true, "login": login},
            "period": {"days": days, "start": start},
            "labels": labels,
            "repositories": repositories,
            "summary": {
                "opened": events(totals.opened, totals.opened_complete),
                "closed": events(totals.closed, totals.events_complete),
                "reopened": events(totals.reopened, totals.events_complete),
                "backlog": level(totals.backlog, totals.backlog_baseline),
                "attention": level(totals.attention, totals.attention_baseline),
                "stale": shown.iter().any(|(_, _, status, _)| *status == "stale"),
                "excluded": excluded,
            },
            "attention": attention,
        }))
    }
}

fn refused(error: &GitHubError) -> Access {
    match error {
        GitHubError::Unauthorized
        | GitHubError::Denied
        | GitHubError::NotFound
        | GitHubError::Gone => Access::Denied(error.to_string()),
        _ => Access::Unconfirmed(error.to_string()),
    }
}

/// `items` is `None` when the blocker list has not been confirmed recently.
fn blocking(
    items: Option<&[Blocker]>,
    open_count: u64,
    total_count: u64,
    hidden: &HashSet<String>,
) -> Value {
    if total_count == 0 {
        return json!({"status": "unblocked", "blockers": [], "detailsUnavailable": false});
    }
    let Some(items) = items else {
        return json!({"status": "unknown", "blockers": [], "detailsUnavailable": true});
    };
    let visible: Vec<&Blocker> = items
        .iter()
        .filter(|blocker| !hidden.contains(&blocker.repository.to_lowercase()))
        .collect();
    let open: Vec<Value> = visible
        .iter()
        .filter(|blocker| blocker.open)
        .map(|blocker| {
            json!({
                "repository": blocker.repository,
                "number": blocker.number,
                "title": blocker.title,
                "url": blocker.url,
            })
        })
        .collect();
    let all_visible = visible.len() as u64 >= total_count;
    let (status, unavailable) = if !open.is_empty() {
        ("blocked", !all_visible && open_count > open.len() as u64)
    } else if all_visible {
        ("unblocked", false)
    } else if open_count > 0 {
        ("blocked", true)
    } else {
        ("unknown", true)
    };
    json!({"status": status, "blockers": open, "detailsUnavailable": unavailable})
}

fn unexpected() -> EngineError {
    // A successful response that cannot be read must not look like an empty one.
    EngineError::GitHub(GitHubError::Status(502))
}

fn array(value: &Value) -> Result<&Vec<Value>, EngineError> {
    value.as_array().ok_or_else(unexpected)
}

fn timestamp(value: &Value) -> Result<i64, EngineError> {
    value
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.timestamp_millis())
        .ok_or_else(unexpected)
}

fn issue_data(item: &Value, number: u64, attention_label: &str) -> Result<IssueData, EngineError> {
    let text = |field: &str| {
        item[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(unexpected)
    };
    let dependencies = &item["issue_dependencies_summary"];
    Ok(IssueData {
        number,
        node_id: text("node_id")?,
        title: text("title")?,
        url: text("html_url")?,
        open: text("state")? == "open",
        attention: item["labels"]
            .as_array()
            .ok_or_else(unexpected)?
            .iter()
            .any(|label| is_label(&label["name"], attention_label)),
        created_at: timestamp(&item["created_at"])?,
        blocked_by: dependencies["blocked_by"].as_u64().unwrap_or(0),
        // Without a summary, the blocker list can never be shown to be complete.
        total_blocked_by: dependencies["total_blocked_by"]
            .as_u64()
            .unwrap_or(i64::MAX as u64),
    })
}

fn is_label(name: &Value, label: &str) -> bool {
    name.as_str()
        .is_some_and(|name| store::same_label(name, label))
}

fn issue_change(
    event: &Value,
    attention_label: &str,
) -> Result<Option<(u64, Change)>, EngineError> {
    let Some(kind) = event["event"].as_str().and_then(store::change_kind) else {
        return Ok(None);
    };
    if matches!(kind, ChangeKind::Labeled | ChangeKind::Unlabeled)
        && !is_label(&event["label"]["name"], attention_label)
    {
        return Ok(None);
    }
    let issue = &event["issue"];
    match issue["number"].as_u64() {
        Some(number) if !issue["pull_request"].is_object() => {
            let at = timestamp(&event["created_at"])?;
            Ok(Some((number, Change { at, kind })))
        }
        _ => Ok(None),
    }
}

fn blocker(item: &Value) -> Result<Blocker, EngineError> {
    let mut path = item["repository_url"]
        .as_str()
        .ok_or_else(unexpected)?
        .rsplit('/');
    let (name, owner) = (path.next(), path.next());
    Ok(Blocker {
        repository: format!(
            "{}/{}",
            owner.ok_or_else(unexpected)?,
            name.ok_or_else(unexpected)?
        ),
        number: item["number"].as_u64().ok_or_else(unexpected)?,
        title: item["title"].as_str().ok_or_else(unexpected)?.to_owned(),
        url: item["html_url"].as_str().ok_or_else(unexpected)?.to_owned(),
        open: item["state"].as_str() == Some("open"),
    })
}

fn parse_repository(input: &str) -> Option<(&str, &str)> {
    let input = input.trim();
    let path = input
        .strip_prefix("https://github.com/")
        .unwrap_or(input)
        .trim_end_matches('/');
    let (owner, name) = path.split_once('/')?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    let valid = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (valid(owner) && valid(name)).then_some((owner, name))
}
