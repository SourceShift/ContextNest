//! Policy for the read-only connector: who may read, which projects, how often,
//! and the record of what was read. The HTTP side is `crate::api::connector`.
//!
//! The settings file is read again on every request, so removing a credential
//! or a project takes effect immediately, without a restart. A missing or
//! invalid file denies everyone.

use chrono::{DateTime, Utc};
use serde::{de, Deserialize, Deserializer};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Marks connector tokens, so secret scanners can find them and no other
/// ContextNest credential can be mistaken for one.
pub const TOKEN_PREFIX: &str = "cnr_";
/// The prefix plus 32 random bytes in unpadded base64url.
const TOKEN_LEN: usize = TOKEN_PREFIX.len() + 43;
/// Grants every project, including folders no project names.
const ALL_PROJECTS: &str = "*";
/// Reported for a folder no project names. Only visible with `ALL_PROJECTS`.
const UNNAMED_PROJECT: &str = "other";

const AUDIT_MAX_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Loopback only: the public side is a tunnel on the same machine.
    pub listen: SocketAddr,
    /// The only `Host` the connector answers to.
    pub public_host: String,
    pub audit_log: PathBuf,
    /// Project name to the folders that belong to it. A folder covers itself
    /// and everything below it; a trailing `*` matches any continuation.
    #[serde(deserialize_with = "projects_without_repeats")]
    pub projects: BTreeMap<String, Vec<String>>,
    pub credentials: Vec<Credential>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub id: String,
    /// SHA-256 of the token in lowercase hex. The token itself is never stored.
    pub token_sha256: String,
    pub projects: Vec<String>,
    pub expires_at: DateTime<Utc>,
    #[serde(default = "default_requests_per_minute")]
    pub requests_per_minute: u32,
    /// Searches are the only requests that can cost money.
    #[serde(default = "default_searches_per_day")]
    pub searches_per_day: u32,
}

fn default_requests_per_minute() -> u32 {
    30
}

fn default_searches_per_day() -> u32 {
    500
}

/// JSON lets a key repeat and the last one win. Here that would silently drop
/// the folders of the first, and with them a project kept private.
fn projects_without_repeats<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Vec<String>>, D::Error> {
    struct Projects;
    impl<'de> de::Visitor<'de> for Projects {
        type Value = BTreeMap<String, Vec<String>>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of project names to folders")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut projects = BTreeMap::new();
            while let Some((name, folders)) = map.next_entry::<String, Vec<String>>()? {
                if projects.contains_key(&name) {
                    return Err(de::Error::custom(format!("project {name:?} appears twice")));
                }
                projects.insert(name, folders);
            }
            Ok(projects)
        }
    }
    deserializer.deserialize_map(Projects)
}

/// Settings that passed validation.
#[derive(Debug, Clone)]
pub struct Policy {
    pub settings: Settings,
    rules: Arc<Vec<FolderRule>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    Unauthorized,
    Expired,
}

impl Policy {
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("cannot read settings: {e}"))?;
        // serde_json reports a line and column, never the surrounding values.
        let settings =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid settings: {e}"))?;
        Self::new(settings)
    }

    pub fn new(settings: Settings) -> Result<Self, String> {
        if !settings.listen.ip().is_loopback() {
            return Err("listen must be a loopback address".into());
        }
        let host = &settings.public_host;
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            return Err("public_host must be a lowercase host name without a port".into());
        }

        let mut rules: Vec<FolderRule> = Vec::new();
        for (project, folders) in &settings.projects {
            if !valid_name(project) || project == UNNAMED_PROJECT {
                return Err(format!("invalid project name {project:?}"));
            }
            if folders.is_empty() {
                return Err(format!("project {project:?} has no folders"));
            }
            for folder in folders {
                let rule = FolderRule::parse(project, folder)?;
                if rules
                    .iter()
                    .any(|r| r.prefix == rule.prefix && r.wildcard == rule.wildcard)
                {
                    return Err(format!("folder {folder:?} is listed twice"));
                }
                rules.push(rule);
            }
        }
        // Most specific first, so the first match decides.
        rules.sort_by_key(|r| std::cmp::Reverse((r.prefix.len(), !r.wildcard)));

        let mut ids = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for credential in &settings.credentials {
            let id = &credential.id;
            if !valid_name(id) || !ids.insert(id) {
                return Err(format!("invalid or repeated credential id {id:?}"));
            }
            let hash = &credential.token_sha256;
            let is_hash = hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !is_hash || !hashes.insert(hash) {
                return Err(format!(
                    "credential {id:?} needs its own lowercase SHA-256 token hash"
                ));
            }
            let all = credential.projects.iter().any(|p| p == ALL_PROJECTS);
            if credential.projects.is_empty() || (all && credential.projects.len() > 1) {
                return Err(format!(
                    "credential {id:?} must list its projects, or only \"*\""
                ));
            }
            if let Some(unknown) = credential
                .projects
                .iter()
                .find(|p| *p != ALL_PROJECTS && !settings.projects.contains_key(*p))
            {
                return Err(format!(
                    "credential {id:?} names unknown project {unknown:?}"
                ));
            }
        }
        Ok(Self {
            settings,
            rules: Arc::new(rules),
        })
    }

    pub fn authenticate(&self, token: &str, now: DateTime<Utc>) -> Result<&Credential, Denied> {
        if token.len() != TOKEN_LEN || !token.starts_with(TOKEN_PREFIX) {
            return Err(Denied::Unauthorized);
        }
        let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
        let hash = hex::encode(digest.as_ref());
        // An ordinary comparison is enough: how far a hash matches tells a
        // caller nothing about the 256 random bits behind it.
        let credential = self
            .settings
            .credentials
            .iter()
            .find(|c| c.token_sha256 == hash)
            .ok_or(Denied::Unauthorized)?;
        if credential.expires_at <= now {
            return Err(Denied::Expired);
        }
        Ok(credential)
    }

    pub fn scope(&self, credential: &Credential) -> Scope {
        let all = credential.projects.iter().any(|p| p == ALL_PROJECTS);
        Scope {
            rules: self.rules.clone(),
            granted: (!all).then(|| credential.projects.iter().cloned().collect()),
        }
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

#[derive(Debug, PartialEq, Eq)]
struct FolderRule {
    prefix: String,
    wildcard: bool,
    project: String,
}

impl FolderRule {
    fn parse(project: &str, folder: &str) -> Result<Self, String> {
        let (prefix, wildcard) = match folder.strip_suffix('*') {
            Some(prefix) => (prefix, true),
            None => (folder.trim_end_matches('/'), false),
        };
        // Three levels is a guard against typing `/Users/me` and granting
        // everything on the machine.
        let levels = prefix.split('/').filter(|c| !c.is_empty()).count();
        if !is_plain_path(prefix) || prefix.contains("//") || prefix.contains('*') || levels < 3 {
            return Err(format!(
                "folder {folder:?} must be an absolute path at least three levels deep, \
                 with `*` only at the end"
            ));
        }
        Ok(Self {
            prefix: prefix.to_string(),
            wildcard,
            project: project.to_string(),
        })
    }

    fn matches(&self, folder: &str) -> bool {
        folder.strip_prefix(&self.prefix).is_some_and(|rest| {
            // Without the separator check, `/a/b/app` would cover `/a/b/app-secret`.
            self.wildcard || rest.is_empty() || rest.starts_with('/')
        })
    }
}

/// Absolute, and without `.` or `..` that would make a prefix match misleading.
fn is_plain_path(path: &str) -> bool {
    path.starts_with('/') && !path.split('/').any(|c| c == "." || c == "..")
}

/// What one credential may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    rules: Arc<Vec<FolderRule>>,
    /// `None` grants everything.
    granted: Option<BTreeSet<String>>,
}

impl Scope {
    /// The project that `folder` belongs to, if this scope may see it.
    ///
    /// The most specific rule of *any* project decides, and only then is the
    /// grant checked. So a broad folder of a granted project does not expose a
    /// deeper folder that belongs to a project that was not granted.
    pub fn project_of(&self, folder: Option<&str>) -> Option<&str> {
        let named = folder.filter(|f| is_plain_path(f)).and_then(|f| {
            self.rules
                .iter()
                .find(|r| r.matches(f))
                .map(|r| r.project.as_str())
        });
        match &self.granted {
            None => Some(named.unwrap_or(UNNAMED_PROJECT)),
            Some(granted) => named.filter(|p| granted.contains(*p)),
        }
    }

    /// This scope reduced to one project, or `None` if it does not include it.
    pub fn only(&self, project: &str) -> Option<Self> {
        let known = self.rules.iter().any(|r| r.project == project);
        let granted = self.granted.as_ref().map_or(true, |g| g.contains(project));
        (known && granted).then(|| Self {
            rules: self.rules.clone(),
            granted: Some(BTreeSet::from([project.to_string()])),
        })
    }

    pub fn projects(&self) -> Vec<String> {
        match &self.granted {
            Some(granted) => granted.iter().cloned().collect(),
            None => vec![ALL_PROJECTS.to_string()],
        }
    }
}

/// Request counters per credential. Kept in memory: a restart resets them.
#[derive(Debug, Default)]
pub struct Limits(Mutex<HashMap<(String, Window), (i64, u32)>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Window {
    Minute,
    Day,
}

impl Window {
    fn seconds(self) -> i64 {
        match self {
            Window::Minute => 60,
            Window::Day => 86_400,
        }
    }
}

impl Limits {
    /// Count one use, or return the seconds until the window resets.
    pub fn take(
        &self,
        key: &str,
        window: Window,
        limit: u32,
        now: DateTime<Utc>,
    ) -> Result<(), u64> {
        let length = window.seconds();
        let current = now.timestamp().div_euclid(length);
        let mut counters = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let counter = counters
            .entry((key.to_string(), window))
            .or_insert((current, 0));
        if counter.0 != current {
            *counter = (current, 0);
        }
        if counter.1 >= limit {
            return Err((length - now.timestamp().rem_euclid(length)) as u64);
        }
        counter.1 += 1;
        Ok(())
    }
}

/// Append-only JSON lines, readable by the server's user only. A full file is
/// moved to `<path>.1`, and so on up to `keep`.
#[derive(Debug, Default)]
pub struct AuditLog(Mutex<()>);

impl AuditLog {
    pub fn append(&self, path: &Path, entry: &serde_json::Value, keep: u32) -> std::io::Result<()> {
        let _guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if std::fs::metadata(path).is_ok_and(|m| m.len() >= AUDIT_MAX_BYTES) {
            let older = |n: u32| {
                let mut name = path.as_os_str().to_owned();
                name.push(format!(".{n}"));
                PathBuf::from(name)
            };
            for n in (1..keep).rev() {
                if older(n).exists() {
                    std::fs::rename(older(n), older(n + 1))?;
                }
            }
            std::fs::rename(path, older(1))?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        options.open(path)?.write_all(&line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HASH: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    fn settings(projects: serde_json::Value, granted: serde_json::Value) -> serde_json::Value {
        json!({
            "listen": "127.0.0.1:0",
            "public_host": "cn.example.test",
            "audit_log": "/tmp/audit.jsonl",
            "projects": projects,
            "credentials": [{
                "id": "muse", "token_sha256": HASH, "projects": granted,
                "expires_at": "2099-01-01T00:00:00Z",
            }],
        })
    }

    fn policy(value: serde_json::Value) -> Result<Policy, String> {
        Policy::new(serde_json::from_value(value).map_err(|e| e.to_string())?)
    }

    fn scope(projects: serde_json::Value, granted: serde_json::Value) -> Scope {
        let policy = policy(settings(projects, granted)).unwrap();
        policy.scope(&policy.settings.credentials[0])
    }

    #[test]
    fn a_folder_covers_itself_and_below_but_not_its_siblings() {
        let scope = scope(json!({"app": ["/v/dev/app"]}), json!(["app"]));
        for inside in ["/v/dev/app", "/v/dev/app/", "/v/dev/app/src"] {
            assert_eq!(scope.project_of(Some(inside)), Some("app"), "{inside}");
        }
        for outside in [
            "/v/dev/app-secret",
            "/v/dev",
            "/v/dev/app/../secret",
            "/other/v/dev/app",
            "v/dev/app",
            "",
        ] {
            assert_eq!(scope.project_of(Some(outside)), None, "{outside}");
        }
        assert_eq!(scope.project_of(None), None);
    }

    #[test]
    fn the_most_specific_project_owns_a_shared_folder() {
        let projects = json!({
            "app": ["/v/dev/app", "/v/dev/worktrees/*"],
            "private": ["/v/dev/worktrees/tax-*"],
        });
        let app = scope(projects.clone(), json!(["app"]));
        assert_eq!(app.project_of(Some("/v/dev/worktrees/x")), Some("app"));
        assert_eq!(app.project_of(Some("/v/dev/worktrees/tax-2026")), None);
        let private = scope(projects, json!(["private"]));
        assert_eq!(private.project_of(Some("/v/dev/worktrees/x")), None);
    }

    #[test]
    fn everything_needs_an_explicit_star() {
        let all = scope(json!({"app": ["/v/dev/app"]}), json!(["*"]));
        assert_eq!(all.project_of(Some("/v/dev/app")), Some("app"));
        assert_eq!(all.project_of(Some("/elsewhere")), Some("other"));
        assert_eq!(all.project_of(None), Some("other"));
        assert!(all.only("app").unwrap().project_of(None).is_none());
        assert!(all.only("nope").is_none());
    }

    #[test]
    fn a_scope_cannot_be_narrowed_to_a_project_it_lacks() {
        let projects = json!({"app": ["/v/dev/app"], "private": ["/v/dev/tax"]});
        assert!(scope(projects, json!(["app"])).only("private").is_none());
    }

    #[test]
    fn unsafe_settings_are_rejected() {
        let ok = || settings(json!({"app": ["/v/dev/app"]}), json!(["app"]));
        assert!(policy(ok()).is_ok());
        type Change = fn(&mut serde_json::Value);
        let changes: [(&str, Change); 14] = [
            ("public listen", |s| s["listen"] = json!("0.0.0.0:1")),
            ("host with port", |s| s["public_host"] = json!("a.test:1")),
            ("root folder", |s| s["projects"]["app"] = json!(["/"])),
            ("root star", |s| s["projects"]["app"] = json!(["/*"])),
            ("home folder", |s| {
                s["projects"]["app"] = json!(["/Users/me"])
            }),
            ("relative", |s| s["projects"]["app"] = json!(["v/dev/app"])),
            ("dots", |s| s["projects"]["app"] = json!(["/v/dev/../app"])),
            ("inner star", |s| {
                s["projects"]["app"] = json!(["/v/*/app/x"])
            }),
            ("shared folder", |s| {
                s["projects"]["b"] = json!(["/v/dev/app/"]);
            }),
            ("unknown project", |s| {
                s["credentials"][0]["projects"] = json!(["b"]);
            }),
            ("no projects", |s| {
                s["credentials"][0]["projects"] = json!([]);
            }),
            ("star and more", |s| {
                s["credentials"][0]["projects"] = json!(["*", "app"]);
            }),
            ("token, not hash", |s| {
                s["credentials"][0]["token_sha256"] = json!("cnr_x");
            }),
            ("misspelled field", |s| {
                s["credentials"][0]["expires"] = json!("2027-01-01T00:00:00Z");
            }),
        ];
        for (name, change) in changes {
            let mut value = ok();
            change(&mut value);
            assert!(policy(value).is_err(), "{name} was accepted");
        }
    }

    #[test]
    fn a_repeated_project_is_an_error_not_a_lost_rule() {
        let text = settings(
            json!({"dev": ["/v/dev/work"], "private": []}),
            json!(["dev"]),
        )
        .to_string()
        .replace(
            r#""private":[]"#,
            r#""private":["/v/dev/work/tax"],"private":["/v/dev/work/medical"]"#,
        );
        let error = serde_json::from_str::<Settings>(&text).unwrap_err();
        assert!(error.to_string().contains("appears twice"), "{error}");
    }

    #[test]
    fn limits_reset_with_the_window() {
        let limits = Limits::default();
        let at = |s: i64| DateTime::from_timestamp(s, 0).unwrap();
        assert!(limits.take("a", Window::Minute, 2, at(0)).is_ok());
        assert!(limits.take("a", Window::Minute, 2, at(10)).is_ok());
        assert_eq!(limits.take("a", Window::Minute, 2, at(20)), Err(40));
        assert!(limits.take("b", Window::Minute, 2, at(20)).is_ok());
        assert!(limits.take("a", Window::Day, 1, at(20)).is_ok());
        assert!(limits.take("a", Window::Minute, 2, at(60)).is_ok());
    }

    #[test]
    fn the_audit_log_rotates_and_stays_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let fill = || {
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(AUDIT_MAX_BYTES).unwrap();
        };
        let log = AuditLog::default();
        for _ in 0..3 {
            fill();
            log.append(&path, &json!({"n": 1}), 2).unwrap();
        }
        log.append(&path, &json!({"n": 2}), 2).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\"n\":1}\n{\"n\":2}\n");
        for (n, kept) in [(1, true), (2, true), (3, false)] {
            let old = dir.path().join(format!("audit.jsonl.{n}"));
            assert_eq!(old.exists(), kept, "{n}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
