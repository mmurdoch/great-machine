//! Read-only GitHub REST client with conditional requests and rate-limit backoff.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{self, HeaderMap};
use serde_json::Value;

use crate::Clock;

#[derive(Clone, Eq, PartialEq)]
pub struct Token(String);

impl Token {
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token(redacted)")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GitHubError {
    Unauthorized,
    Denied,
    NotFound,
    Gone,
    /// GitHub answered this request with a rate limit.
    RateLimited,
    /// Nothing was sent because an earlier rate limit has not yet expired.
    Backoff,
    Status(u16),
    Unreachable,
}

impl fmt::Display for GitHubError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => formatter.write_str("GitHub rejected the credential"),
            Self::Denied => formatter.write_str("GitHub denied access"),
            Self::NotFound => formatter.write_str("not found, or access was removed"),
            Self::Gone => formatter.write_str("no longer available on GitHub"),
            Self::RateLimited | Self::Backoff => formatter.write_str("GitHub rate limit reached"),
            Self::Status(status) => write!(formatter, "GitHub returned HTTP {status}"),
            Self::Unreachable => formatter.write_str("GitHub could not be reached"),
        }
    }
}

#[derive(Clone)]
pub struct Page {
    pub body: Arc<Value>,
    pub next: Option<String>,
}

struct Cached {
    etag: String,
    page: Page,
}

pub struct Client {
    http: reqwest::Client,
    base: String,
    clock: Clock,
    cache: Mutex<HashMap<String, Cached>>,
    blocked_until: AtomicI64,
    strikes: AtomicU32,
}

impl Client {
    pub fn new(base: impl Into<String>, clock: Clock) -> Result<Self, reqwest::Error> {
        let base: String = base.into();
        let mut builder = reqwest::Client::builder()
            .user_agent("great-machine")
            .timeout(Duration::from_secs(8));
        if base.starts_with("http://127.0.0.1:") {
            builder = builder.no_proxy();
        }
        Ok(Self {
            http: builder.build()?,
            base,
            clock,
            cache: Mutex::default(),
            blocked_until: AtomicI64::new(0),
            strikes: AtomicU32::new(0),
        })
    }

    pub fn clear_cache(&self) {
        self.cache.lock().unwrap().clear();
    }

    pub fn is_backing_off(&self) -> bool {
        self.clock.now() < self.blocked_until.load(Ordering::SeqCst)
    }

    /// `target` is an API path or a pagination link returned by an earlier call.
    pub async fn get(&self, token: &Token, target: &str, cache: bool) -> Result<Page, GitHubError> {
        let url = if target.starts_with('/') {
            format!("{}{target}", self.base)
        } else if target.starts_with(&format!("{}/", self.base)) {
            target.to_owned()
        } else {
            // Never send the credential anywhere else.
            return Err(GitHubError::Unreachable);
        };
        if self.is_backing_off() {
            return Err(GitHubError::Backoff);
        }

        let mut request = self
            .http
            .get(&url)
            .bearer_auth(&token.0)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        let cached = self
            .cache
            .lock()
            .unwrap()
            .get(&url)
            .map(|entry| (entry.etag.clone(), entry.page.clone()));
        if let Some((etag, _)) = &cached {
            request = request.header(header::IF_NONE_MATCH, etag);
        }

        let response = request.send().await.map_err(|_| GitHubError::Unreachable)?;
        let status = response.status();
        let headers = response.headers().clone();
        let exhausted = text(&headers, "x-ratelimit-remaining") == Some("0");
        let reset = text(&headers, "x-ratelimit-reset")
            .and_then(|value| value.parse::<i64>().ok())
            .map(|seconds| seconds * 1000);

        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            self.strikes.store(0, Ordering::SeqCst);
            if exhausted && let Some(reset) = reset {
                self.blocked_until.store(reset, Ordering::SeqCst);
            }
        }
        if status == StatusCode::NOT_MODIFIED {
            return cached.map(|(_, page)| page).ok_or(GitHubError::Status(304));
        }
        if status.is_success() {
            let body: Value = response
                .json()
                .await
                .map_err(|_| GitHubError::Unreachable)?;
            let page = Page {
                body: Arc::new(body),
                next: text(&headers, header::LINK.as_str()).and_then(next_link),
            };
            if cache && let Some(etag) = text(&headers, header::ETAG.as_str()) {
                let entry = Cached {
                    etag: etag.to_owned(),
                    page: page.clone(),
                };
                let mut entries = self.cache.lock().unwrap();
                // Pagination cursors change over time, so old links would accumulate.
                if entries.len() >= 2000 {
                    entries.clear();
                }
                entries.insert(url, entry);
            }
            return Ok(page);
        }

        self.cache.lock().unwrap().remove(&url);
        match status {
            StatusCode::UNAUTHORIZED => Err(GitHubError::Unauthorized),
            StatusCode::NOT_FOUND => Err(GitHubError::NotFound),
            StatusCode::GONE => Err(GitHubError::Gone),
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = text(&headers, header::RETRY_AFTER.as_str())
                    .and_then(|value| value.parse::<i64>().ok());
                let body = response.text().await.unwrap_or_default();
                let now = self.clock.now();
                let until = if let Some(seconds) = retry_after {
                    Some(now + seconds * 1000)
                } else if exhausted {
                    Some(reset.unwrap_or(now + 60_000))
                } else if status == StatusCode::TOO_MANY_REQUESTS || body.contains("rate limit") {
                    let strikes = self.strikes.fetch_add(1, Ordering::SeqCst).min(4);
                    Some(now + (60_000 << strikes))
                } else {
                    None
                };
                match until {
                    Some(until) => {
                        self.blocked_until.store(until, Ordering::SeqCst);
                        Err(GitHubError::RateLimited)
                    }
                    None => Err(GitHubError::Denied),
                }
            }
            other => Err(GitHubError::Status(other.as_u16())),
        }
    }
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn next_link(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (url, relation) = part.split_once(';')?;
        relation.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
    })
}
