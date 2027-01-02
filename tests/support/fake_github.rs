//! A controlled stand-in for the parts of the GitHub REST API the application reads.
//! Used by tests and measurement; it never talks to github.com.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

pub const TOKEN: &str = "controlled-test-credential";

struct Issue {
    title: String,
    node_id: String,
    open: bool,
    labels: Vec<String>,
    pull_request: bool,
    blockers: Vec<(String, u64)>,
    created_at: i64,
    updated_at: i64,
}

struct Repository {
    id: i64,
    private: bool,
    issues: BTreeMap<u64, Issue>,
    events: Vec<Value>,
    next_number: u64,
}

pub struct World {
    repositories: BTreeMap<String, Repository>,
    /// The credential the application currently sees, as `gh auth token` would report it.
    pub token: Arc<Mutex<Option<String>>>,
    accounts: HashMap<String, (i64, String)>,
    pub denied: HashSet<String>,
    /// Requests whose path contains one of these fail with HTTP 500.
    pub failing: Vec<String>,
    /// While set, every request is rate limited with this `Retry-After`.
    pub rate_limit: Option<u64>,
    pub full_responses: u64,
    pub not_modified: u64,
    pub limited: u64,
    next_id: i64,
}

pub fn now() -> i64 {
    Utc::now().timestamp_millis()
}

fn time(at: i64) -> String {
    DateTime::from_timestamp_millis(at)
        .unwrap()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl Default for World {
    fn default() -> Self {
        Self {
            repositories: BTreeMap::new(),
            token: Arc::new(Mutex::new(Some(TOKEN.to_owned()))),
            accounts: HashMap::from([(TOKEN.to_owned(), (1, "octocat".to_owned()))]),
            denied: HashSet::new(),
            failing: Vec::new(),
            rate_limit: None,
            full_responses: 0,
            not_modified: 0,
            limited: 0,
            next_id: 1000,
        }
    }
}

impl World {
    fn id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn repository(&mut self, name: &str, private: bool) {
        let id = self.id();
        let repository = Repository {
            id,
            private,
            issues: BTreeMap::new(),
            events: Vec::new(),
            next_number: 1,
        };
        self.repositories.insert(name.to_owned(), repository);
    }

    fn insert(&mut self, name: &str, mut issue: Issue) -> u64 {
        issue.node_id = format!("I_{}", self.id());
        let repository = self.repositories.get_mut(name).unwrap();
        let number = repository.next_number;
        repository.next_number += 1;
        repository.issues.insert(number, issue);
        number
    }

    fn event(&mut self, name: &str, number: u64, kind: &str, label: Option<&str>, at: i64) {
        let id = self.id();
        let repository = self.repositories.get_mut(name).unwrap();
        let mut issue = json!({"number": number});
        if repository.issues[&number].pull_request {
            issue["pull_request"] = json!({});
        }
        repository.events.push(json!({
            "id": id,
            "event": kind,
            "created_at": time(at),
            "label": label.map(|name| json!({"name": name})),
            "issue": issue,
        }));
        repository.issues.get_mut(&number).unwrap().updated_at = at;
    }

    fn blank(title: &str, at: i64) -> Issue {
        Issue {
            title: title.to_owned(),
            node_id: String::new(),
            open: true,
            labels: Vec::new(),
            pull_request: false,
            blockers: Vec::new(),
            created_at: at,
            updated_at: at,
        }
    }

    pub fn open(&mut self, name: &str, title: &str, labels: &[&str], at: i64) -> u64 {
        let number = self.insert(name, Self::blank(title, at));
        for label in labels {
            self.label(name, number, label, at);
        }
        number
    }

    pub fn pull_request(&mut self, name: &str, at: i64) -> u64 {
        let mut issue = Self::blank("A pull request", at);
        issue.pull_request = true;
        self.insert(name, issue)
    }

    fn issue(&mut self, name: &str, number: u64) -> &mut Issue {
        self.repositories
            .get_mut(name)
            .unwrap()
            .issues
            .get_mut(&number)
            .unwrap()
    }

    pub fn close(&mut self, name: &str, number: u64, at: i64) {
        self.issue(name, number).open = false;
        self.event(name, number, "closed", None, at);
    }

    pub fn reopen(&mut self, name: &str, number: u64, at: i64) {
        self.issue(name, number).open = true;
        self.event(name, number, "reopened", None, at);
    }

    pub fn label(&mut self, name: &str, number: u64, label: &str, at: i64) {
        self.issue(name, number).labels.push(label.to_owned());
        self.event(name, number, "labeled", Some(label), at);
    }

    pub fn unlabel(&mut self, name: &str, number: u64, label: &str, at: i64) {
        self.issue(name, number).labels.retain(|l| l != label);
        self.event(name, number, "unlabeled", Some(label), at);
    }

    /// Records an event without changing the issue's update time, as a new dependency may.
    pub fn block(&mut self, name: &str, number: u64, by: &str, blocker: u64) {
        let id = self.id();
        let repository = self.repositories.get_mut(name).unwrap();
        repository
            .issues
            .get_mut(&number)
            .unwrap()
            .blockers
            .push((by.to_owned(), blocker));
        repository.events.push(json!({
            "id": id,
            "event": "blocked_by_added",
            "created_at": time(now()),
            "issue": {"number": number},
        }));
    }

    pub fn delete(&mut self, name: &str, number: u64) {
        let repository = self.repositories.get_mut(name).unwrap();
        repository.issues.remove(&number);
        repository
            .events
            .retain(|event| event["issue"]["number"] != number);
    }

    pub fn transfer(&mut self, from: &str, number: u64, to: &str, at: i64) -> u64 {
        let source = self.repositories.get_mut(from).unwrap();
        let issue = source.issues.remove(&number).unwrap();
        let (history, kept): (Vec<Value>, Vec<Value>) = std::mem::take(&mut source.events)
            .into_iter()
            .partition(|event| event["issue"]["number"] == number);
        source.events = kept;
        let new = self.insert(to, issue);
        for mut event in history {
            event["id"] = json!(self.id());
            event["issue"]["number"] = json!(new);
            self.repositories.get_mut(to).unwrap().events.push(event);
        }
        self.event(to, new, "transferred", None, at);
        new
    }

    /// Signs the application in as another account, or out when `login` is `None`.
    pub fn switch_account(&mut self, login: Option<&str>) {
        let token = login.map(|login| {
            if login == "octocat" {
                return TOKEN.to_owned();
            }
            let token = format!("{TOKEN}_{login}");
            let id = self.id();
            self.accounts
                .entry(token.clone())
                .or_insert((id, login.to_owned()));
            token
        });
        *self.token.lock().unwrap() = token;
    }

    /// Applies a command from the `/control` endpoint.
    fn control(&mut self, command: &Value) -> Value {
        let text = |field: &str| command[field].as_str().unwrap_or_default().to_owned();
        let name = text("repository");
        let number = command["number"].as_u64().unwrap_or_default();
        let days = command["daysAgo"].as_i64().unwrap_or_default();
        let at = now() - days * 86_400_000;
        match text("action").as_str() {
            "open" => {
                let labels: Vec<&str> = command["labels"]
                    .as_array()
                    .map(|labels| labels.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                return json!({"number": self.open(&name, &text("title"), &labels, at)});
            }
            "close" => self.close(&name, number, at),
            "reopen" => self.reopen(&name, number, at),
            "label" => self.label(&name, number, &text("label"), at),
            "unlabel" => self.unlabel(&name, number, &text("label"), at),
            "block" => self.block(
                &name,
                number,
                &name,
                command["by"].as_u64().unwrap_or_default(),
            ),
            "deny" => {
                self.denied.insert(name);
            }
            "allow" => {
                self.denied.remove(&name);
            }
            "fail" => self.failing.push(text("path")),
            "recover" => self.failing.clear(),
            "rate_limit" => self.rate_limit = command["seconds"].as_u64(),
            "switch_account" => self.switch_account(command["login"].as_str()),
            "stats" => {
                return json!({
                    "fullResponses": self.full_responses,
                    "notModified": self.not_modified,
                    "rateLimited": self.limited,
                });
            }
            _ => return json!({"error": "unknown action"}),
        }
        json!({})
    }

    fn issue_json(&self, base: &str, name: &str, number: u64) -> Value {
        let issue = &self.repositories[name].issues[&number];
        let open_blockers = issue
            .blockers
            .iter()
            .filter(|(repository, blocker)| self.repositories[repository].issues[blocker].open)
            .count();
        let labels: Vec<Value> = issue
            .labels
            .iter()
            .map(|name| json!({"name": name}))
            .collect();
        let mut value = json!({
            "number": number,
            "node_id": issue.node_id,
            "title": issue.title,
            "html_url": format!("https://github.com/{name}/issues/{number}"),
            "repository_url": format!("{base}/repos/{name}"),
            "state": if issue.open { "open" } else { "closed" },
            "labels": labels,
            "created_at": time(issue.created_at),
            "updated_at": time(issue.updated_at),
            "issue_dependencies_summary": {
                "blocked_by": open_blockers,
                "total_blocked_by": issue.blockers.len(),
            },
        });
        if issue.pull_request {
            value["pull_request"] = json!({});
        }
        value
    }

    fn repository_json(&self, name: &str) -> Value {
        let repository = &self.repositories[name];
        json!({"id": repository.id, "full_name": name, "private": repository.private})
    }

    /// Returns the full result for a path, before pagination.
    fn resource(&self, base: &str, account: &(i64, String), uri: &Uri) -> Option<Value> {
        let parts: Vec<&str> = uri.path().trim_matches('/').split('/').collect();
        match parts.as_slice() {
            ["user"] => Some(json!({"id": account.0, "login": account.1})),
            ["user", "repos"] => Some(
                self.repositories
                    .keys()
                    .filter(|name| !self.denied.contains(*name))
                    .map(|name| self.repository_json(name))
                    .collect(),
            ),
            ["repos", owner, repo, rest @ ..] => {
                let name = format!("{owner}/{repo}");
                if self.denied.contains(&name) {
                    return None;
                }
                let repository = self.repositories.get(&name)?;
                match rest {
                    [] => Some(self.repository_json(&name)),
                    ["issues"] => {
                        let mut numbers: Vec<u64> = repository.issues.keys().copied().collect();
                        if uri.query().unwrap_or_default().contains("sort=updated") {
                            numbers.sort_by_key(|number| {
                                std::cmp::Reverse(repository.issues[number].updated_at)
                            });
                        }
                        Some(
                            numbers
                                .into_iter()
                                .map(|number| self.issue_json(base, &name, number))
                                .collect(),
                        )
                    }
                    ["issues", "events"] => Some(repository.events.iter().rev().cloned().collect()),
                    ["issues", number] => {
                        let number = number.parse().ok()?;
                        repository.issues.get(&number)?;
                        Some(self.issue_json(base, &name, number))
                    }
                    ["issues", number, "dependencies", "blocked_by"] => {
                        let issue = repository.issues.get(&number.parse().ok()?)?;
                        Some(
                            issue
                                .blockers
                                .iter()
                                .filter(|(repository, _)| !self.denied.contains(repository))
                                .map(|(repository, number)| {
                                    self.issue_json(base, repository, *number)
                                })
                                .collect(),
                        )
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn respond(&mut self, uri: &Uri, headers: &HeaderMap) -> Response {
        let text = |name: header::HeaderName| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
        };
        if let Some(seconds) = self.rate_limit {
            self.limited += 1;
            return (
                StatusCode::FORBIDDEN,
                [(header::RETRY_AFTER, seconds.to_string())],
                "API rate limit exceeded",
            )
                .into_response();
        }
        let token = text(header::AUTHORIZATION)
            .strip_prefix("Bearer ")
            .unwrap_or_default();
        let Some(account) = self.accounts.get(token).cloned() else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if self.failing.iter().any(|path| uri.path().contains(path)) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let base = format!("http://{}", text(header::HOST));
        let Some(mut body) = self.resource(&base, &account, uri) else {
            return StatusCode::NOT_FOUND.into_response();
        };

        let query: BTreeMap<&str, &str> = uri
            .query()
            .unwrap_or_default()
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        let mut link = None;
        if let Some(items) = body.as_array() {
            let number = |key: &str, fallback: usize| {
                query
                    .get(key)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(fallback)
            };
            let (size, page) = (number("per_page", 30), number("page", 1));
            if page * size < items.len() {
                let mut pairs: Vec<String> = query
                    .iter()
                    .filter(|(key, _)| **key != "page")
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect();
                pairs.push(format!("page={}", page + 1));
                link = Some(format!(
                    "<{base}{}?{}>; rel=\"next\"",
                    uri.path(),
                    pairs.join("&")
                ));
            }
            body = items
                .iter()
                .skip((page - 1) * size)
                .take(size)
                .cloned()
                .collect();
        }

        let body = body.to_string();
        let mut hasher = DefaultHasher::new();
        (token, &body, &link).hash(&mut hasher);
        let etag = format!("\"{:x}\"", hasher.finish());
        if text(header::IF_NONE_MATCH) == etag {
            self.not_modified += 1;
            return StatusCode::NOT_MODIFIED.into_response();
        }
        self.full_responses += 1;
        let mut response = (
            [
                (header::CONTENT_TYPE, "application/json".to_owned()),
                (header::ETAG, etag),
            ],
            body,
        )
            .into_response();
        if let Some(link) = link {
            response
                .headers_mut()
                .insert(header::LINK, link.parse().unwrap());
        }
        response
    }
}

async fn handle(
    State(world): State<Arc<Mutex<World>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut world = world.lock().unwrap();
    match method {
        Method::GET => world.respond(&uri, &headers),
        Method::POST if uri.path() == "/control" => match serde_json::from_slice(&body) {
            Ok(command) => axum::Json(world.control(&command)).into_response(),
            Err(_) => StatusCode::BAD_REQUEST.into_response(),
        },
        // The application is read-only; anything else is a defect.
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

pub async fn serve(world: Arc<Mutex<World>>, port: u16) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(handle).with_state(world);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address
}
