//! Read-only connector: a separate listener that lets one outside agent read
//! the memories of the projects it was granted, and nothing else.
//!
//! It is not part of the main router. A tunnel published on this listener can
//! only reach the `GET` routes below, whatever happens to its configuration.
//!
//! Two rules keep the scope tight:
//! - Record contents leave only through [`Connector::hydrate`], which checks
//!   the live folder and the live soft-delete state of every record.
//! - Every reply to a credential leaves through [`answer`], which writes the
//!   audit entry first and withholds the reply if that fails.
//!
//! Cost contract: only `/sessions/find` and `/search` use the embedding
//! provider, for at most one call per request.
//!
//! Setup and the client contract are in `docs/connector.md`.

use crate::api::coord_topics::topic_window_secs;
use crate::ingest::claude_code::redactor::Redactor;
use crate::services::connector::{AuditLog, Denied, Limits, Policy, Scope, Window};
use crate::services::ContextNestServices;
use axum::{
    extract::{rejection::PathRejection, Path as UrlPath, Query, Request, State},
    http::{header, HeaderValue, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use chrono::{DateTime, SecondsFormat, Utc};
use futures::FutureExt;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// How often to try again while the settings do not allow a start.
const START_RETRY: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const EMBEDDING_TIMEOUT: Duration = Duration::from_secs(10);
/// Few slots, so the connector cannot crowd out the agents on the main API.
const CONCURRENT_REQUESTS: usize = 4;
/// How old the candidate index may be. It only decides which records are
/// considered; what is returned is always checked live.
const INDEX_MAX_AGE: Duration = Duration::from_secs(60);
/// Records looked at before the scan lets go of the store. Every agent that
/// saves a memory meanwhile waits for it.
const RECORDS_PER_LOCK: usize = 5_000;
/// Rejected requests written to the audit log per minute. The rest are counted.
const AUDITED_REJECTIONS_PER_MINUTE: u32 = 60;
/// Old files kept of each log, `AUDIT_MAX_BYTES` each.
const KEEP_AUDIT: u32 = 10;
const KEEP_REJECTED: u32 = 1;
/// Counters of the connector itself. Neither can be a credential id.
const REJECTIONS: &str = "#rejections";
const SETTINGS_ERRORS: &str = "#settings-errors";

/// The embedding service shortens longer texts, which would search for
/// something other than what was asked.
const QUERY_MAX_CHARS: usize = 512;
const DETAIL_TEXT_CHARS: usize = 20_000;
const PREVIEW_TEXT_CHARS: usize = 1_000;
/// How far past the part that is shown a text is searched for credentials. One
/// that starts in the shown part and is longer than this could be missed.
const REDACTION_MARGIN: usize = 4_096;
/// Kinds that say what a session was about.
const GOAL_KINDS: [&str; 2] = ["goal_phase", "session_title"];
/// Kinds that never leave. This one is a session's first three prompts word for
/// word, which is where a pasted secret is most likely.
const WITHHELD_KINDS: [&str; 1] = ["initial_prompt_window"];
/// Metadata that may leave. Anything not listed stays inside.
const PUBLIC_METADATA: [&str; 17] = [
    "decision",
    "defs",
    "files",
    "how_to_test",
    "layer",
    "phase",
    "progress",
    "provenance",
    "reason",
    "refs",
    "status",
    "task_status",
    "topics",
    "urgency",
    "why",
    "work_unit_id",
    "work_unit_title",
];

/// On top of the ingest defaults. These run on text that is about to leave the
/// machine, so they prefer hiding too much over missing a credential.
const EXTRA_REDACTIONS: [(&str, &str); 19] = [
    (
        "private_key",
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----|\z)",
    ),
    (
        "contextnest_token",
        r"\b(?:cnr_[A-Za-z0-9_-]{20,}|cn1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)",
    ),
    // `{"` in base64: a JWT, or a Cloudflare tunnel token, which has no dots.
    ("encoded_token", r"\beyJ[A-Za-z0-9_+/=.-]{16,}"),
    (
        "api_key",
        r"\b(?:gh[opusr]_|github_pat_|AIza|xox[a-z]-|xapp-|(?:sk|rk|pk|whsec)[-_]|hf_|r8_|npm_|glpat-)[A-Za-z0-9_-]{16,}",
    ),
    ("aws_access_key", r"\bASIA[0-9A-Z]{16}\b"),
    (
        "google_oauth",
        r"\b(?:ya29\.|GOCSPX-|1//0)[A-Za-z0-9_-]{10,}",
    ),
    ("telegram_token", r"\b\d{8,10}:[A-Za-z0-9_-]{30,}"),
    (
        "webhook",
        r#"(?i)\bhttps://(?:hooks\.slack\.com|(?:[a-z]+\.)?discord(?:app)?\.com/api/webhooks)/[^\s"']+"#,
    ),
    ("age_key", r"\bAGE-SECRET-KEY-[A-Z0-9]{20,}"),
    ("bearer", r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{16,}"),
    ("basic_auth", r"(?i)\bbasic\s+[A-Za-z0-9+/]{16,}={0,2}"),
    (
        "authorization",
        r#"(?i)\b(?:proxy-)?authorization\\*["']?\s*[:=]\s*\\*["']?[^\r\n"']{8,}"#,
    ),
    ("cookie", r"(?i)\b(?:set-)?cookie:\s*[^\r\n]{8,}"),
    // Up to the last `@`, because a password may contain one.
    (
        "url_password",
        r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s/:@"']*:[^\s"']*@"#,
    ),
    // `"password": "…"`, also inside a quoted JSON string, or `password=…`. The
    // value is anything up to the closing quote or the next space.
    (
        "assigned_secret",
        r#"(?i)[a-z0-9_-]*(?:api[_-]?key|private[_-]?key|secret|token|passwd|password|passphrase|credential)[a-z0-9_-]*\\*["']?\s*[:=]\s*(?:\\*"[^"\n]{4,}|\\*'[^'\n]{4,}|[^\s"']{8,})"#,
    ),
    // A password can be short, and in a sentence it follows "is", not a colon.
    // In German too: Passwort, Passwörter, Kennwort.
    (
        "password",
        r#"(?i)[\w-]*(?:passw(?:or[dt]|ört)|passwd|passcode|passphrase|kennw(?:ort|ört))[\w-]*\\*["']?\s*(?:[:=]|\b(?:is|was|ist|war|lautet)\b:?)\s*\\*["']?[^\s"']{4,}"#,
    ),
    // An environment variable is a strong enough sign for a short value.
    (
        "assigned_secret",
        r#"\b[A-Z][A-Z0-9_]*(?:PASSWOR[DT]|PASSWD|PASSCODE|PASSPHRASE|KENNWORT|SECRET|TOKEN|API_?KEY)(?:_[A-Z0-9_]*)?=\\*["']?[^\s"']{3,}"#,
    ),
    (
        "secret_argument",
        r#"(?i)--?[a-z-]*(?:token|passwor[dt]|passwd|passcode|passphrase|kennwort|secret|api-?key)[\s=]+\\*["']?[^\s"']{4,}"#,
    ),
    (
        "user_password",
        r#"(?:^|\s)(?:-u|--user)[\s=]*["']?[^\s"':]+:[^\s"']{3,}"#,
    ),
];

/// Start the connector if `CONTEXTNEST_CONNECTOR_FILE` is set. Call it once the
/// main API has its own address, so a wrong `listen` cannot take it away.
pub fn spawn(services: ContextNestServices) {
    if let Some(file) = std::env::var_os("CONTEXTNEST_CONNECTOR_FILE").filter(|f| !f.is_empty()) {
        tokio::spawn(serve_when_possible(services, PathBuf::from(file)));
    }
}

/// [`serve`], trying again until the settings are valid and the address is
/// free, so that correcting the file is enough.
pub async fn serve_when_possible(
    services: ContextNestServices,
    settings_file: PathBuf,
) -> SocketAddr {
    let mut reported = String::new();
    loop {
        match serve(services.clone(), settings_file.clone()).await {
            Ok(address) => {
                tracing::info!(%address, "Read-only connector listening");
                return address;
            }
            Err(e) if e == reported => {}
            Err(e) => {
                tracing::error!(error = %e, "Read-only connector NOT started, will keep trying");
                reported = e;
            }
        }
        tokio::time::sleep(START_RETRY).await;
    }
}

/// Bind the address from `settings_file` and serve in the background.
pub async fn serve(
    services: ContextNestServices,
    settings_file: PathBuf,
) -> Result<SocketAddr, String> {
    let policy = Policy::load(&settings_file)?;
    let listener = tokio::net::TcpListener::bind(policy.settings.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", policy.settings.listen))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let app = router(services, settings_file);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = %e, "Read-only connector stopped");
        }
    });
    Ok(address)
}

pub fn router(services: ContextNestServices, settings_file: PathBuf) -> Router {
    let connector = Arc::new(Connector {
        services,
        settings_file,
        limits: Limits::default(),
        audit: AuditLog::default(),
        // The owner's own patterns apply here as they do on ingest.
        redactor: Redactor::from_config(&own_patterns_file()).with_rules(&EXTRA_REDACTIONS),
        slots: Semaphore::new(CONCURRENT_REQUESTS),
        scans: Arc::new(Semaphore::new(1)),
        indexes: Mutex::new(HashMap::new()),
        suppressed: Default::default(),
    });
    // `layer`, not `route_layer`: unknown paths and methods need a token too.
    Router::new()
        .route("/connector/v1/health", get(health))
        .route("/connector/v1/sessions", get(list_sessions))
        .route("/connector/v1/sessions/find", get(find_sessions))
        .route("/connector/v1/sessions/:id", get(session_detail))
        .route("/connector/v1/search", get(search))
        .route("/connector/v1/coord/intents", get(coord_intents))
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "no such endpoint") })
        .layer(middleware::from_fn_with_state(connector.clone(), gate))
        .with_state(connector)
}

fn own_patterns_file() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join(".contextnest/redact.toml")
}

struct Connector {
    services: ContextNestServices,
    settings_file: PathBuf,
    limits: Limits,
    audit: AuditLog,
    redactor: Redactor,
    slots: Semaphore,
    /// One scan of the whole store at a time. The permit travels into the
    /// blocking thread, so an abandoned request still counts until it ends.
    scans: Arc<Semaphore>,
    /// Candidate index per credential, dropped after `INDEX_MAX_AGE`.
    indexes: Mutex<HashMap<String, Arc<Index>>>,
    /// Rejections not written to the audit log since the last one that was.
    suppressed: AtomicU64,
}

/// What an authenticated request may do. Attached to it by [`gate`].
struct Grant {
    credential: String,
    scope: Scope,
    expires_at: DateTime<Utc>,
    requests_per_minute: u32,
    searches_per_day: u32,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
    retry_after: Option<u64>,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            retry_after: None,
        }
    }

    fn retry(status: StatusCode, message: &str, seconds: u64) -> Self {
        Self {
            retry_after: Some(seconds),
            ..Self::new(status, message)
        }
    }

    fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!(error = %e, "connector: internal error");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(json!({ "error": self.message }))).into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

type Reply = Result<Response, ApiError>;

/// What a handler tells [`gate`] to put in the audit log.
#[derive(Clone, Default, Serialize)]
struct Audited {
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<String>,
    records: usize,
}

/// Every request goes through here, whatever its path or method.
async fn gate(State(connector): State<Arc<Connector>>, request: Request, next: Next) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    // In a task of its own: a client that hangs up must not prevent the audit
    // entry for what it already started, or paid for.
    let work = tokio::spawn(answer(connector, request, next, request_id.clone()));
    let mut response = work
        .await
        .unwrap_or_else(|e| ApiError::internal(e).into_response());
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(id) = HeaderValue::from_str(&request_id) {
        headers.insert("x-request-id", id);
    }
    response
}

/// Authenticate, limit, run and audit one request.
async fn answer(
    connector: Arc<Connector>,
    request: Request,
    next: Next,
    request_id: String,
) -> Response {
    let started = Instant::now();
    let now = Utc::now();
    let mut entry = json!({
        "ts": now.to_rfc3339_opts(SecondsFormat::Millis, true),
        "request_id": request_id,
        "method": shorten(request.method().as_str(), 16),
        // Never the query string, and cleaned: a confused client could put its
        // token in either.
        "path": shorten(&connector.redactor.redact(request.uri().path()).text, 200),
        // Reported by the tunnel, so only as good as the tunnel.
        "client": header_text(&request, "cf-connecting-ip").map(|ip| shorten(ip, 64)),
    });

    let policy = {
        let file = connector.settings_file.clone();
        tokio::task::spawn_blocking(move || Policy::load(&file)).await
    };
    let policy = match policy {
        Ok(Ok(policy)) => policy,
        Ok(Err(e)) => {
            // Where the audit log is, is in the settings too.
            connector.suppressed.fetch_add(1, Relaxed);
            let report = connector
                .limits
                .take(SETTINGS_ERRORS, Window::Minute, 1, now);
            if report.is_ok() {
                tracing::error!(error = %e, "connector: settings rejected, denying all requests");
            }
            return ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "connector is not configured",
            )
            .into_response();
        }
        Err(e) => return ApiError::internal(e).into_response(),
    };

    let grant = match admit(&connector, &policy, &request, now, &mut entry) {
        Ok(grant) => grant,
        Err(e) => {
            let response = e.into_response();
            // A flood of bad requests must not fill the disk, nor push the
            // record of what was read out of the main log.
            let rejections = AUDITED_REJECTIONS_PER_MINUTE;
            let within = connector
                .limits
                .take(REJECTIONS, Window::Minute, rejections, now);
            if within.is_ok() {
                let mut path = policy.settings.audit_log.clone().into_os_string();
                path.push(".rejected");
                connector
                    .audit(
                        path.into(),
                        entry,
                        response.status(),
                        started,
                        KEEP_REJECTED,
                    )
                    .await;
            } else {
                connector.suppressed.fetch_add(1, Relaxed);
            }
            return response;
        }
    };

    let mut response = run(&connector, grant, request, next).await;
    if let Some(audited) = response.extensions_mut().remove::<Audited>() {
        entry["read"] = json!(audited);
    }
    let path = policy.settings.audit_log.clone();
    if !connector
        .audit(path, entry, response.status(), started, KEEP_AUDIT)
        .await
    {
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "audit log is unavailable")
            .into_response();
    }
    response
}

/// Run the handler of an admitted request.
async fn run(connector: &Connector, grant: Grant, mut request: Request, next: Next) -> Response {
    // axum would answer HEAD with the GET handler, and so pay for a search
    // nobody sees.
    if request.method() != Method::GET {
        let e = ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "only GET is supported");
        let mut response = e.into_response();
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET"));
        return response;
    }
    let Ok(_slot) = connector.slots.try_acquire() else {
        return busy().into_response();
    };
    request.extensions_mut().insert(Arc::new(grant));
    let work = AssertUnwindSafe(next.run(request)).catch_unwind();
    match tokio::time::timeout(REQUEST_TIMEOUT, work).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => ApiError::internal("the handler panicked").into_response(),
        Err(_) => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "the request took too long")
            .into_response(),
    }
}

fn admit(
    connector: &Connector,
    policy: &Policy,
    request: &Request,
    now: DateTime<Utc>,
    entry: &mut Value,
) -> Result<Grant, ApiError> {
    let host = header_text(request, "host").or_else(|| request.uri().host());
    let host = host.map(|h| h.rsplit_once(':').map_or(h, |(name, _)| name));
    if !host.is_some_and(|h| h.eq_ignore_ascii_case(&policy.settings.public_host)) {
        return Err(ApiError::new(
            StatusCode::MISDIRECTED_REQUEST,
            "unknown host",
        ));
    }
    let token = header_text(request, "authorization").map_or("", bare_token);
    let credential = policy.authenticate(token, now).map_err(|denied| {
        let message = match denied {
            Denied::Unauthorized => "missing or unknown token",
            // Only someone holding a real token can see this.
            Denied::Expired => "token expired",
        };
        ApiError::new(StatusCode::UNAUTHORIZED, message)
    })?;
    let scope = policy.scope(credential);
    entry["credential"] = json!(credential.id);
    entry["projects"] = json!(scope.projects());
    connector
        .limits
        .take(
            &credential.id,
            Window::Minute,
            credential.requests_per_minute,
            now,
        )
        .map_err(|wait| {
            ApiError::retry(StatusCode::TOO_MANY_REQUESTS, "too many requests", wait)
        })?;
    Ok(Grant {
        credential: credential.id.clone(),
        scope,
        expires_at: credential.expires_at,
        requests_per_minute: credential.requests_per_minute,
        searches_per_day: credential.searches_per_day,
    })
}

fn busy() -> ApiError {
    ApiError::retry(StatusCode::SERVICE_UNAVAILABLE, "busy, try again", 5)
}

/// The token in an `Authorization` value. Clients differ in whether they add
/// `Bearer` themselves, so it may be missing or doubled. What is left must
/// still be the exact token.
fn bare_token(value: &str) -> &str {
    let mut rest = value.trim();
    while let Some((scheme, after)) = rest.split_once(' ') {
        if !scheme.eq_ignore_ascii_case("bearer") {
            break;
        }
        rest = after.trim_start();
    }
    rest
}

fn header_text<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request.headers().get(name)?.to_str().ok()
}

fn shorten(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

// ── Reading the store ────────────────────────────────────────────────────

/// The project a record belongs to, if `scope` may see it.
///
/// `other_cwds` are the other folders its part of the transcript was in. The
/// text may come from any of them, so all of them must be granted.
fn project_of<'a>(scope: &'a Scope, meta: &HashMap<String, Value>) -> Option<&'a str> {
    if text_of(meta, "kind").is_some_and(|kind| WITHHELD_KINDS.contains(&kind)) {
        return None;
    }
    let project = scope.project_of(text_of(meta, "project_cwd"))?;
    let others = match meta.get("other_cwds") {
        None => return Some(project),
        Some(others) => others.as_array()?,
    };
    others
        .iter()
        .all(|folder| scope.project_of(folder.as_str()).is_some())
        .then_some(project)
}

type Metadata = HashMap<String, HashMap<String, Value>>;

/// Whether a session, given all its records, has one in a folder outside
/// `scope`. Such a session is not shown at all.
///
/// Records saved before `other_cwds` existed name one folder, whatever else
/// their text came from. That only happens in a session that moved between
/// folders, and this is how such a session is recognised.
///
/// `scope` must be all that was granted, not one project of it.
fn left_the_grant<'a>(
    scope: &Scope,
    metadata: &Metadata,
    mut records: impl Iterator<Item = &'a String>,
) -> bool {
    records.any(|id| {
        let folder = metadata.get(id).and_then(|m| text_of(m, "project_cwd"));
        folder.is_some_and(|f| scope.project_of(Some(f)).is_none())
    })
}

/// A session's records: those that can be shown, and those that were deleted. A
/// deleted record still tells where the session has been.
async fn records_of(services: &ContextNestServices, session: &str) -> (Vec<String>, Vec<String>) {
    (
        services.session_index.list_active(session).await,
        services.session_index.list_deleted(session).await,
    )
}

/// Those of `sessions` that [`left_the_grant`].
async fn sessions_leaving(
    services: &ContextNestServices,
    scope: &Scope,
    sessions: HashSet<String>,
) -> HashSet<String> {
    let mut leaving = HashSet::new();
    for session in sessions {
        let (active, deleted) = records_of(services, &session).await;
        let metadata = services.fragment_metadata.read().await;
        if left_the_grant(scope, &metadata, active.iter().chain(&deleted)) {
            leaving.insert(session);
        }
    }
    leaving
}

/// One in-scope record, as small as it can be: a scope may hold hundreds of
/// thousands of them.
struct Entry {
    id: String,
    session: usize,
    kind: Arc<str>,
    ts: Option<i64>,
}

/// One session, as far as one project is concerned.
struct SessionEntry {
    session_id: String,
    project: String,
    project_cwd: String,
    last_ts: Option<i64>,
    records: usize,
    kinds: BTreeMap<Arc<str>, usize>,
    /// The newest goal or title: `(ts, id)`.
    title: Option<(Option<i64>, String)>,
}

/// The candidate records of one scope.
struct Index {
    scope: Scope,
    built: Instant,
    entries: Vec<Entry>,
    /// Newest first.
    sessions: Vec<SessionEntry>,
}

impl Index {
    /// Walks the whole store, so it must not run on the server's main threads.
    async fn build(services: &ContextNestServices, scope: Scope) -> Self {
        let mut kinds: HashMap<String, Arc<str>> = HashMap::new();
        let mut sessions: Vec<SessionEntry> = Vec::new();
        let mut entries = Vec::new();
        let mut names = services
            .session_index
            .list_all_sessions()
            .await
            .into_iter()
            .peekable();
        while names.peek().is_some() {
            let mut batch = Vec::new();
            let mut size = 0;
            while size < RECORDS_PER_LOCK {
                let Some(name) = names.next() else { break };
                let (active, deleted) = records_of(services, &name).await;
                size += active.len() + deleted.len();
                batch.push((name, active, deleted));
            }
            let metadata = services.fragment_metadata.read().await;
            for (session_id, active, deleted) in batch {
                if left_the_grant(&scope, &metadata, active.iter().chain(&deleted)) {
                    continue;
                }
                // One entry for each project the session worked in.
                let first = sessions.len();
                for id in active {
                    let Some(meta) = metadata.get(&id) else {
                        continue;
                    };
                    let Some(project) = project_of(&scope, meta) else {
                        continue;
                    };
                    let folder = text_of(meta, "project_cwd").unwrap_or("");
                    let kind = text_of(meta, "kind").unwrap_or("unknown");
                    let ts = millis(text_of(meta, "ts"));
                    let known = sessions[first..].iter().position(|s| s.project == project);
                    let session = known.map_or(sessions.len(), |at| first + at);
                    if known.is_none() {
                        sessions.push(SessionEntry {
                            session_id: session_id.clone(),
                            project: project.to_string(),
                            project_cwd: folder.to_string(),
                            last_ts: None,
                            records: 0,
                            kinds: BTreeMap::new(),
                            title: None,
                        });
                    }
                    let kind = match kinds.get(kind) {
                        Some(kind) => kind.clone(),
                        None => {
                            let shared: Arc<str> = Arc::from(kind);
                            kinds.insert(kind.to_string(), shared.clone());
                            shared
                        }
                    };
                    let summary = &mut sessions[session];
                    summary.records += 1;
                    *summary.kinds.entry(kind.clone()).or_default() += 1;
                    // The folder of the newest record, or the smallest on a tie,
                    // so the answer does not depend on the order of the map.
                    let tied = ts == summary.last_ts && folder < summary.project_cwd.as_str();
                    if ts > summary.last_ts || tied {
                        summary.last_ts = ts;
                        summary.project_cwd = folder.to_string();
                    }
                    if GOAL_KINDS.contains(&&*kind) {
                        let title = (ts, id.clone());
                        if summary.title.as_ref().map_or(true, |t| *t < title) {
                            summary.title = Some(title);
                        }
                    }
                    entries.push(Entry {
                        id,
                        session,
                        kind,
                        ts,
                    });
                }
            }
        }

        // Entries point at sessions by position, so sort through a permutation.
        let mut order: Vec<usize> = (0..sessions.len()).collect();
        order.sort_by(|&a, &b| page_key(&sessions[a]).cmp(&page_key(&sessions[b])));
        let mut moved = vec![0; order.len()];
        for (to, &from) in order.iter().enumerate() {
            moved[from] = to;
        }
        for entry in &mut entries {
            entry.session = moved[entry.session];
        }
        sessions.sort_by(|a, b| page_key(a).cmp(&page_key(b)));
        Self {
            scope,
            built: Instant::now(),
            entries,
            sessions,
        }
    }
}

/// Newest first, undated last, then by name.
fn page_key(session: &SessionEntry) -> (std::cmp::Reverse<Option<i64>>, &str, &str) {
    (
        std::cmp::Reverse(session.last_ts),
        &session.session_id,
        &session.project,
    )
}

/// A record on its way out.
#[derive(Serialize)]
struct Record {
    id: String,
    session_id: String,
    project: String,
    project_cwd: String,
    kind: String,
    ts: Option<String>,
    text: String,
    truncated: bool,
    details: Map<String, Value>,
}

impl Connector {
    /// The candidate index for this grant, rebuilt when old or out of scope.
    async fn index(self: &Arc<Self>, grant: &Grant) -> Result<Arc<Index>, ApiError> {
        if let Some(index) = self.fresh_index(grant) {
            return Ok(index);
        }
        let permit = self
            .scans
            .clone()
            .acquire_owned()
            .await
            .map_err(ApiError::internal)?;
        // Another request may have built it while this one waited.
        if let Some(index) = self.fresh_index(grant) {
            return Ok(index);
        }
        let connector = self.clone();
        let scope = grant.scope.clone();
        let credential = grant.credential.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let index = runtime.block_on(Index::build(&connector.services, scope));
            let index = Arc::new(index);
            // Stored from here, so the scan is not wasted if the request that
            // asked for it is gone by now.
            connector.indexes().insert(credential, index.clone());
            // Give the memory back when nobody asks again.
            tokio::spawn(async move {
                tokio::time::sleep(INDEX_MAX_AGE).await;
                connector
                    .indexes()
                    .retain(|_, index| index.built.elapsed() < INDEX_MAX_AGE);
            });
            index
        })
        .await
        .map_err(ApiError::internal)
    }

    fn indexes(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Index>>> {
        self.indexes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh_index(&self, grant: &Grant) -> Option<Arc<Index>> {
        let indexes = self.indexes();
        let index = indexes.get(&grant.credential)?;
        (index.built.elapsed() < INDEX_MAX_AGE && index.scope == grant.scope).then(|| index.clone())
    }

    /// Append one audit entry. `false` if it could not be written.
    async fn audit(
        self: &Arc<Self>,
        path: PathBuf,
        mut entry: Value,
        status: StatusCode,
        started: Instant,
        keep: u32,
    ) -> bool {
        entry["status"] = json!(status.as_u16());
        entry["ms"] = json!(started.elapsed().as_millis() as u64);
        let suppressed = self.suppressed.swap(0, Relaxed);
        if suppressed > 0 {
            entry["suppressed_rejections"] = json!(suppressed);
        }
        let connector = self.clone();
        let write = move || connector.audit.append(&path, &entry, keep);
        let written = tokio::task::spawn_blocking(write).await;
        let ok = matches!(written, Ok(Ok(())));
        if !ok {
            tracing::error!(result = ?written, "connector: cannot write the audit log");
        }
        ok
    }

    /// Load records for output. `None` for a record that is not in `scope`, was
    /// deleted, does not exist or belongs to a session that left the grant,
    /// checked against the live store. `scope` is the grant's or a part of it.
    async fn hydrate(
        self: &Arc<Self>,
        grant: &Grant,
        scope: &Scope,
        ids: &[String],
        max_chars: usize,
    ) -> Result<Vec<Option<Record>>, ApiError> {
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            let owner = match self.services.session_index.find_session(id).await {
                Some(s) if self.services.session_index.is_active(&s, id).await => Some(s),
                _ => None,
            };
            records.push(owner);
        }
        let owners = records.iter().flatten().cloned().collect();
        let leaving = sessions_leaving(&self.services, &grant.scope, owners).await;
        let mut records: Vec<Option<Record>> = {
            let metadata = self.services.fragment_metadata.read().await;
            let load = |(id, owner): (&String, Option<String>)| {
                let session_id = owner.filter(|s| !leaving.contains(s))?;
                let meta = metadata.get(id)?;
                let project = project_of(scope, meta)?.to_string();
                let folder = text_of(meta, "project_cwd");
                let details = PUBLIC_METADATA
                    .iter()
                    .filter_map(|key| Some((key.to_string(), meta.get(*key)?.clone())))
                    .collect();
                Some(Record {
                    id: id.clone(),
                    session_id,
                    project,
                    project_cwd: folder.unwrap_or("").to_string(),
                    kind: text_of(meta, "kind").unwrap_or("unknown").to_string(),
                    ts: text_of(meta, "ts").map(str::to_string),
                    text: String::new(),
                    truncated: false,
                    details,
                })
            };
            ids.iter().zip(records).map(load).collect()
        };
        // One sidecar lock at a time: other handlers take these two in the
        // opposite order. Under it, only copy what is needed: texts have no
        // size limit and every agent waits for this lock.
        {
            let texts = self.services.fragment_texts.read().await;
            for record in records.iter_mut().flatten() {
                if let Some(text) = texts.get(&record.id) {
                    let end = text.char_indices().nth(max_chars + REDACTION_MARGIN);
                    record.truncated = end.is_some();
                    record.text = text[..end.map_or(text.len(), |(at, _)| at)].to_string();
                }
            }
        }
        let connector = self.clone();
        tokio::task::spawn_blocking(move || {
            for record in records.iter_mut().flatten() {
                // Redact first: a secret cut in half would not be recognised.
                let text = connector.redactor.redact(&record.text).text;
                let mut chars = text.chars().count();
                if record.truncated {
                    // The copy may have cut one, so its end is never shown.
                    chars = chars.saturating_sub(REDACTION_MARGIN);
                }
                record.truncated |= chars > max_chars;
                record.text = shorten(&text, chars.min(max_chars));
            }
            records
        })
        .await
        .map_err(ApiError::internal)
    }

    /// Score `ids` against `q`. This is the only place that uses the paid
    /// provider, once per call. `None` marks a record without a stored vector.
    async fn score(
        self: &Arc<Self>,
        grant: &Grant,
        q: &str,
        ids: Vec<String>,
    ) -> Result<Vec<Option<f32>>, ApiError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.limits
            .take(
                &grant.credential,
                Window::Day,
                grant.searches_per_day,
                Utc::now(),
            )
            .map_err(|wait| {
                ApiError::retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    "daily search limit reached",
                    wait,
                )
            })?;
        let embedding = self.services.embedding.generate_embedding(q);
        let query = match tokio::time::timeout(EMBEDDING_TIMEOUT, embedding).await {
            Ok(Ok(query)) => query,
            failed => {
                let reason = if failed.is_err() {
                    "timed out"
                } else {
                    "failed"
                };
                tracing::warn!(reason, "connector: embedding provider");
                return Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the embedding provider is unavailable, so the query could not be searched",
                ));
            }
        };
        let permit = self
            .scans
            .clone()
            .acquire_owned()
            .await
            .map_err(ApiError::internal)?;
        let manager = self.services.attractor_manager.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // The comparison is pure CPU work inside an async function, so it
            // is driven from here to keep it off the server's main threads.
            // `.into()` accepts both the borrowed signature on main and the
            // shared one (`Arc<[_]>`) from PR #245.
            #[allow(clippy::useless_conversion)]
            let scores =
                runtime.block_on(manager.score_candidates((&ids[..]).into(), (&query[..]).into()));
            scores
                .iter()
                .map(|s| s.canonical.then_some(s.similarity))
                .collect()
        })
        .await
        .map_err(ApiError::internal)
    }

    /// Finish a reply: clean every string in it and attach the audit details.
    async fn reply(self: &Arc<Self>, mut body: Value, audited: Audited) -> Reply {
        let connector = self.clone();
        let mut response = tokio::task::spawn_blocking(move || {
            connector.redact(&mut body);
            Json(body).into_response()
        })
        .await
        .map_err(ApiError::internal)?;
        response.extensions_mut().insert(audited);
        Ok(response)
    }

    fn redact(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                let result = self.redactor.redact(text);
                if result.num_redactions > 0 {
                    *text = result.text;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.redact(v)),
            Value::Object(fields) => fields.values_mut().for_each(|v| self.redact(v)),
            _ => {}
        }
    }

    fn audited_query(&self, q: &str) -> Option<String> {
        Some(self.redactor.redact(q).text)
    }
}

fn text_of<'a>(meta: &'a HashMap<String, Value>, key: &str) -> Option<&'a str> {
    meta.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn millis(ts: Option<&str>) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts?)
        .ok()
        .map(|t| t.timestamp_millis())
}

fn format_millis(ts: Option<i64>) -> Option<String> {
    DateTime::from_timestamp_millis(ts?).map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

// ── Parameters ───────────────────────────────────────────────────────────

/// Parse the query string. An unknown parameter is an error: ignoring a
/// misspelled filter would answer a different question.
fn parameters<T: DeserializeOwned>(uri: &Uri) -> Result<T, ApiError> {
    Query::<T>::try_from_uri(uri)
        .map(|Query(p)| p)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.body_text()))
}

fn bad_request(message: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

/// The grant's scope, or only the project that was asked for.
fn narrowed(grant: &Grant, project: Option<&str>) -> Result<Scope, ApiError> {
    match project {
        None => Ok(grant.scope.clone()),
        // One answer for "does not exist" and "not yours".
        Some(name) => grant
            .scope
            .only(name)
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such project")),
    }
}

/// `7d`, `24h` or an RFC 3339 time, as milliseconds.
fn cutoff(since: Option<&str>) -> Result<Option<i64>, ApiError> {
    let Some(since) = since else {
        return Ok(None);
    };
    let count = |unit: char| since.strip_suffix(unit)?.parse::<u32>().ok();
    let hours = count('h').or_else(|| count('d').and_then(|d| d.checked_mul(24)));
    let start = match hours {
        Some(hours) => Some(Utc::now().timestamp_millis() - i64::from(hours) * 3_600_000),
        None => millis(Some(since)),
    };
    start
        .map(Some)
        .ok_or_else(|| bad_request("since must look like 7d, 24h or 2026-01-31T00:00:00Z"))
}

fn page_size(limit: Option<usize>, default: usize, max: usize) -> Result<usize, ApiError> {
    match limit.unwrap_or(default) {
        n if (1..=max).contains(&n) => Ok(n),
        _ => Err(bad_request(&format!("limit must be 1 to {max}"))),
    }
}

fn search_text(q: &str) -> Result<&str, ApiError> {
    let q = q.trim();
    if q.is_empty() || q.chars().count() > QUERY_MAX_CHARS {
        return Err(bad_request(&format!(
            "q must be 1 to {QUERY_MAX_CHARS} characters"
        )));
    }
    Ok(q)
}

// ── Handlers ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoParameters {}

async fn health(
    State(connector): State<Arc<Connector>>,
    Extension(grant): Extension<Arc<Grant>>,
    uri: Uri,
) -> Reply {
    let NoParameters {} = parameters(&uri)?;
    connector
        .reply(
            json!({
                "status": "ok",
                "access": "read-only",
                "credential": grant.credential,
                "projects": grant.scope.projects(),
                "expires_at": grant.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                "requests_per_minute": grant.requests_per_minute,
                "searches_per_day": grant.searches_per_day,
            }),
            Audited::default(),
        )
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParameters {
    project: Option<String>,
    since: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list_sessions(
    State(connector): State<Arc<Connector>>,
    Extension(grant): Extension<Arc<Grant>>,
    uri: Uri,
) -> Reply {
    let p: ListParameters = parameters(&uri)?;
    let scope = narrowed(&grant, p.project.as_deref())?;
    let since = cutoff(p.since.as_deref())?;
    let limit = page_size(p.limit, 25, 100)?;
    let after = p.cursor.as_deref().map(parse_cursor).transpose()?;

    let index = connector.index(&grant).await?;
    let matching: Vec<&SessionEntry> = index
        .sessions
        .iter()
        .filter(|s| p.project.as_ref().map_or(true, |want| s.project == *want))
        .filter(|s| since.map_or(true, |start| s.last_ts >= Some(start)))
        .collect();
    let total = matching.len();
    let mut page = matching.into_iter().filter(|s| match &after {
        Some((ts, id, project)) => {
            page_key(s) > (std::cmp::Reverse(*ts), id.as_str(), project.as_str())
        }
        None => true,
    });
    let shown: Vec<&SessionEntry> = page.by_ref().take(limit).collect();
    let more = page.next().is_some();

    let title_ids: Vec<String> = shown
        .iter()
        .map(|s| s.title.as_ref().map_or(String::new(), |(_, id)| id.clone()))
        .collect();
    let titles = connector
        .hydrate(&grant, &scope, &title_ids, PREVIEW_TEXT_CHARS)
        .await?;
    let audited = Audited {
        sessions: shown.iter().map(|s| s.session_id.clone()).collect(),
        records: titles.iter().flatten().count(),
        ..Audited::default()
    };
    let sessions: Vec<Value> = shown
        .iter()
        .zip(titles)
        .map(|(s, title)| {
            json!({
                "session_id": s.session_id,
                "project": s.project,
                "project_cwd": s.project_cwd,
                "last_ts": format_millis(s.last_ts),
                "records": s.records,
                "kinds": s.kinds.iter().map(|(k, n)| (k.to_string(), json!(n))).collect::<Map<_, _>>(),
                "title_truncated": title.as_ref().is_some_and(|t| t.truncated),
                "title": title.map(|t| t.text),
            })
        })
        .collect();
    let next_cursor = shown.last().filter(|_| more).map(|s| cursor_after(s));
    let body = json!({ "sessions": sessions, "total": total, "next_cursor": next_cursor });
    connector.reply(body, audited).await
}

/// The position after `session`, in hex. Not in clear text: one in ten
/// millisecond values passes the credit card check and would be redacted.
fn cursor_after(session: &SessionEntry) -> String {
    let position = (session.last_ts, &session.session_id, &session.project);
    hex::encode(json!(position).to_string())
}

fn parse_cursor(cursor: &str) -> Result<(Option<i64>, String, String), ApiError> {
    hex::decode(cursor)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| bad_request("cursor is not one returned by this endpoint"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailParameters {
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// The stored records of one session, oldest first. ContextNest keeps extracted
/// memories, not the raw transcript, so there is no transcript to return.
async fn session_detail(
    State(connector): State<Arc<Connector>>,
    Extension(grant): Extension<Arc<Grant>>,
    session_id: Result<UrlPath<String>, PathRejection>,
    uri: Uri,
) -> Reply {
    let UrlPath(session_id) = session_id.map_err(|e| bad_request(&e.body_text()))?;
    let p: DetailParameters = parameters(&uri)?;
    let limit = page_size(p.limit, 50, 100)?;
    let offset = p.offset.unwrap_or(0);

    let ids = connector
        .services
        .session_index
        .list_active(&session_id)
        .await;
    let mut visible: Vec<(Option<i64>, String, bool)> = {
        let metadata = connector.services.fragment_metadata.read().await;
        ids.iter()
            .filter_map(|id| {
                let meta = metadata.get(id)?;
                project_of(&grant.scope, meta)?;
                let kind = text_of(meta, "kind").unwrap_or("unknown");
                let wanted = p.kind.as_ref().map_or(true, |k| k == kind);
                Some((millis(text_of(meta, "ts")), id.clone(), wanted))
            })
            .collect()
    };
    let asked = HashSet::from([session_id.clone()]);
    let leaving = sessions_leaving(&connector.services, &grant.scope, asked).await;
    if visible.is_empty() || !leaving.is_empty() {
        // The same answer whether it does not exist or is out of scope.
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no such session"));
    }
    visible.retain(|(_, _, wanted)| *wanted);
    visible.sort();
    let total = visible.len();
    let page: Vec<String> = visible
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, id, _)| id)
        .collect();
    let next_offset = offset.saturating_add(page.len());
    let records: Vec<Record> = connector
        .hydrate(&grant, &grant.scope, &page, DETAIL_TEXT_CHARS)
        .await?
        .into_iter()
        .flatten()
        .collect();
    let audited = Audited {
        sessions: vec![session_id.clone()],
        records: records.len(),
        ..Audited::default()
    };
    let body = json!({
        "session_id": session_id,
        "total": total,
        "offset": offset,
        "next_offset": (next_offset < total && !page.is_empty()).then_some(next_offset),
        "records": records,
    });
    connector.reply(body, audited).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindParameters {
    q: String,
    project: Option<String>,
    since: Option<String>,
    limit: Option<usize>,
}

/// Rank sessions by their best-matching goal or title.
async fn find_sessions(
    State(connector): State<Arc<Connector>>,
    Extension(grant): Extension<Arc<Grant>>,
    uri: Uri,
) -> Reply {
    let p: FindParameters = parameters(&uri)?;
    let q = search_text(&p.q)?;
    let scope = narrowed(&grant, p.project.as_deref())?;
    let since = cutoff(p.since.as_deref())?;
    let limit = page_size(p.limit, 10, 50)?;

    let index = connector.index(&grant).await?;
    let mut in_window: HashSet<usize> = HashSet::new();
    let mut goals: Vec<&Entry> = Vec::new();
    for entry in &index.entries {
        let session = &index.sessions[entry.session];
        // `since` is about the session, as in the listing. A session active in
        // the window may have stated its goal before it, and titles have no
        // time at all.
        if p.project
            .as_ref()
            .is_some_and(|want| session.project != *want)
            || since.is_some_and(|start| session.last_ts < Some(start))
        {
            continue;
        }
        in_window.insert(entry.session);
        if GOAL_KINDS.contains(&&*entry.kind) {
            goals.push(entry);
        }
    }
    let with_goal: HashSet<usize> = goals.iter().map(|e| e.session).collect();
    let ids = goals.iter().map(|e| e.id.clone()).collect();
    let scores = connector.score(&grant, q, ids).await?;

    let mut best: HashMap<usize, (f32, &str)> = HashMap::new();
    for (entry, score) in goals.iter().zip(scores) {
        let Some(score) = score else { continue };
        let slot = best.entry(entry.session).or_insert((score, &entry.id));
        // The id breaks ties, so repeated queries answer identically.
        if score.total_cmp(&slot.0).then(slot.1.cmp(&entry.id)).is_gt() {
            *slot = (score, &entry.id);
        }
    }
    let ranked_sessions = best.len();
    let mut ranked: Vec<(usize, (f32, &str))> = best.into_iter().collect();
    ranked.sort_by(|(a, (x, _)), (b, (y, _))| y.total_cmp(x).then(a.cmp(b)));
    ranked.truncate(limit);

    let ids: Vec<String> = ranked.iter().map(|(_, (_, id))| id.to_string()).collect();
    let matches = connector
        .hydrate(&grant, &scope, &ids, PREVIEW_TEXT_CHARS)
        .await?;
    let mut audited = Audited {
        query: connector.audited_query(q),
        ..Audited::default()
    };
    let mut sessions = Vec::new();
    for ((session, (score, _)), record) in ranked.iter().zip(matches) {
        let Some(record) = record else { continue };
        let last_ts = format_millis(index.sessions[*session].last_ts);
        audited.records += 1;
        audited.sessions.push(record.session_id.clone());
        sessions.push(json!({
            "session_id": record.session_id,
            "project": record.project,
            "project_cwd": record.project_cwd,
            "last_ts": last_ts,
            "score": score,
            "match": {
                "kind": record.kind,
                "ts": record.ts,
                "text": record.text,
                "truncated": record.truncated,
            },
        }));
    }
    let body = json!({
        "sessions": sessions,
        "ranked": ranked_sessions,
        "unindexed": with_goal.len() - ranked_sessions,
        "without_goal": in_window.len() - with_goal.len(),
    });
    connector.reply(body, audited).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchParameters {
    q: String,
    project: Option<String>,
    session_id: Option<String>,
    kind: Option<String>,
    since: Option<String>,
    limit: Option<usize>,
}

/// Rank single records of any kind.
async fn search(
    State(connector): State<Arc<Connector>>,
    Extension(grant): Extension<Arc<Grant>>,
    uri: Uri,
) -> Reply {
    let p: SearchParameters = parameters(&uri)?;
    let q = search_text(&p.q)?;
    let scope = narrowed(&grant, p.project.as_deref())?;
    let since = cutoff(p.since.as_deref())?;
    let limit = page_size(p.limit, 10, 50)?;

    let index = connector.index(&grant).await?;
    let ids: Vec<String> = index
        .entries
        .iter()
        .filter(|e| {
            let session = &index.sessions[e.session];
            p.project.as_ref().map_or(true, |w| session.project == *w)
                && p.session_id
                    .as_ref()
                    .map_or(true, |w| session.session_id == *w)
                && p.kind.as_ref().map_or(true, |w| *e.kind == **w)
                && since.map_or(true, |start| e.ts >= Some(start))
        })
        .map(|e| e.id.clone())
        .collect();
    let candidates = ids.len();
    let scores = connector.score(&grant, q, ids.clone()).await?;
    let mut ranked: Vec<(f32, String)> = scores
        .into_iter()
        .zip(ids)
        .filter_map(|(score, id)| Some((score?, id)))
        .collect();
    let ranked_records = ranked.len();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.truncate(limit);

    let (scores, ids): (Vec<f32>, Vec<String>) = ranked.into_iter().unzip();
    let records = connector
        .hydrate(&grant, &scope, &ids, PREVIEW_TEXT_CHARS)
        .await?;
    let mut audited = Audited {
        query: connector.audited_query(q),
        ..Audited::default()
    };
    let mut results = Vec::new();
    for (score, record) in scores.into_iter().zip(records) {
        let Some(record) = record else { continue };
        audited.records += 1;
        if !audited.sessions.contains(&record.session_id) {
            audited.sessions.push(record.session_id.clone());
        }
        results.push(json!({ "score": score, "record": record }));
    }
    let body = json!({
        "results": results,
        "ranked": ranked_records,
        "unindexed": candidates - ranked_records,
    });
    connector.reply(body, audited).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IntentParameters {
    project: Option<String>,
}

/// What the agents working in the granted projects are doing right now.
async fn coord_intents(
    State(connector): State<Arc<Connector>>,
    Extension(grant): Extension<Arc<Grant>>,
    uri: Uri,
) -> Reply {
    let p: IntentParameters = parameters(&uri)?;
    let scope = narrowed(&grant, p.project.as_deref())?;
    let store = connector.services.coord_store.clone();
    let intents = tokio::task::spawn_blocking(move || {
        let live = store.list_live_intents(topic_window_secs(), Utc::now())?;
        let mut visible = Vec::new();
        for intent in live {
            // The folder the text was typed in, not the one its agent is in
            // now: the agent may have moved since.
            if let Some(project) = scope.project_of(intent.cwd.as_deref()) {
                visible.push(json!({
                    "principal_id": intent.principal_id,
                    "project": project,
                    "text": intent.text,
                    "updated_at": intent.updated_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                }));
            }
        }
        Ok::<_, crate::services::coord_store::CoordStoreError>(visible)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    let audited = Audited {
        records: intents.len(),
        ..Audited::default()
    };
    connector
        .reply(json!({ "intents": intents }), audited)
        .await
}
