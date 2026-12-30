//! Which remote folders changed, without listing them.
//!
//! Listing a big folder recursively costs a request for every few folders in
//! it. Google Drive can instead say what changed in the whole account since a
//! cursor, usually in one request. While nothing below a pair changed, its
//! last listing is still what a new one would return, so it is reused.
//!
//! The embedded rclone does not expose change cursors, so this asks Drive
//! directly with the token rclone keeps in the remote's configuration. Every
//! other provider, and every failure, falls back to listing the folder.

use crate::rclone::{self, RcloneRemoteItem};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// A listing is replaced after this long even if no change was reported.
const LISTING_MAX_AGE: Duration = Duration::from_secs(6 * 3600);

/// One answer serves every pair of the remote checked within this time.
const POLL_SHARED: Duration = Duration::from_secs(5);

/// Pages of changes read at once. A longer backlog is not worth reading: the
/// folders are listed again instead.
const MAX_PAGES: usize = 10;

/// An item that changed, and the folders it is in now. A deleted item has no
/// folders, but its own identity is in the listing that contained it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub id: String,
    pub parents: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// The provider has no change cursor, or not for this configuration.
    Unsupported,
    /// The provider refused the request for now.
    RateLimited,
    /// The cursor is no longer accepted: start again from a new one.
    CursorLost,
    Failed,
}

/// Where changes are read from.
pub trait Source {
    /// A cursor for every change from now on.
    fn start(&self, remote: &str) -> Result<String, SourceError>;
    /// The changes since `cursor`, and the cursor after them.
    fn since(&self, remote: &str, cursor: &str) -> Result<(Vec<Change>, String), SourceError>;
}

/// What a poll established about the remote's listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// The listings still held are up to date.
    Current,
    /// The provider refused to answer for now.
    RateLimited,
    /// Nothing is known: list the folder.
    Unknown,
}

struct Cursor {
    token: String,
    polled: Instant,
}

struct Listing {
    remote: String,
    path: String,
    items: Arc<Vec<RcloneRemoteItem>>,
    /// Identities of the listed items, the folder itself and the folders
    /// above it. `None` when the pair is the whole remote: every change counts.
    known: Option<HashSet<String>>,
    taken: Instant,
}

pub struct Tracker {
    source: Box<dyn Source>,
    cursors: HashMap<String, Cursor>,
    listings: HashMap<i32, Listing>,
    /// Identities of the folders above pair roots, by remote and path.
    ancestors: HashMap<(String, String), String>,
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new(Box::new(Drive::default()))
    }
}

impl Tracker {
    pub fn new(source: Box<dyn Source>) -> Self {
        Self {
            source,
            cursors: HashMap::new(),
            listings: HashMap::new(),
            ancestors: HashMap::new(),
        }
    }

    /// Ask what changed on `remote` and drop the listings it affects.
    pub fn poll(&mut self, remote: &str) -> Poll {
        let result = match self.cursors.get(remote) {
            Some(cursor) if cursor.polled.elapsed() < POLL_SHARED => return Poll::Current,
            Some(cursor) => self.source.since(remote, &cursor.token),
            None => self.source.start(remote).map(|token| (Vec::new(), token)),
        };
        match result {
            Ok((changes, token)) => {
                self.apply(remote, &changes);
                self.cursors.insert(
                    remote.to_owned(),
                    Cursor {
                        token,
                        polled: Instant::now(),
                    },
                );
                Poll::Current
            }
            Err(SourceError::RateLimited) => Poll::RateLimited,
            Err(SourceError::Failed) => Poll::Unknown,
            Err(SourceError::Unsupported | SourceError::CursorLost) => {
                self.forget_remote(remote);
                Poll::Unknown
            }
        }
    }

    fn apply(&mut self, remote: &str, changes: &[Change]) {
        if changes.is_empty() {
            return;
        }
        self.listings.retain(|pair, listing| {
            let affected = listing.remote == remote
                && listing.known.as_ref().is_none_or(|known| {
                    changes.iter().any(|change| {
                        known.contains(&change.id)
                            || change.parents.iter().any(|parent| known.contains(parent))
                    })
                });
            if affected {
                tracing::debug!(pair, "the remote folder changed; listing it again");
            }
            !affected
        });
        self.ancestors
            .retain(|(name, _), id| name != remote || !changes.iter().any(|c| c.id == *id));
    }

    /// The pair's last listing, if it is still what the remote holds. Only
    /// meaningful right after [`Self::poll`] answered [`Poll::Current`].
    pub fn listing(
        &self,
        pair: i32,
        remote: &str,
        path: &str,
    ) -> Option<Arc<Vec<RcloneRemoteItem>>> {
        self.listings
            .get(&pair)
            .filter(|listing| {
                listing.remote == remote
                    && listing.path == path
                    && listing.taken.elapsed() < LISTING_MAX_AGE
            })
            .map(|listing| listing.items.clone())
    }

    /// Keep a listing taken after the last poll. `root` is the identity of
    /// the pair's remote folder and `lookup` finds that of a folder above it.
    /// Without every identity a change could go unnoticed, so nothing is kept.
    pub fn keep(
        &mut self,
        pair: i32,
        remote: &str,
        path: &str,
        root: Option<&str>,
        items: Arc<Vec<RcloneRemoteItem>>,
        lookup: impl Fn(&str) -> Option<String>,
    ) {
        self.listings.remove(&pair);
        if !self.cursors.contains_key(remote) {
            return;
        }
        let known = if path.is_empty() {
            None
        } else {
            let Some(root) = root else { return };
            let mut known: HashSet<String> = identities(root).collect();
            for item in items.iter() {
                let Some(id) = &item.id else { return };
                known.extend(identities(id));
            }
            for (end, _) in path.match_indices('/') {
                let key = (remote.to_owned(), path[..end].to_owned());
                if !self.ancestors.contains_key(&key) {
                    let Some(id) = lookup(&key.1) else { return };
                    self.ancestors.insert(key.clone(), id);
                }
                known.extend(identities(&self.ancestors[&key]));
            }
            Some(known)
        };
        self.listings.insert(
            pair,
            Listing {
                remote: remote.to_owned(),
                path: path.to_owned(),
                items,
                known,
                taken: Instant::now(),
            },
        );
    }

    /// List the pair's folder again on its next check.
    pub fn forget(&mut self, pair: i32) {
        self.listings.remove(&pair);
    }

    /// The remote is configured anew: its cursor may be another account's.
    pub fn forget_remote(&mut self, remote: &str) {
        self.cursors.remove(remote);
        self.listings.retain(|_, listing| listing.remote != remote);
        self.ancestors.retain(|(name, _), _| name != remote);
    }
}

/// rclone joins the identities of a shortcut and of its target with a tab.
fn identities(id: &str) -> impl Iterator<Item = String> + '_ {
    id.split('\t')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
}

/// Google Drive's change log.
struct Drive {
    agent: ureq::Agent,
}

impl Default for Drive {
    fn default() -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .try_proxy_from_env(true)
                .build(),
        }
    }
}

const CHANGES_URL: &str = "https://www.googleapis.com/drive/v3/changes";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartReply {
    start_page_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangesReply {
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
    #[serde(default)]
    changes: Vec<ChangeReply>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeReply {
    file_id: Option<String>,
    file: Option<FileReply>,
}

#[derive(Deserialize)]
struct FileReply {
    #[serde(default)]
    parents: Vec<String>,
}

impl From<ChangeReply> for Change {
    fn from(reply: ChangeReply) -> Self {
        Self {
            id: reply.file_id.unwrap_or_default(),
            parents: reply.file.map(|file| file.parents).unwrap_or_default(),
        }
    }
}

/// The access token in a remote's configuration, unless it expired.
fn access_token(config: &serde_json::Value, now: OffsetDateTime) -> Option<String> {
    #[derive(Deserialize)]
    struct Token {
        access_token: String,
        expiry: String,
    }
    let token: Token = serde_json::from_str(config.get("token")?.as_str()?).ok()?;
    let expiry = OffsetDateTime::parse(&token.expiry, &Rfc3339).ok()?;
    (expiry - now > time::Duration::seconds(10)).then_some(token.access_token)
}

/// Whether the user's own change log covers what this remote lists.
fn covered(config: &serde_json::Value) -> bool {
    let set = |key: &str| {
        config
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.is_empty() && value != "false")
    };
    config.get("type").and_then(serde_json::Value::as_str) == Some("drive")
        && set("token")
        && ![
            "team_drive",
            "root_folder_id",
            "shared_with_me",
            "service_account_file",
            "service_account_credentials",
            "impersonate",
        ]
        .into_iter()
        .any(set)
}

/// What a refused request means for the cursor.
fn classify(status: u16, body: &str) -> SourceError {
    match status {
        429 => SourceError::RateLimited,
        403 if rclone::is_rate_limited(body) => SourceError::RateLimited,
        400 | 404 | 410 => SourceError::CursorLost,
        _ => SourceError::Failed,
    }
}

impl Drive {
    fn token(remote: &str) -> Result<String, SourceError> {
        let config = || rclone::sync::get_config(remote).map_err(|_| SourceError::Failed);
        let current = config()?;
        if !covered(&current) {
            return Err(SourceError::Unsupported);
        }
        if let Some(token) = access_token(&current, OffsetDateTime::now_utc()) {
            return Ok(token);
        }
        // rclone renews an expired token on its next request and stores it,
        // whether or not that request then succeeds.
        let renewed = rclone::sync::free_space(remote);
        access_token(&config()?, OffsetDateTime::now_utc()).ok_or(match renewed {
            Err(err) if rclone::is_rate_limited(&err.error) => SourceError::RateLimited,
            _ => SourceError::Failed,
        })
    }

    fn get<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        token: &str,
        query: &[(&str, &str)],
    ) -> Result<T, SourceError> {
        let request = self
            .agent
            .get(url)
            .query_pairs(query.iter().copied())
            .set("Authorization", &format!("Bearer {token}"));
        let response = match request.call() {
            Ok(response) => response,
            Err(ureq::Error::Status(status, response)) => {
                let body = response.into_string().unwrap_or_default();
                let error = classify(status, &body);
                if error != SourceError::RateLimited {
                    tracing::warn!(status, "could not read the remote's changes");
                }
                return Err(error);
            }
            Err(ureq::Error::Transport(err)) => {
                tracing::debug!("could not reach the remote's change log: {}", err.kind());
                return Err(SourceError::Failed);
            }
        };
        let body = response.into_string().map_err(|_| SourceError::Failed)?;
        serde_json::from_str(&body).map_err(|err| {
            tracing::warn!("malformed list of remote changes: {err}");
            SourceError::Failed
        })
    }
}

impl Source for Drive {
    fn start(&self, remote: &str) -> Result<String, SourceError> {
        let token = Self::token(remote)?;
        let reply: StartReply = self.get(
            &format!("{CHANGES_URL}/startPageToken"),
            &token,
            &[("fields", "startPageToken")],
        )?;
        Ok(reply.start_page_token)
    }

    fn since(&self, remote: &str, cursor: &str) -> Result<(Vec<Change>, String), SourceError> {
        let token = Self::token(remote)?;
        let mut changes = Vec::new();
        let mut page = cursor.to_owned();
        for _ in 0..MAX_PAGES {
            let reply: ChangesReply = self.get(
                CHANGES_URL,
                &token,
                &[
                    ("pageToken", &page),
                    ("pageSize", "1000"),
                    ("includeRemoved", "true"),
                    (
                        "fields",
                        "nextPageToken,newStartPageToken,changes(fileId,file(parents))",
                    ),
                ],
            )?;
            changes.extend(reply.changes.into_iter().map(Change::from));
            match (reply.new_start_page_token, reply.next_page_token) {
                (Some(next), _) => return Ok((changes, next)),
                (None, Some(next)) => page = next,
                (None, None) => return Err(SourceError::Failed),
            }
        }
        Err(SourceError::CursorLost)
    }
}

/// How long to leave a remote alone after its provider refused a request.
/// The quota belongs to everyone using the same client, so every pair of the
/// remote waits, and each refusal in a row doubles the wait.
#[derive(Default)]
pub struct Limits(HashMap<String, Limit>);

struct Limit {
    until: Instant,
    step: Duration,
    since: Instant,
}

/// The longest wait after a refusal.
const MAX_WAIT: Duration = Duration::from_secs(15 * 60);

impl Limits {
    /// Whether the remote is still being left alone.
    pub fn waiting(&self, remote: &str) -> bool {
        self.0
            .get(remote)
            .is_some_and(|limit| limit.until > Instant::now())
    }

    /// The provider refused a request: wait at least about `first`. Returns
    /// the wait and for how long the provider has been refusing.
    pub fn refused(&mut self, remote: &str, first: Duration) -> (Duration, Duration) {
        let now = Instant::now();
        let (step, since) = match self.0.get(remote) {
            Some(limit) => (limit.step.saturating_mul(2).max(first), limit.since),
            None => (first, now),
        };
        let step = step.min(MAX_WAIT);
        // Up to a quarter more, so clients refused together do not return
        // together.
        let wait = step + step.mul_f64(f64::from(OffsetDateTime::now_utc().nanosecond()) / 4e9);
        self.0.insert(
            remote.to_owned(),
            Limit {
                until: now + wait,
                step,
                since,
            },
        );
        (wait, since.elapsed())
    }

    /// The provider answered: the next refusal starts from a short wait.
    pub fn accepted(&mut self, remote: &str) {
        self.0.remove(remote);
    }

    /// The person asked for a check: try now, whatever the wait was.
    pub fn try_now(&mut self, remote: &str) {
        if let Some(limit) = self.0.get_mut(remote) {
            limit.until = Instant::now();
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    /// Answers polls from a script; an empty script reports no changes.
    #[derive(Clone, Default)]
    pub struct Script(Rc<RefCell<VecDeque<Answer>>>);

    type Answer = Result<Vec<Change>, SourceError>;

    impl Script {
        pub fn push(&self, answer: Answer) {
            self.0.borrow_mut().push_back(answer);
        }
    }

    impl Source for Script {
        fn start(&self, _remote: &str) -> Result<String, SourceError> {
            Ok("start".into())
        }

        fn since(
            &self,
            _remote: &str,
            _cursor: &str,
        ) -> Result<(Vec<Change>, String), SourceError> {
            let answer = self.0.borrow_mut().pop_front().unwrap_or(Ok(Vec::new()));
            answer.map(|changes| (changes, "next".into()))
        }
    }

    impl Tracker {
        /// Let the next poll ask the source again at once.
        pub fn expire_poll(&mut self) {
            for cursor in self.cursors.values_mut() {
                cursor.polled -= POLL_SHARED;
            }
        }
    }

    fn item(path: &str, id: Option<&str>) -> RcloneRemoteItem {
        RcloneRemoteItem {
            is_dir: false,
            path: path.into(),
            name: path.into(),
            mod_time: OffsetDateTime::UNIX_EPOCH,
            size: 1,
            hashes: Default::default(),
            id: id.map(str::to_owned),
        }
    }

    fn change(id: &str, parents: &[&str]) -> Change {
        Change {
            id: id.into(),
            parents: parents.iter().map(|&parent| parent.into()).collect(),
        }
    }

    /// Pairs 1 (`docs`, with item `a`) and 2 (`sync/x`, with item `b`).
    fn tracker() -> (Tracker, Script) {
        let script = Script::default();
        let mut tracker = Tracker::new(Box::new(script.clone()));
        assert_eq!(tracker.poll("r"), Poll::Current);
        let keep = |tracker: &mut Tracker, pair, path: &str, root: &str, id: &str| {
            let items = Arc::new(vec![item("f", Some(id))]);
            tracker.keep(pair, "r", path, Some(root), items, |above| {
                assert_eq!(above, "sync");
                Some("sync-id".into())
            });
        };
        keep(&mut tracker, 1, "docs", "docs-id", "a");
        keep(&mut tracker, 2, "sync/x", "x-id", "b\ttarget");
        (tracker, script)
    }

    fn held(tracker: &Tracker) -> (bool, bool) {
        (
            tracker.listing(1, "r", "docs").is_some(),
            tracker.listing(2, "r", "sync/x").is_some(),
        )
    }

    #[test]
    fn only_listings_that_know_a_change_are_dropped() {
        for (changed, expected) in [
            (change("other", &["elsewhere"]), (true, true)),
            // Edited, or deleted: a deleted item names no folder.
            (change("a", &[]), (false, true)),
            // Created in, or moved into, a listed folder.
            (change("new", &["docs-id"]), (false, true)),
            // The target of a shortcut.
            (change("target", &["elsewhere"]), (true, false)),
            // The pair's folder itself, or one above it.
            (change("x-id", &["elsewhere"]), (true, false)),
            (change("sync-id", &["root"]), (true, false)),
        ] {
            let (mut tracker, script) = tracker();
            script.push(Ok(vec![changed.clone()]));
            tracker.expire_poll();
            assert_eq!(tracker.poll("r"), Poll::Current);
            assert_eq!(held(&tracker), expected, "{changed:?}");
        }
    }

    #[test]
    fn polls_close_together_ask_once() {
        let (mut tracker, script) = tracker();
        script.push(Ok(vec![change("a", &[])]));
        assert_eq!(tracker.poll("r"), Poll::Current);
        assert_eq!(held(&tracker), (true, true));
        tracker.expire_poll();
        tracker.poll("r");
        assert_eq!(held(&tracker), (false, true));
    }

    #[test]
    fn a_refused_poll_keeps_listings_and_a_lost_cursor_drops_them() {
        let (mut tracker, script) = tracker();
        script.push(Err(SourceError::RateLimited));
        script.push(Err(SourceError::Failed));
        script.push(Err(SourceError::CursorLost));
        tracker.expire_poll();
        assert_eq!(tracker.poll("r"), Poll::RateLimited);
        assert_eq!(tracker.poll("r"), Poll::Unknown);
        assert_eq!(held(&tracker), (true, true));
        assert_eq!(tracker.poll("r"), Poll::Unknown);
        assert_eq!(held(&tracker), (false, false));
    }

    #[test]
    fn listings_without_every_identity_or_a_cursor_are_not_kept() {
        let (mut tracker, _) = tracker();
        let whole = Arc::new(vec![item("f", Some("a"))]);
        let partial = Arc::new(vec![item("f", None)]);
        let none = |_: &str| None;
        tracker.keep(3, "r", "p", None, whole.clone(), none);
        tracker.keep(4, "r", "p", Some("p-id"), partial, none);
        tracker.keep(5, "r", "gone/p", Some("p-id"), whole.clone(), none);
        tracker.keep(6, "unpolled", "p", Some("p-id"), whole.clone(), none);
        for pair in [3, 4, 5, 6] {
            assert!(!tracker.listings.contains_key(&pair), "{pair}");
        }
        // A reused pair number never returns another folder's listing.
        assert!(tracker.listing(1, "r", "other").is_none());
        assert!(tracker.listing(1, "renamed", "docs").is_none());
    }

    #[test]
    fn any_change_affects_a_pair_of_the_whole_remote() {
        let (mut tracker, script) = tracker();
        tracker.keep(3, "r", "", None, Arc::new(vec![item("f", None)]), |_| None);
        assert!(tracker.listing(3, "r", "").is_some());
        script.push(Ok(vec![change("other", &["elsewhere"])]));
        tracker.expire_poll();
        tracker.poll("r");
        assert!(tracker.listing(3, "r", "").is_none());
        assert_eq!(held(&tracker), (true, true));
    }

    #[test]
    fn an_old_listing_is_not_reused() {
        let (mut tracker, _) = tracker();
        let Some(old) = Instant::now().checked_sub(LISTING_MAX_AGE) else {
            return;
        };
        tracker.listings.get_mut(&1).unwrap().taken = old;
        assert_eq!(held(&tracker), (false, true));
    }

    #[test]
    fn drive_replies_become_changes() {
        let reply: ChangesReply = serde_json::from_str(
            r#"{"newStartPageToken": "9", "changes": [
                {"fileId": "a", "file": {"parents": ["p"]}},
                {"fileId": "gone"},
                {"fileId": "shared", "file": {}}
            ]}"#,
        )
        .unwrap();
        let changes: Vec<Change> = reply.changes.into_iter().map(Change::from).collect();
        assert_eq!(
            changes,
            [
                change("a", &["p"]),
                change("gone", &[]),
                change("shared", &[])
            ]
        );
        assert_eq!(reply.new_start_page_token.as_deref(), Some("9"));
    }

    #[test]
    fn refusals_are_told_from_other_errors() {
        let quota = r#"{"error": {"errors": [{"reason": "rateLimitExceeded"}]}}"#;
        assert_eq!(classify(403, quota), SourceError::RateLimited);
        assert_eq!(classify(429, ""), SourceError::RateLimited);
        assert_eq!(
            classify(403, "insufficientPermissions"),
            SourceError::Failed
        );
        assert_eq!(classify(400, "invalid pageToken"), SourceError::CursorLost);
        assert_eq!(classify(401, ""), SourceError::Failed);
        assert_eq!(classify(500, ""), SourceError::Failed);
    }

    #[test]
    fn only_a_plain_drive_with_a_live_token_is_polled() {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let config = |expiry: &str| {
            serde_json::json!({
                "type": "drive",
                "team_drive": "",
                "token": format!(r#"{{"access_token": "secret", "expiry": "{expiry}"}}"#),
            })
        };
        // 1_700_000_000 is 22:13:20 UTC.
        let live = config("2023-11-14T20:13:20.123456789-03:00");
        assert!(covered(&live));
        assert_eq!(access_token(&live, now).as_deref(), Some("secret"));
        assert_eq!(access_token(&config("2023-11-14T22:13:25Z"), now), None);
        let mut shared = live.clone();
        shared["team_drive"] = "id".into();
        assert!(!covered(&shared));
        let mut other = live;
        other["type"] = "dropbox".into();
        assert!(!covered(&other));
    }

    #[test]
    fn refusals_in_a_row_wait_longer_up_to_a_limit() {
        let mut limits = Limits::default();
        assert!(!limits.waiting("r"));
        let first = Duration::from_secs(5);
        let within = |wait: Duration, step: Duration| wait >= step && wait <= step.mul_f64(1.25);
        assert!(within(limits.refused("r", first).0, first));
        assert!(limits.waiting("r"));
        assert!(!limits.waiting("other"));
        assert!(within(limits.refused("r", first).0, first * 2));
        // A longer first wait applies even in the middle of a series.
        let minute = Duration::from_secs(60);
        assert!(within(limits.refused("r", minute).0, minute));
        for _ in 0..20 {
            limits.refused("r", first);
        }
        assert!(within(limits.refused("r", first).0, MAX_WAIT));
        // Trying now does not restart the series; an answer does.
        limits.try_now("r");
        assert!(!limits.waiting("r"));
        assert!(within(limits.refused("r", first).0, MAX_WAIT));
        limits.accepted("r");
        assert!(!limits.waiting("r"));
        assert!(within(limits.refused("r", first).0, first));
    }

    /// Reads a real Google Drive folder and its change log; writes nothing.
    /// `CELESTIAL_LIVE_CONFIG` is a copy of an rclone configuration.
    #[test]
    #[ignore = "needs a Google Drive account"]
    fn a_real_drive_listing_is_kept_while_nothing_changes() {
        let var = |name: &str| std::env::var(name).unwrap();
        let _guard = crate::sync::testing::rclone_guard();
        librclone::rpc(
            "config/setpath",
            serde_json::json!({ "path": var("CELESTIAL_LIVE_CONFIG") }).to_string(),
        )
        .unwrap();
        let (remote, path) = (var("CELESTIAL_LIVE_REMOTE"), var("CELESTIAL_LIVE_PATH"));
        let mut tracker = Tracker::default();
        let mut poll = || {
            for _ in 0..8 {
                tracker.expire_poll();
                match tracker.poll(&remote) {
                    Poll::RateLimited => std::thread::sleep(Duration::from_secs(2)),
                    answer => return answer,
                }
            }
            Poll::RateLimited
        };
        assert_eq!(poll(), Poll::Current);
        let stat = |path: &str| rclone::sync::stat(&remote, path).ok()??.id;
        let root = stat(&path);
        assert!(root.is_some());
        let options = rclone::ListOptions {
            hash_types: vec!["md5".into()],
            use_list_r: true,
        };
        let filter = rclone::RcloneListFilter::All;
        let items = rclone::sync::list_with(&remote, &path, true, filter, &options).unwrap();
        println!("{} items listed", items.len());
        tracker.keep(1, &remote, &path, root.as_deref(), Arc::new(items), stat);
        let calls = rclone::sync::RPC_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        let mut answers = Vec::new();
        for _ in 0..5 {
            tracker.expire_poll();
            answers.push(tracker.poll(&remote));
        }
        println!("{answers:?}");
        assert!(answers.contains(&Poll::Current));
        assert!(tracker.listing(1, &remote, &path).is_some());
        // Only the configuration was read through rclone, once per poll.
        let after = rclone::sync::RPC_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(after - calls, 5);
    }
}
