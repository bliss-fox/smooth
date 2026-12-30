//! A bounded inbox for public GitHub activity. Query the projects themselves
//! for stars. The feed of a user's watched repositories can miss these entirely.
use crate::date::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

mod push;
pub use push::Push;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Star,
    Open,
    Merged,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub repo_id: u64,
    pub key: String,
    pub repository: String,
    pub who: String,
    pub bot: bool,
    pub at: i64,
    pub kind: Kind,
    pub number: u64,
    pub title: String,
    pub unread: bool,
}

fn valid(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}
impl Event {
    pub fn url(&self, owner: &str) -> Option<String> {
        if !valid(owner) || !valid(&self.repository) {
            return None;
        }
        let target = if self.kind == Kind::Star { "stargazers".into() } else { format!("pull/{}", self.number) };
        Some(format!("https://github.com/{}/{}/{}", owner, self.repository, target))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Sample {
    count: u64,
    checked: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inbox {
    pub account: String,
    pub checked: i64,
    since: i64,
    /// What we last checked, keyed by stable repository ID.
    sampled: HashMap<u64, Sample>,
    pub events: Vec<Event>,
    pub pushes: Vec<Push>,
    pub pending: bool,
    pub limited: bool,
    pub star_error: bool,
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub stars: usize,
    pub open: usize,
    pub bots: usize,
    pub unread: usize,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Stars,
    Pulls,
    Bots,
    Pushes,
}
impl Filter {
    pub fn accepts(self, e: &Event) -> bool {
        match self {
            Self::All => true,
            Self::Stars => e.kind == Kind::Star,
            Self::Pulls => e.kind != Kind::Star && !e.bot,
            Self::Bots => e.kind != Kind::Star && e.bot,
            Self::Pushes => false,
        }
    }
}
fn timestamp(t: &str) -> Option<i64> {
    if t.len() != 20 || !t.is_ascii() || !t.ends_with('Z') || &t[10..11] != "T" || &t[13..14] != ":" || &t[16..17] != ":" {
        return None;
    }
    let hh = t.get(11..13)?.parse::<i64>().ok()?;
    let mm = t.get(14..16)?.parse::<i64>().ok()?;
    let ss = t.get(17..19)?.parse::<i64>().ok()?;
    if !(0..24).contains(&hh) || !(0..60).contains(&mm) || !(0..60).contains(&ss) {
        return None;
    }
    Some(Date::parse(t)?.at(hh * 60 + mm) + ss)
}
impl Inbox {
    /// A partial sample must not masquerade as a complete count.
    pub fn star_label(&self, count: usize) -> String {
        if self.checked == 0 {
            "–".into()
        } else if self.pending || self.limited {
            if count == 0 {
                "…".into()
            } else {
                format!("≥{count}")
            }
        } else {
            count.to_string()
        }
    }
    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for e in &self.events {
            c.unread += usize::from(e.unread);
            match e.kind {
                Kind::Star => c.stars += 1,
                Kind::Open if e.bot => c.bots += 1,
                Kind::Open => c.open += 1,
                _ => {}
            }
        }
        c
    }
    pub fn mark_read(&mut self, key: Option<&str>) {
        for e in &mut self.events {
            if key.is_none_or(|k| e.key == k) {
                e.unread = false;
            }
        }
        self.sort();
    }
    fn sort(&mut self) {
        self.events.sort_by(|a, b| b.unread.cmp(&a.unread).then(b.at.cmp(&a.at)).then(a.key.cmp(&b.key)));
    }

    /// A username change must also invalidate unread state and cached links.
    pub fn for_user(self, login: &str) -> Self {
        if self.account.eq_ignore_ascii_case(login) && login_ok(login) {
            self
        } else {
            Self::default()
        }
    }

    /// Reconcile on delivery, as the user may have read something during a refresh.
    /// The first successful snapshot is quiet, including stars fetched in a later batch.
    pub fn reconcile(&mut self, previous: &Self) -> usize {
        let same = self.account.eq_ignore_ascii_case(&previous.account) && previous.checked > 0;
        let by_key: HashMap<&str, bool> = previous.events.iter().map(|e| (e.key.as_str(), e.unread)).collect();
        let mut arrivals = 0;
        for event in &mut self.events {
            event.unread = same
                && by_key.get(event.key.as_str()).copied().unwrap_or_else(|| {
                    let new = event.at > previous.since;
                    arrivals += usize::from(new);
                    new
                });
        }
        self.sort();
        self.events.truncate(300);
        arrivals
    }
}
fn login_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 39 && !s.starts_with('-') && !s.ends_with('-') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
/// The caller supplies an unauthenticated GET. Only stargazer pages need
/// the media type that includes the time of each star.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Json,
    StarredAt,
}

/// GitHub's primary quota resets at a Unix time. Retry-After gives a
/// duration in seconds. A 403 can also be a permission error.
pub fn retry_at(now: i64, code: u32, remaining: Option<u32>, reset: Option<u32>, after: Option<u32>) -> Option<i64> {
    if !matches!(code, 403 | 429) || (code == 403 && remaining != Some(0) && after.is_none()) {
        return None;
    }
    let reset = reset.filter(|_| remaining == Some(0)).map(i64::from).filter(|&t| t > now);
    let retry = after.map(|s| now + i64::from(s.max(60)));
    // A request near the end of a second must not arrive early.
    Some(reset.max(retry).unwrap_or(now + 300) + 1)
}
struct Project {
    id: u64,
    name: String,
    stars: u64,
}
fn projects(login: &str, list: &Value) -> Option<Vec<Project>> {
    let mut all = Vec::new();
    let mut ids = HashSet::new();
    for repo in list.as_array()?.iter().take(100) {
        if repo["private"].as_bool()? || !repo["owner"]["login"].as_str()?.eq_ignore_ascii_case(login) {
            continue;
        }
        let name = repo["name"].as_str()?;
        let id = repo["id"].as_u64()?;
        if valid(name) && ids.insert(id) {
            all.push(Project { id, name: name.into(), stars: repo["stargazers_count"].as_u64()? });
        }
    }
    Some(all)
}
fn pulls(login: &str, data: &Value) -> Option<Vec<Event>> {
    if data["incomplete_results"].as_bool()? {
        return None;
    }
    let mut rows = Vec::new();
    for item in data["items"].as_array()?.iter().take(100) {
        let Some((owner, repo)) = item["repository_url"].as_str()?.strip_prefix("https://api.github.com/repos/")?.split_once('/') else { continue };
        let user = &item["user"];
        let Some(who) = user["login"].as_str() else { continue };
        if who.eq_ignore_ascii_case(login) || !owner.eq_ignore_ascii_case(login) || !valid(repo) || !item["pull_request"].is_object() {
            continue;
        }
        let kind = match item["state"].as_str()? {
            "open" => Kind::Open,
            "closed" if item["pull_request"]["merged_at"].is_string() => Kind::Merged,
            "closed" => Kind::Closed,
            _ => continue,
        };
        let id = item["id"].as_u64()?;
        rows.push(Event {
            key: format!("pr:{id}"),
            repo_id: 0,
            repository: repo.into(),
            who: who.into(),
            bot: user["type"] == "Bot" || who.ends_with("[bot]"),
            at: timestamp(item["created_at"].as_str()?)?,
            number: item["number"].as_u64()?,
            title: item["title"].as_str()?.chars().filter(|c| !c.is_control()).take(160).collect(),
            kind,
            unread: false,
        });
    }
    Some(rows)
}
fn stars(login: &str, project: &Project, data: &Value) -> Option<Vec<Event>> {
    let mut rows = Vec::new();
    let page = data.as_array()?;
    // A count and a page can race. Leave the old sample intact until they agree.
    if project.stars == 0 || page.len() as u64 != (project.stars - 1) % 100 + 1 {
        return None;
    }
    for entry in page {
        let user = &entry["user"];
        let who = user["login"].as_str()?;
        if who.eq_ignore_ascii_case(login) {
            continue;
        }
        let at = timestamp(entry["starred_at"].as_str()?)?;
        let id = user["id"].as_u64()?;
        rows.push(Event {
            key: format!("star:{}:{id}:{at}", project.id),
            repo_id: project.id,
            repository: project.name.clone(),
            who: who.into(),
            bot: user["type"] == "Bot",
            at,
            kind: Kind::Star,
            number: 0,
            title: String::new(),
            unread: false,
        });
    }
    Some(rows)
}
/// One page per feed and a bounded number of stargazer pages. On a
/// shared connection even these calls may fail. Keep the previous inbox on
/// error. Large accounts are a recent sample, never an all-time total.
pub fn refresh(login: &str, old: &Inbox, now: i64, mut get: impl FnMut(&str, Format) -> Option<String>) -> Option<Inbox> {
    if !login_ok(login) {
        return None;
    }
    let mut read = |path: &str, format| serde_json::from_str::<Value>(&get(path, format)?).ok();
    let mut repos = projects(login, &read(&format!("users/{login}/repos?type=owner&sort=updated&per_page=100"), Format::Json)?)?;
    let events = pulls(login, &read(&format!("search/issues?q=is%3Apr+is%3Apublic+user%3A{login}+-author%3A{login}&sort=created&order=desc&per_page=100"), Format::Json)?)?;
    let pushes = push::rows(login, &read(&format!("users/{login}/events/public?per_page=100"), Format::Json)?)?;
    let same = old.account.eq_ignore_ascii_case(login) && old.checked > 0;
    let mut inbox = Inbox { account: login.into(), checked: now, since: if same { old.since } else { now }, events, pushes, ..Default::default() };
    // Look first at changed totals, then previously unseen projects, then the
    // oldest sample. Revisit unchanged counts to catch a star replacing another.
    let sample = |r: &Project| same.then(|| old.sampled.get(&r.id)).flatten();
    repos.sort_by_key(|r| match sample(r) {
        Some(s) if s.count != r.stars => (0, s.checked),
        None => (1, 0),
        Some(s) => (2, s.checked),
    });
    inbox.limited = repos.len() == 100 || repos.iter().any(|r| r.stars > 100);
    // Give small accounts a useful first snapshot. Subsequent polls spend
    // at most two additional requests on changed or missing star pages.
    let mut budget = if same { 2 } else { 8 };
    for r in repos {
        if r.stars == 0 {
            inbox.sampled.insert(r.id, Sample { count: 0, checked: now });
            continue;
        }
        let previous = sample(&r);
        let stale = previous.is_none_or(|s| s.count != r.stars || now.saturating_sub(s.checked) >= 3600);
        if stale && budget > 0 {
            budget -= 1;
            let page = r.stars.div_ceil(100);
            let path = format!("repos/{login}/{}/stargazers?per_page=100&page={page}", r.name);
            if let Some(rows) = read(&path, Format::StarredAt).and_then(|data| stars(login, &r, &data)) {
                inbox.events.extend(rows);
                inbox.sampled.insert(r.id, Sample { count: r.stars, checked: now });
                continue;
            }
            inbox.star_error = true;
        }
        inbox.pending |= stale;
        if let Some(s) = previous {
            inbox.sampled.insert(r.id, s.clone());
            for event in old.events.iter().filter(|e| e.kind == Kind::Star && e.repo_id == r.id) {
                inbox.events.push(Event { repository: r.name.clone(), ..event.clone() });
            }
        }
    }
    let mut seen = HashSet::new();
    inbox.events.retain(|e| seen.insert(e.key.clone()));
    inbox.limited |= inbox.events.len() > 300;
    inbox.events.sort_by_key(|e| std::cmp::Reverse(e.at));
    inbox.events.truncate(300);
    Some(inbox)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wait_for_the_later_of_the_two_github_limits() {
        let now = 1000;
        assert_eq!(retry_at(now, 403, Some(0), Some(1800), None), Some(1801));
        assert_eq!(retry_at(now, 403, Some(0), Some(1800), Some(950)), Some(1951));
        assert_eq!(retry_at(now, 429, Some(36), Some(8000), Some(90)), Some(1091));
        assert_eq!(retry_at(now, 429, None, None, None), Some(1301));
        assert_eq!(retry_at(now, 403, Some(56), Some(1800), None), None);
        assert_eq!(retry_at(now, 200, Some(0), Some(1800), None), None);
    }

    fn repo(id: u64, stars: u64) -> Value {
        json!({"id":id,"owner":{"login":"Ada"},"name":format!("repo-{id}"),"private":false,"stargazers_count":stars})
    }
    fn pull(id: u64, user: &str) -> Value {
        json!({"id":id,"repository_url":"https://api.github.com/repos/Ada/repo-2","number":id,"created_at":"2025-01-01T00:01:00Z",
            "user":{"login":user,"type":"User"},"pull_request":{"merged_at":null},"state":"open","title":"Review this"})
    }
    fn star(user: &str, id: u64) -> Value {
        json!({"user":{"id":id,"login":user,"type":"User"},"starred_at":"2025-01-01T00:00:10Z"})
    }
    fn snapshot(old: &Inbox, now: i64, repos: Value, pulls: Value, stars: Value) -> Inbox {
        refresh("ada", old, now, |path, format| {
            let data = if path.starts_with("users/ada/repos?") {
                &repos
            } else if path.starts_with("search/issues?") {
                assert!(path.contains("is%3Apublic"));
                &json!({"incomplete_results":false,"items":pulls})
            } else if path.starts_with("users/ada/events/public?") {
                &json!([])
            } else {
                assert_eq!(format, Format::StarredAt);
                assert!(path.starts_with("repos/ada/repo-"));
                &stars
            };
            Some(data.to_string())
        })
        .unwrap()
    }
    #[test]
    fn first_snapshot_is_quiet_and_ignores_own_activity() {
        let old = Inbox::default();
        let mut other = repo(10, 12);
        other["owner"]["login"] = json!("other");
        let mut private = repo(11, 12);
        private["private"] = json!(true);
        let mut merged = pull(7, "Lin");
        merged["state"] = json!("closed");
        merged["pull_request"]["merged_at"] = json!("2025-01-02T00:00:00Z");
        let mut data =
            snapshot(&old, 10, json!([repo(2, 2), other, private]), json!([pull(1, "ADA"), pull(2, "Max"), pull(2, "Max"), pull(3, "kit[bot]"), merged]), json!([star("Ada", 1), star("Kim", 2)]));
        assert_eq!(data.reconcile(&old), 0);
        assert_eq!(data.counts(), Counts { stars: 1, open: 1, bots: 1, unread: 0 });
        assert_eq!(data.events.len(), 4);
        assert!(data.events.iter().any(|e| e.kind == Kind::Merged));
        assert_eq!(data.events.iter().filter(|e| Filter::Bots.accepts(e)).count(), 1);
        assert_eq!(data.events.iter().filter(|e| Filter::Pulls.accepts(e)).count(), 2);
        assert_eq!(data.sampled.len(), 1);
        assert_eq!(data.clone().for_user("elsewhere"), Inbox::default());
        let json = serde_json::to_string(&data).unwrap();
        assert_eq!(serde_json::from_str::<Inbox>(&json).unwrap().for_user("ADA"), data);
    }
    #[test]
    fn new_stars_and_prs_are_reported_once_and_a_read_during_refresh_wins() {
        let now = Date::new(2025, 1, 1).at(0);
        let mut start = snapshot(&Inbox::default(), now, json!([repo(1, 0)]), json!([]), json!([]));
        start.reconcile(&Inbox::default());
        let mut next = snapshot(&start, now + 300, json!([repo(1, 1)]), json!([pull(2, "Jo")]), json!([star("Kim", 3)]));
        assert_eq!(next.reconcile(&start), 2);
        assert_eq!(next.counts().unread, 2);
        let mut arriving = snapshot(&next, now + 600, json!([repo(1, 1)]), json!([pull(2, "Jo")]), Value::Null);
        next.mark_read(Some("pr:2"));
        assert_eq!(arriving.reconcile(&next), 0);
        assert_eq!(arriving.counts().unread, 1);
        arriving.mark_read(None);
        assert_eq!(arriving.counts().unread, 0);
        let gone = snapshot(&arriving, now + 900, json!([repo(1, 0)]), json!([]), json!([]));
        assert_eq!(gone.counts().stars, 0);
    }
    #[test]
    fn checks_stars_in_batches_without_inventing_events_from_totals() {
        let now = Date::new(2025, 1, 2).at(0);
        let all = Value::Array((1..=10).map(|id| repo(id, 1)).collect());
        let mut start = snapshot(&Inbox::default(), now, all.clone(), json!([]), json!([star("Sky", 7)]));
        assert!(start.pending);
        assert_eq!(start.counts().stars, 8);
        assert_eq!(start.star_label(8), "≥8");
        assert_eq!(start.star_label(0), "…");
        start.reconcile(&Inbox::default());
        let mut complete = snapshot(&start, now + 300, all, json!([]), json!([star("Sky", 7)]));
        assert!(!complete.pending);
        assert_eq!(complete.reconcile(&start), 0);
        assert_eq!(complete.counts().stars, 10);
        assert_eq!(complete.star_label(10), "10");
        let bad = snapshot(&complete, now + 600, json!([repo(2, 3)]), json!([]), json!([]));
        assert!(bad.pending);
        assert!(bad.star_error);
        assert_eq!(bad.counts().stars, 1);
        assert_eq!(bad.sampled[&2].count, 1);
    }
    #[test]
    fn invalid_or_incomplete_responses_never_become_a_baseline() {
        let old = Inbox::default();
        for account in ["", "?login", "../x", "name/other", " a", "-name"] {
            assert!(refresh(account, &old, 10, |_, _| panic!("unexpected request")).is_none());
        }
        assert!(refresh("ada", &old, 10, |_, _| None).is_none());
        assert!(refresh("ada", &old, 10, |_, _| Some("not JSON".into())).is_none());
        assert!(refresh("ada", &old, 10, |path, _| Some(if path.starts_with("search/") { r#"{"incomplete_results":true,"items":[]}"# } else { "[]" }.into())).is_none());
        assert!(timestamp("2025-01-01T12x00x00Z").is_none());
    }
    #[test]
    fn public_pushes_are_separate_from_notifications_and_links_are_built_locally() {
        let push = json!({"type":"PushEvent","public":true,"id":"16","actor":{"login":"Ada"},"repo":{"name":"team/notes"},
            "created_at":"2025-01-01T12:34:56Z","payload":{"ref":"refs/heads/fix/line","head":"a".repeat(40),"before":"b".repeat(40)}});
        let mut private = push.clone();
        private["id"] = json!("17");
        private["public"] = json!(false);
        let mut other = push.clone();
        other["id"] = json!("18");
        other["actor"]["login"] = json!("other");
        let mut invalid = push.clone();
        invalid["id"] = json!("19");
        invalid["repo"]["name"] = json!("team/../x");
        let rows = push::rows("ada", &json!([private, other, invalid, push, push])).unwrap();
        assert_eq!(rows.len(), 1);
        let mut p = rows[0].clone();
        assert_eq!(p.branch(), "fix/line");
        assert_eq!(p.short(), "aaaaaaa");
        assert!(p.url().unwrap().starts_with("https://github.com/team/notes/compare/"));
        p.before = "0".repeat(40);
        assert!(p.url().unwrap().contains("/commit/"));
        p.head = "a?b".into();
        assert!(p.url().is_none());
    }
}
