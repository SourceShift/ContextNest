//! The read-only connector, exercised the way an outside client would.
//!
//! The embedding provider is a local fake that counts calls, so these tests
//! can neither spend money nor need a key.

use axum_test::{TestResponse, TestServer};
use contextnest::api::connector;
use contextnest::config::{EmbeddingModelType, EmbeddingServicesConfig};
use contextnest::ingest::claude_code::{
    event::parse_session_string, extractor::extract_memories, MemoryKind, MemoryRecord,
    ServicesSink, Sink,
};
use contextnest::services::coord_store::{CapturedPrompt, PrincipalUpsert};
use contextnest::services::{consolidation::drain_for_test, ContextNestServices};
use contextnest::Config;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

const DIM: usize = 64;
const HOST: &str = "cn.example.test";
const TOKEN: &str = "cnr_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const OTHER_TOKEN: &str = "cnr_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

const APP: &str = "/v/dev/app";
const PRIVATE: &str = "/v/dev/private";

/// 0 answers, 1 hangs, anything else is returned as the HTTP status.
struct FakeProvider(Arc<AtomicU16>);

fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0.01_f32; DIM];
    for word in text.to_lowercase().split_whitespace() {
        let h = word
            .bytes()
            .fold(7_usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
        v[h % DIM] += 1.0;
    }
    v
}

impl Respond for FakeProvider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let inputs: Vec<&str> = match &body["input"] {
            Value::Array(texts) => texts.iter().map(|t| t.as_str().unwrap()).collect(),
            text => vec![text.as_str().unwrap()],
        };
        let data: Vec<Value> = inputs
            .iter()
            .enumerate()
            .map(|(i, t)| json!({"index": i, "embedding": embed(t)}))
            .collect();
        let ok = ResponseTemplate::new(200).set_body_json(json!({ "data": data }));
        match self.0.load(Ordering::Relaxed) {
            0 => ok,
            1 => ok.set_delay(Duration::from_secs(60)),
            status => ResponseTemplate::new(status).set_body_string("no"),
        }
    }
}

struct Fixture {
    provider: MockServer,
    provider_mode: Arc<AtomicU16>,
    services: ContextNestServices,
    server: TestServer,
    dir: tempfile::TempDir,
}

fn read_log(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn hash(token: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

impl Fixture {
    async fn new() -> Self {
        let provider = MockServer::start().await;
        let provider_mode = Arc::new(AtomicU16::new(0));
        Mock::given(method("POST"))
            .respond_with(FakeProvider(provider_mode.clone()))
            .mount(&provider)
            .await;
        let mut embedding = EmbeddingServicesConfig::default();
        let model = embedding.models.values_mut().next().unwrap();
        model.model_type = EmbeddingModelType::OpenAI;
        model.dimensions = DIM;
        embedding.dimensions = DIM;
        embedding.base_url = Some(provider.uri());
        embedding.api_key = Some("test-key".to_string());
        let mut config = Config::default();
        config.services.embedding = Some(embedding);
        let services = ContextNestServices::new(config).await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let server = TestServer::new(connector::router(
            services.clone(),
            dir.path().join("c.json"),
        ))
        .unwrap();
        let fixture = Self {
            provider,
            provider_mode,
            services,
            server,
            dir,
        };
        fixture.configure(|_| {});
        fixture
    }

    fn settings(&self) -> Value {
        json!({
            "listen": "127.0.0.1:0",
            "public_host": HOST,
            "audit_log": self.audit_path(),
            "projects": {
                "app": [APP, "/v/dev/worktrees/*"],
                "private": [PRIVATE, "/v/dev/worktrees/private-*"],
            },
            "credentials": [{
                "id": "muse",
                "token_sha256": hash(TOKEN),
                "projects": ["app"],
                "expires_at": "2099-01-01T00:00:00Z",
                "requests_per_minute": 1000,
            }],
        })
    }

    /// Rewrite the live settings file, as an operator would.
    fn configure(&self, change: impl FnOnce(&mut Value)) {
        let mut settings = self.settings();
        change(&mut settings);
        std::fs::write(self.dir.path().join("c.json"), settings.to_string()).unwrap();
    }

    fn audit_path(&self) -> PathBuf {
        self.dir.path().join("audit.jsonl")
    }

    fn audit(&self) -> Vec<Value> {
        read_log(&self.audit_path())
    }

    /// Requests that did not get past the token, host and rate checks.
    fn rejected(&self) -> Vec<Value> {
        read_log(&self.dir.path().join("audit.jsonl.rejected"))
    }

    async fn store(&self, session: &str, folder: Option<&str>, kind: &str, text: &str) {
        self.store_at(session, folder, kind, text, "2026-12-01T10:00:00Z")
            .await;
    }

    async fn store_at(
        &self,
        session: &str,
        folder: Option<&str>,
        kind: &str,
        text: &str,
        ts: &str,
    ) {
        self.store_with(session, folder, kind, text, json!({ "ts": ts }))
            .await;
    }

    async fn store_with(
        &self,
        session: &str,
        folder: Option<&str>,
        kind: &str,
        text: &str,
        metadata: Value,
    ) {
        let memory_kind = match kind {
            "goal_phase" => MemoryKind::GoalPhase,
            _ => MemoryKind::State,
        };
        let mut record = MemoryRecord::new(memory_kind, text.to_string(), session.to_string());
        record.metadata.insert("kind".into(), json!(kind));
        record
            .metadata
            .extend(metadata.as_object().unwrap().clone());
        record.metadata.insert("src_session".into(), json!(session));
        record
            .metadata
            .insert("transcript_path".into(), json!("/secret/transcript"));
        if let Some(folder) = folder {
            record.metadata.insert("project_cwd".into(), json!(folder));
        } else {
            record.metadata.remove("project_cwd");
        }
        ServicesSink::new(self.services.clone())
            .store(&record)
            .await
            .unwrap();
    }

    /// Change one metadata field of a stored record.
    async fn set(&self, id: &str, key: &str, value: Value) {
        let mut metadata = self.services.fragment_metadata.write().await;
        metadata.get_mut(id).unwrap().insert(key.into(), value);
    }

    async fn index(&self) {
        drain_for_test(&self.services, &self.services.consolidation_queue, 4).await;
    }

    async fn provider_calls(&self) -> usize {
        self.provider.received_requests().await.unwrap().len()
    }

    async fn get(&self, path_and_query: &str) -> TestResponse {
        self.send("GET", path_and_query, Some(TOKEN)).await
    }

    async fn send(&self, verb: &str, path_and_query: &str, token: Option<&str>) -> TestResponse {
        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        let mut request = self
            .server
            .method(verb.parse().unwrap(), &format!("/connector/v1{path}"))
            .add_header("host", HOST);
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            request = request.add_raw_query_param(pair);
        }
        if let Some(token) = token {
            request = request.add_header("authorization", format!("Bearer {token}"));
        }
        request.await
    }
}

const EVERY_PATH: [&str; 6] = [
    "/health",
    "/sessions",
    "/sessions/find?q=x",
    "/sessions/s1",
    "/search?q=x",
    "/coord/intents",
];

#[tokio::test]
async fn nothing_answers_without_a_valid_token() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "state", "visible text").await;
    for path in EVERY_PATH.iter().chain(&["/nope"]) {
        for token in [
            None,
            Some(""),
            Some("short"),
            Some(OTHER_TOKEN),
            // The hash is in the settings file; it must not work as a token.
            Some(hash(TOKEN).as_str()),
        ] {
            let response = f.send("GET", path, token).await;
            assert_eq!(response.status_code(), 401, "{path} with {token:?}");
            assert!(!response.text().contains("visible"));
        }
    }
    // A token in the URL is not a token.
    let url = f.send("GET", &format!("/health?token={TOKEN}"), None).await;
    assert_eq!(url.status_code(), 401);
    assert_eq!(f.get("/health").await.status_code(), 200);
    assert_eq!(f.provider_calls().await, 0);
}

#[tokio::test]
async fn the_word_bearer_may_be_missing_or_doubled_but_the_token_must_be_exact() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "state", "visible text").await;
    let send = |value: String| {
        f.server
            .get("/connector/v1/sessions/s1")
            .add_header("host", HOST)
            .add_header("authorization", value)
    };
    let forms = |token: &str| {
        [
            format!("Bearer {token}"),
            token.to_string(),
            format!("Bearer Bearer {token}"),
            format!("bearer  {token} "),
        ]
    };
    for value in forms(TOKEN) {
        let response = send(value.clone()).await;
        assert_eq!(response.status_code(), 200, "{value:?}");
        assert!(response.text().contains("visible"), "{value:?}");
    }

    let short = &TOKEN[..TOKEN.len() - 1];
    let long = format!("{TOKEN}A");
    let unprefixed = TOKEN.trim_start_matches("cnr_");
    let lowercase = TOKEN.to_lowercase();
    let hashed = hash(TOKEN);
    for wrong in [
        OTHER_TOKEN,
        short,
        &long,
        unprefixed,
        &lowercase,
        &hashed,
        "",
    ] {
        for value in forms(wrong) {
            let response = send(value.clone()).await;
            assert_eq!(response.status_code(), 401, "{value:?}");
            assert!(!response.text().contains("visible"), "{value:?}");
        }
    }
    for value in [
        "Bearer".to_string(),
        format!("Basic {TOKEN}"),
        format!("Bearer Basic {TOKEN}"),
        format!("Bearer{TOKEN}"),
        format!("{TOKEN} {TOKEN}"),
        format!("{OTHER_TOKEN} {TOKEN}"),
        format!("{TOKEN},{OTHER_TOKEN}"),
    ] {
        let response = send(value.clone()).await;
        assert_eq!(response.status_code(), 401, "{value:?}");
    }
}

#[tokio::test]
async fn editing_the_settings_revokes_rotates_and_expires_at_once() {
    let f = Fixture::new().await;
    assert_eq!(f.get("/health").await.status_code(), 200);

    f.configure(|s| {
        let mut next = s["credentials"][0].clone();
        next["id"] = json!("muse-next");
        next["token_sha256"] = json!(hash(OTHER_TOKEN));
        s["credentials"].as_array_mut().unwrap().push(next);
    });
    for token in [TOKEN, OTHER_TOKEN] {
        let response = f.send("GET", "/health", Some(token)).await;
        assert_eq!(response.status_code(), 200, "both work while rotating");
    }

    f.configure(|s| s["credentials"] = json!([]));
    assert_eq!(f.get("/health").await.status_code(), 401);

    f.configure(|s| s["credentials"][0]["expires_at"] = json!("2026-01-01T00:00:00Z"));
    let expired = f.get("/health").await;
    assert_eq!(expired.status_code(), 401);
    assert_eq!(expired.json::<Value>()["error"], "token expired");

    // Broken or missing settings deny everyone.
    std::fs::write(f.dir.path().join("c.json"), "{").unwrap();
    let broken = f.get("/health").await;
    assert_eq!(broken.status_code(), 503);
    assert_eq!(broken.header("cache-control"), "no-store");
    assert!(!broken.header("x-request-id").is_empty());
    std::fs::remove_file(f.dir.path().join("c.json")).unwrap();
    assert_eq!(f.get("/health").await.status_code(), 503);
}

#[tokio::test]
async fn only_reads_of_the_listed_endpoints_exist() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "state", "still here").await;
    for path in EVERY_PATH {
        for verb in ["POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"] {
            let response = f.send(verb, path, Some(TOKEN)).await;
            assert_eq!(response.status_code(), 405, "{verb} {path}");
            assert_eq!(response.header("allow"), "GET", "{verb} {path}");
            if verb != "HEAD" {
                assert!(response.json::<Value>()["error"].is_string());
            }
        }
    }
    assert_eq!(f.provider_calls().await, 0);
    // The main API is not reachable through this listener.
    for path in [
        "/api/health",
        "/api/v1/sessions",
        "/api/v1/tools/store",
        "/api/v1/coord/messages",
        "/api/v2/memory/retrieve",
        "/connector/v1/../../api/v1/sessions",
    ] {
        let response = f
            .server
            .get(path)
            .add_header("host", HOST)
            .add_header("authorization", format!("Bearer {TOKEN}"))
            .await;
        assert_eq!(response.status_code(), 404, "{path}");
    }
    assert_eq!(f.get("/sessions/s1").await.status_code(), 200);
}

#[tokio::test]
async fn other_hosts_are_refused_even_with_the_token() {
    let f = Fixture::new().await;
    for (host, status) in [
        ("127.0.0.1:28090", 421),
        ("evil.example.test", 421),
        (HOST, 200),
        ("CN.example.test:443", 200),
    ] {
        let response = f
            .server
            .get("/connector/v1/health")
            .add_header("host", host)
            .add_header("authorization", format!("Bearer {TOKEN}"))
            .await;
        assert_eq!(response.status_code(), status, "{host}");
    }
}

/// Every folder that must stay hidden from a credential for `app`, including
/// the ones that look like it.
const HIDDEN: [(&str, Option<&str>); 6] = [
    ("h-private", Some(PRIVATE)),
    ("h-sibling", Some("/v/dev/app-secret")),
    ("h-parent", Some("/v/dev")),
    ("h-worktree", Some("/v/dev/worktrees/private-x")),
    ("h-dots", Some("/v/dev/app/../private")),
    ("h-none", None),
];

#[tokio::test]
async fn records_of_other_projects_never_leave() {
    let f = Fixture::new().await;
    f.store("s-app", Some(APP), "goal_phase", "deploy the rocket")
        .await;
    f.store(
        "s-tree",
        Some("/v/dev/worktrees/x"),
        "goal_phase",
        "deploy the tree",
    )
    .await;
    for (session, folder) in HIDDEN {
        for kind in ["goal_phase", "state"] {
            let text = format!("deploy the rocket HIDDEN {session} {kind}");
            f.store(session, folder, kind, &text).await;
        }
    }
    f.index().await;

    for path in [
        "/sessions",
        "/sessions/find?q=deploy+the+rocket+HIDDEN&limit=50",
        "/search?q=deploy+the+rocket+HIDDEN&limit=50",
        "/search?q=deploy&session_id=h-private",
        "/coord/intents",
    ] {
        let response = f.get(path).await;
        assert_eq!(response.status_code(), 200, "{path}");
        let text = response.text();
        assert!(!text.contains("HIDDEN"), "{path}: {text}");
        assert!(!text.contains("h-"), "{path}: {text}");
        assert!(!text.contains("private"), "{path}: {text}");
    }
    let listed: Value = f.get("/sessions").await.json();
    assert_eq!(listed["total"], 2);
    let found: Value = f.get("/sessions/find?q=deploy+the+rocket").await.json();
    assert_eq!(found["sessions"][0]["session_id"], "s-app");
    assert_eq!(found["ranked"], 2);

    // Out of scope and nonexistent look exactly the same.
    let missing = f.get("/sessions/does-not-exist").await;
    assert_eq!(missing.status_code(), 404);
    for (session, _) in HIDDEN {
        let hidden = f.get(&format!("/sessions/{session}")).await;
        assert_eq!(hidden.status_code(), 404, "{session}");
        assert_eq!(hidden.text(), missing.text());
    }
    let not_granted = f.get("/sessions?project=private").await;
    let unknown = f.get("/sessions?project=no-such").await;
    assert_eq!(not_granted.status_code(), 404);
    assert_eq!(not_granted.text(), unknown.text());
}

/// Its older records may carry the wrong one of the two folders.
#[tokio::test]
async fn a_session_that_left_the_grant_is_hidden_whole() {
    let f = Fixture::new().await;
    for (session, folder) in [
        ("mixed", Some(PRIVATE)),
        // Saved without a folder: hidden itself, but no sign of having moved.
        ("whole", None),
        ("undone", Some(PRIVATE)),
    ] {
        f.store(session, Some(APP), "goal_phase", "rocket in the app")
            .await;
        f.store(session, folder, "goal_phase", "rocket elsewhere")
            .await;
    }
    // Deleting the private record does not make the rest trustworthy.
    for id in f.services.session_index.list_active("undone").await {
        let private = {
            let metadata = f.services.fragment_metadata.read().await;
            metadata[&id]["project_cwd"] == json!(PRIVATE)
        };
        if private {
            assert!(f.services.session_index.soft_remove("undone", &id).await);
        }
    }
    f.index().await;

    let listed: Value = f.get("/sessions").await.json();
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["sessions"][0]["session_id"], "whole");
    assert_eq!(listed["sessions"][0]["records"], 1);
    for path in ["/sessions/find?q=a+rocket", "/search?q=a+rocket"] {
        let found: Value = f.get(path).await.json();
        assert_eq!(found["ranked"], 1, "{path}");
        assert!(!found.to_string().contains("mixed"), "{path}");
    }
    let whole: Value = f.get("/sessions/whole").await.json();
    assert_eq!(whole["total"], 1);
    let missing = f.get("/sessions/does-not-exist").await;
    for session in ["mixed", "undone"] {
        let hidden = f.get(&format!("/sessions/{session}")).await;
        assert_eq!(hidden.status_code(), 404, "{session}");
        assert_eq!(hidden.text(), missing.text());
    }

    // It moves while the list is cached: its text is gone from the next answer.
    f.store("whole", Some(PRIVATE), "state", "moved").await;
    let after: Value = f.get("/search?q=a+rocket").await.json();
    assert_eq!(after["results"], json!([]));
    assert_eq!(f.get("/sessions/whole").await.status_code(), 404);

    // With both projects granted there is nothing to hide, also when asking
    // for one of them.
    f.configure(|s| s["credentials"][0]["projects"] = json!(["app", "private"]));
    let both: Value = f.get("/sessions/mixed").await.json();
    assert_eq!(both["total"], 2);
    let one: Value = f.get("/search?q=a+rocket&project=private").await.json();
    assert_eq!(one["results"][0]["record"]["text"], "rocket elsewhere");
}

/// More records than the scan reads in one step.
#[tokio::test]
async fn a_large_store_is_listed_completely() {
    let f = Fixture::new().await;
    for s in 0..600 {
        let session = format!("s{s:03}");
        let folder = if s % 3 == 0 { PRIVATE } else { APP };
        for r in 0..20 {
            let id = format!("{session}-{r}");
            f.services.session_index.add(&session, &id).await;
            let record = json!({ "kind": "state", "project_cwd": folder });
            let record = serde_json::from_value(record).unwrap();
            f.services
                .fragment_metadata
                .write()
                .await
                .insert(id, record);
        }
    }
    let (mut seen, mut cursor) = (Vec::new(), String::new());
    loop {
        let page: Value = f.get(&format!("/sessions?limit=100{cursor}")).await.json();
        assert_eq!(page["total"], 400);
        for session in page["sessions"].as_array().unwrap() {
            assert_eq!(session["records"], 20, "{session}");
            seen.push(session["session_id"].as_str().unwrap().to_string());
        }
        match page["next_cursor"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => break,
        }
    }
    let expected = (0..600).filter(|s| s % 3 != 0).map(|s| format!("s{s:03}"));
    assert_eq!(seen, expected.collect::<Vec<_>>());
}

#[tokio::test]
async fn prompts_are_not_shown_word_for_word() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket").await;
    for session in ["s1", "prompts-only"] {
        f.store(
            session,
            Some(APP),
            "initial_prompt_window",
            "rocket VERBATIM",
        )
        .await;
    }
    f.index().await;
    for path in [
        "/sessions",
        "/sessions/s1",
        "/sessions/s1?kind=initial_prompt_window",
        "/sessions/find?q=a+rocket",
        "/search?q=a+rocket",
        "/search?q=a+rocket&kind=initial_prompt_window",
    ] {
        let response = f.get(path).await;
        assert_eq!(response.status_code(), 200, "{path}");
        assert!(!response.text().contains("VERBATIM"), "{path}");
        assert!(!response.text().contains("prompts-only"), "{path}");
    }
    let listed: Value = f.get("/sessions").await.json();
    assert_eq!(listed["sessions"][0]["records"], 1);
    assert_eq!(f.get("/sessions/prompts-only").await.status_code(), 404);
}

#[tokio::test]
async fn changes_apply_to_results_even_while_the_index_is_cached() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket one").await;
    f.store("s2", Some(APP), "goal_phase", "rocket two").await;
    f.index().await;
    let search = "/search?q=rocket";
    let before: Value = f.get(search).await.json();
    assert_eq!(before["results"].as_array().unwrap().len(), 2);

    // Deleted: gone from the next answer.
    let id = &f.services.session_index.list_active("s1").await[0];
    assert!(f.services.session_index.soft_remove("s1", id).await);
    let after: Value = f.get(search).await.json();
    let results = after["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["record"]["session_id"], "s2");
    assert_eq!(f.get("/sessions/s1").await.status_code(), 404);

    // Moved to a folder that is not granted, while the index still lists it.
    let id = &f.services.session_index.list_active("s2").await[0];
    f.set(id, "project_cwd", json!(PRIVATE)).await;
    let folder_changed: Value = f.get(search).await.json();
    assert_eq!(folder_changed["results"], json!([]));
    f.set(id, "project_cwd", json!(APP)).await;
    f.set(id, "other_cwds", json!([PRIVATE])).await;
    let mixed: Value = f.get(search).await.json();
    assert_eq!(mixed["results"], json!([]));
    f.set(id, "other_cwds", json!(["/v/dev/app/src"])).await;
    let restored: Value = f.get(search).await.json();
    assert_eq!(restored["results"].as_array().unwrap().len(), 1);

    // Grant moved to another project: nothing of the old one is left.
    f.configure(|s| s["credentials"][0]["projects"] = json!(["private"]));
    let moved: Value = f.get(search).await.json();
    assert_eq!(moved["results"], json!([]));
    assert_eq!(f.get("/sessions").await.json::<Value>()["total"], 0);
}

#[tokio::test]
async fn a_search_makes_at_most_one_paid_call_and_reads_make_none() {
    let f = Fixture::new().await;
    for i in 0..60 {
        let text = format!("goal number {i}");
        f.store(&format!("s{i}"), Some(APP), "goal_phase", &text)
            .await;
    }
    f.index().await;
    // Not indexed: counted, never embedded on request.
    f.store("late", Some(APP), "goal_phase", "goal without a vector")
        .await;
    f.store("aimless", Some(APP), "state", "no goal here").await;

    let start = f.provider_calls().await;
    for path in ["/health", "/sessions", "/sessions/s1", "/coord/intents"] {
        assert_eq!(f.get(path).await.status_code(), 200);
    }
    assert_eq!(f.provider_calls().await, start, "plain reads are free");

    // Not a stored text word for word: the embedding cache would answer that.
    let found: Value = f.get("/sessions/find?q=number+7+goal").await.json();
    assert_eq!(f.provider_calls().await, start + 1);
    assert_eq!(found["sessions"][0]["session_id"], "s7");
    assert_eq!(found["ranked"], 60);
    assert_eq!(found["unindexed"], 1);
    assert_eq!(found["without_goal"], 1);

    let searched: Value = f.get("/search?q=another+question").await.json();
    assert_eq!(f.provider_calls().await, start + 2);
    assert_eq!(searched["ranked"], 60);
    assert_eq!(searched["unindexed"], 2);

    // Nothing to search: not even the query is paid for.
    let none: Value = f.get("/search?q=fresh+words&kind=nope").await.json();
    assert_eq!(none["results"], json!([]));
    assert_eq!(f.provider_calls().await, start + 2);
}

#[tokio::test]
async fn a_failing_provider_is_a_clear_error_after_one_call() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket").await;
    f.index().await;
    for (n, mode) in [402, 429, 500].into_iter().enumerate() {
        f.provider_mode.store(mode, Ordering::Relaxed);
        let start = f.provider_calls().await;
        let response = f.get(&format!("/search?q=question+{n}")).await;
        assert_eq!(response.status_code(), 503, "provider answered {mode}");
        assert!(response.text().contains("embedding provider"));
        assert_eq!(f.provider_calls().await, start + 1, "{mode} was retried");
    }
    assert_eq!(f.get("/sessions").await.status_code(), 200);
}

#[tokio::test]
async fn a_silent_provider_is_given_up_on() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket").await;
    f.index().await;
    f.provider_mode.store(1, Ordering::Relaxed);
    let started = Instant::now();
    let response = f.get("/sessions/find?q=anything").await;
    assert_eq!(response.status_code(), 503);
    assert!(started.elapsed() < Duration::from_secs(12));
}

#[tokio::test]
async fn limits_are_enforced_before_anything_is_paid() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket").await;
    f.index().await;
    f.configure(|s| s["credentials"][0]["searches_per_day"] = json!(2));
    let start = f.provider_calls().await;
    let mut statuses = Vec::new();
    for i in 0..3 {
        let response = f.get(&format!("/search?q=question+{i}")).await;
        statuses.push(response.status_code().as_u16());
    }
    assert_eq!(statuses, [200, 200, 429]);
    assert_eq!(f.provider_calls().await, start + 2);
    assert_eq!(f.get("/sessions").await.status_code(), 200);

    f.configure(|s| s["credentials"][0]["requests_per_minute"] = json!(1));
    let limited = f.get("/sessions").await;
    assert_eq!(limited.status_code(), 429);
    let wait: u64 = limited
        .header("retry-after")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait));
}

#[tokio::test]
async fn every_request_is_audited_and_no_audit_means_no_data() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket").await;
    f.index().await;
    f.get("/sessions/find?q=rocket+sk-abcdefghijklmnopqrstuvwxyz")
        .await;
    f.get("/sessions/nope").await;
    // Tokens in the wrong place, known and unknown.
    f.send(
        "GET",
        &format!("/health?token={OTHER_TOKEN}"),
        Some(OTHER_TOKEN),
    )
    .await;
    f.get(&format!("/sessions/{TOKEN}")).await;
    f.send("GET", &format!("/sessions/{OTHER_TOKEN}"), None)
        .await;

    let log = f.audit();
    assert_eq!(log.len(), 3);
    assert_eq!(log[0]["credential"], "muse");
    assert_eq!(log[0]["projects"], json!(["app"]));
    assert_eq!(log[0]["status"], 200);
    assert_eq!(log[0]["read"]["sessions"], json!(["s1"]));
    assert_eq!(log[0]["read"]["records"], 1);
    assert_eq!(log[0]["read"]["query"], "rocket [REDACTED:api_key]");
    assert_eq!(log[1]["status"], 404);
    assert_eq!(log[1]["path"], "/connector/v1/sessions/nope");
    let rejected = f.rejected();
    assert_eq!(rejected.len(), 2);
    assert_eq!(rejected[0]["status"], 401);
    assert!(rejected[0].get("credential").is_none());
    let raw = json!([log, rejected]).to_string();
    assert!(!raw.contains("cnr_"), "a token reached the log: {raw}");

    // A folder cannot be opened as the log file.
    let blocked = f.dir.path().join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    f.configure(|s| s["audit_log"] = json!(blocked));
    let response = f.get("/sessions/s1").await;
    assert_eq!(response.status_code(), 503);
    assert!(!response.text().contains("rocket"));
}

#[tokio::test]
async fn a_flood_of_bad_requests_does_not_fill_the_log() {
    let f = Fixture::new().await;
    for _ in 0..150 {
        assert_eq!(f.send("GET", "/health", None).await.status_code(), 401);
    }
    // The minute may turn over once while the loop runs.
    let written = f.rejected().len();
    assert!((60..=120).contains(&written), "{written} entries");
    // And it cannot push out the record of what was read.
    assert!(f.audit().is_empty());
    assert_eq!(f.get("/health").await.status_code(), 200);
    let last = f.audit().pop().unwrap();
    assert!(last["suppressed_rejections"].as_u64().unwrap() >= 30);
}

#[tokio::test]
async fn credentials_inside_memories_are_hidden() {
    let f = Fixture::new().await;
    let secrets = [
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "sk-abcdefghijklmnopqrstuv",
        TOKEN,
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJl",
        "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkq\n-----END PRIVATE KEY-----",
        "postgres://admin:hunter2hunter2@db.internal/x",
        "OPENAI_API_KEY=abcdef0123456789abcdef",
        "\"password\": \"correct-horse-battery\"",
        "Authorization: Bearer abcdefghijklmnop0123",
        "TELEGRAM_BOT_TOKEN=7123456789:AAHfSECRETabcdefghijklmnopqrstuvwxyz",
        "7123456789:AAHfSECRETabcdefghijklmnopqrstuvwxyz",
        r#"{\"api_key\":\"SECRET-9f8e\"}"#,
        r#"{\"client_secret\": \"GOCSPX-SECRET\"}"#,
        "DB_PASSWORD=P@ssSECRET!2026",
        "PGPASSWORD=SECRET7",
        "password=correctSECRETbattery!Staple9",
        "password: 'two SECRET words'",
        "cloudflared service install eyJhIjoiU0VDUkVUU0VDUkVU",
        "deploy --token SECRET7 now",
        "curl -u admin:SECRET7 https://x.test",
        "ya29.SECRETabcdefghijkl",
        "https://hooks.slack.com/services/T0/B0/SECRET",
        "-----BEGIN PGP PRIVATE KEY BLOCK-----\nSECRET\n-----END PGP PRIVATE KEY BLOCK-----",
        "postgres://user:p@SECRET/word@host/db",
        "SECRET_DB_URL=postgresql+asyncpg://admin:SECRET7@10.0.0.5/db",
        "password: SECRET7",
        "the password is SECRET7",
        "WLAN-Passwort: SECRET7",
        "PASSWORT=SECRET7",
        "das Kennwort lautet: SECRET7",
        "Passwörter: 'SECRET7'",
        "login --kennwort SECRET7 now",
    ];
    for (i, secret) in secrets.iter().enumerate() {
        let text = format!("note {i} before {secret} after");
        f.store("s1", Some(APP), "goal_phase", &text).await;
    }
    // Cut where the text shown ends, and where the copy of it ends: neither
    // may leave half a token. The key in front is replaced by a short label,
    // which moves the end of the copy into the part that is shown.
    let key = "-----BEGIN PRIVATE KEY-----".to_string() + &"SECRET".repeat(680);
    for (session, text) in [
        ("s2", format!("{}{TOKEN}", "x ".repeat(490))),
        (
            "s3",
            format!(
                "{key}-----END PRIVATE KEY-----{}{TOKEN}",
                "x ".repeat((1_000 + 4_096 - key.len() - 25 - 20) / 2)
            ),
        ),
    ] {
        f.store(session, Some(APP), "goal_phase", &text).await;
    }
    // Text is not the only field that leaves.
    let details = json!({
        "ts": "2026-12-01T10:00:00Z",
        "how_to_test": "curl -H 'Authorization: Bearer SECRETabcdefghijkl'",
        "files": ["/v/dev/app/SECRET_TOKEN=SECRET7"],
        "defs": { "nested": ["password=SECRET-value"] },
        "unlisted": "SECRET",
    });
    f.store_with("s4", Some(APP), "state", "metadata", details)
        .await;
    let prompt = CapturedPrompt {
        text: "use password=SECRET-value to log in",
        cwd: Some(APP),
    };
    let store = &f.services.coord_store;
    store
        .upsert_principal("session:a", PrincipalUpsert::default())
        .unwrap();
    store
        .upsert_intent("session:a", prompt, &[0.1, 0.2], chrono::Utc::now())
        .unwrap();
    f.index().await;

    let detail = f.get("/sessions/s1").await.text();
    assert_eq!(
        detail.matches("[REDACTED:").count(),
        secrets.len(),
        "{detail}"
    );
    for i in 0..secrets.len() {
        assert!(detail.contains(&format!("note {i} before")), "{i}");
    }
    let listed = f.get("/sessions").await.text();
    let found = f.get("/search?q=note+before+after&limit=50").await.text();
    let metadata = f.get("/sessions/s4").await.text();
    assert_eq!(metadata.matches("[REDACTED:").count(), 3, "{metadata}");
    let intents = f.get("/coord/intents").await.text();
    assert!(intents.contains("log in"), "{intents}");
    for body in [&detail, &listed, &found, &metadata, &intents] {
        for secret in [
            "SECRET7",
            "SECRETa",
            "SECRET-",
            "SECRETb",
            "SECRET!",
            "SECRETS",
            "SECRET/",
            " SECRET",
            "GOCSPX",
            "ghp_",
            "sk-abc",
            "cnr_",
            "eyJ",
            "MIIEv",
            "hunter2",
            "abcdef01",
            "horse",
            "ghijklmnop",
        ] {
            assert!(!body.contains(secret), "{secret} leaked: {body}");
        }
    }
    // Ordinary sentences about passwords survive.
    let harmless = "reset the password, count tokens, MAX_TOKENS=4096";
    f.store("s5", Some(APP), "state", harmless).await;
    let plain: Value = f.get("/sessions/s5").await.json();
    assert_eq!(plain["records"][0]["text"], harmless);
    // Metadata that is not on the list stays inside.
    assert!(!detail.contains("transcript"), "{detail}");
}

#[tokio::test]
async fn pages_cover_every_session_once() {
    let f = Fixture::new().await;
    for i in 0..7 {
        // Pairs share a timestamp, so the page border falls inside a tie. In
        // milliseconds the second and third pass the credit card check.
        let ts = [
            "2026-12-01T10:00:00Z",
            "2026-12-01T10:00:03Z",
            "2026-12-07T10:00:00Z",
            "2026-12-08T10:00:00Z",
        ][i / 2];
        f.store_at(&format!("s{i}"), Some(APP), "goal_phase", "goal", ts)
            .await;
    }
    let (mut seen, mut cursor) = (Vec::new(), String::new());
    loop {
        let page: Value = f.get(&format!("/sessions?limit=1{cursor}")).await.json();
        assert_eq!(page["total"], 7);
        for session in page["sessions"].as_array().unwrap() {
            seen.push(session["session_id"].as_str().unwrap().to_string());
        }
        match page["next_cursor"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => break,
        }
    }
    assert_eq!(seen, ["s6", "s4", "s5", "s2", "s3", "s0", "s1"]);

    let recent: Value = f.get("/sessions?since=2026-12-03T00:00:00Z").await.json();
    assert_eq!(recent["total"], 3);

    for i in 0..5 {
        let ts = format!("2026-12-01T10:00:0{i}Z");
        f.store_at("long", Some(APP), "state", &format!("step {i}"), &ts)
            .await;
    }
    let first: Value = f.get("/sessions/long?limit=3").await.json();
    assert_eq!(first["records"][0]["text"], "step 0");
    assert_eq!(first["next_offset"], 3);
    let rest: Value = f.get("/sessions/long?limit=3&offset=3").await.json();
    assert_eq!(rest["records"].as_array().unwrap().len(), 2);
    assert_eq!(rest["next_offset"], Value::Null);
}

#[tokio::test]
async fn bad_parameters_are_errors_not_guesses() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "goal").await;
    let long = "a".repeat(513);
    for query in [
        "/sessions?projct=app",
        "/sessions?limit=0",
        "/sessions?limit=101",
        "/sessions?limit=x",
        "/sessions?since=yesterday",
        "/sessions?since=99999999999d",
        "/sessions?since=7%C3%A9",
        "/sessions?cursor=junk",
        "/sessions?cursor=x~app~s1",
        "/sessions?cursor=7b7d",
        "/sessions/%FF",
        "/sessions/find",
        "/sessions/find?q=",
        "/search?q=%20",
        &format!("/search?q={long}"),
        "/health?x=1",
    ] {
        let response = f.get(query).await;
        assert_eq!(response.status_code(), 400, "{query}");
        assert!(response.json::<Value>()["error"].is_string(), "{query}");
    }
    assert_eq!(f.provider_calls().await, 0);
}

/// `since` is about the session: a goal stated earlier, or a title without a
/// time, still says what a recently active session is about.
#[tokio::test]
async fn recent_sessions_are_found_by_an_older_goal() {
    let f = Fixture::new().await;
    f.store_at(
        "s1",
        Some(APP),
        "goal_phase",
        "rocket",
        "2026-11-01T00:00:00Z",
    )
    .await;
    f.store_at("s1", Some(APP), "state", "busy", "2026-12-10T00:00:00Z")
        .await;
    f.store_with("s2", Some(APP), "session_title", "rocket title", json!({}))
        .await;
    f.store_at("s2", Some(APP), "state", "busy", "2026-12-10T00:00:00Z")
        .await;
    f.store_at(
        "old",
        Some(APP),
        "goal_phase",
        "rocket",
        "2026-11-01T00:00:00Z",
    )
    .await;
    f.index().await;
    let found: Value = f
        .get("/sessions/find?q=a+rocket&since=2026-12-01T00:00:00Z")
        .await
        .json();
    let mut ids: Vec<&str> = found["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["s1", "s2"]);
    assert_eq!(found["without_goal"], 0);
}

#[tokio::test]
async fn an_intent_belongs_to_the_folder_it_was_typed_in() {
    let f = Fixture::new().await;
    let store = &f.services.coord_store;
    let type_in = |id: &str, cwd: Option<&str>, text: &str, vector: [f32; 2]| {
        // What a turn does: the agent's folder is updated, then its intent.
        let agent = PrincipalUpsert {
            cwd: cwd.map(str::to_string),
            ..PrincipalUpsert::default()
        };
        store.upsert_principal(id, agent).unwrap();
        let prompt = CapturedPrompt { text, cwd };
        store
            .upsert_intent_blended(id, prompt, &vector, chrono::Utc::now(), 0.3, 3600)
            .unwrap();
    };
    type_in("session:a", Some(APP), "in the app", [1.0, 0.0]);
    type_in("session:b", Some(PRIVATE), "in private", [1.0, 0.0]);
    type_in("session:c", None, "nowhere", [1.0, 0.0]);
    // Moved to the app and changed the subject: the store keeps the old text,
    // which is still private.
    type_in("session:d", Some(PRIVATE), "in private", [1.0, 0.0]);
    type_in("session:d", Some(APP), "a new subject", [0.0, 1.0]);
    // Same subject: the new text replaces the old one.
    type_in("session:e", Some(PRIVATE), "in private", [1.0, 0.0]);
    type_in("session:e", Some(APP), "now in the app", [1.0, 0.1]);
    // Moved without a new prompt.
    let moved = PrincipalUpsert {
        cwd: Some(APP.to_string()),
        ..PrincipalUpsert::default()
    };
    store.upsert_principal("session:b", moved).unwrap();

    let body: Value = f.get("/coord/intents").await.json();
    let mut shown: Vec<(&str, &str)> = body["intents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["principal_id"].as_str().unwrap(),
                i["text"].as_str().unwrap(),
            )
        })
        .collect();
    shown.sort_unstable();
    assert_eq!(
        shown,
        [("session:a", "in the app"), ("session:e", "now in the app")]
    );
}

/// The whole way in: a transcript that visits a private folder.
#[tokio::test]
async fn a_transcript_that_touched_a_private_folder_stays_inside() {
    let f = Fixture::new().await;
    let event = |cwd: &str, text: &str| {
        json!({
            "type": "user", "timestamp": "2026-12-01T10:00:00Z", "sessionId": "s1", "cwd": cwd,
            "message": { "role": "user", "content": text },
        })
        .to_string()
    };
    let sink = ServicesSink::new(f.services.clone());
    for (session, folders) in [
        ("clean", [APP, "/v/dev/app/src"]),
        ("mixed", [PRIVATE, APP]),
    ] {
        let title = json!({ "type": "ai-title", "aiTitle": "Rocket work", "sessionId": "s1" });
        let transcript = folders
            .map(|cwd| event(cwd, "please change the rocket"))
            .join("\n")
            + "\n"
            + &title.to_string();
        let (events, _) = parse_session_string(&transcript);
        let records = extract_memories(&events, session, APP);
        sink.store_batch(&records).await.unwrap();
        assert_eq!(f.services.session_index.list_active(session).await.len(), 2);
    }
    // The title, but not the prompts it was made from.
    let clean = f.get("/sessions/clean").await;
    assert_eq!(clean.json::<Value>()["total"], 1);
    assert!(clean.text().contains("Rocket work"));
    assert!(!clean.text().contains("please change"));
    assert_eq!(f.get("/sessions/mixed").await.status_code(), 404);
    let listed: Value = f.get("/sessions").await.json();
    assert_eq!(listed["total"], 1);
}

/// Over a real socket, with the settings file deciding the address.
#[tokio::test]
async fn it_serves_real_http_and_only_on_loopback() {
    let f = Fixture::new().await;
    let file = f.dir.path().join("c.json");
    let address = connector::serve(f.services.clone(), file.clone())
        .await
        .unwrap();
    assert!(address.ip().is_loopback());
    let client = reqwest::Client::new();
    let url = format!("http://{address}/connector/v1/health");
    let request = || client.get(&url).header("host", HOST);
    let response = request().bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(response.headers().contains_key("x-request-id"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["access"], "read-only");
    assert_eq!(body["projects"], json!(["app"]));
    assert_eq!(request().send().await.unwrap().status(), 401);

    f.configure(|s| s["listen"] = json!("0.0.0.0:0"));
    let refused = connector::serve(f.services.clone(), file.clone()).await;
    assert!(refused.unwrap_err().contains("loopback"));

    // Correcting the file is enough, without a restart.
    let waiting = tokio::spawn(connector::serve_when_possible(f.services.clone(), file));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    f.configure(|_| {});
    let address = tokio::time::timeout(Duration::from_secs(15), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(address.ip().is_loopback());
}

/// A client that hangs up during a paid search still leaves its trace.
#[tokio::test]
async fn hanging_up_does_not_avoid_the_audit_log() {
    let f = Fixture::new().await;
    f.store("s1", Some(APP), "goal_phase", "rocket").await;
    f.index().await;
    let address = connector::serve(f.services.clone(), f.dir.path().join("c.json"))
        .await
        .unwrap();
    f.provider_mode.store(1, Ordering::Relaxed);
    let start = f.provider_calls().await;
    let gave_up = reqwest::Client::new()
        .get(format!("http://{address}/connector/v1/search?q=anything"))
        .header("host", HOST)
        .bearer_auth(TOKEN)
        .timeout(Duration::from_secs(1))
        .send()
        .await;
    assert!(gave_up.unwrap_err().is_timeout());
    assert_eq!(f.provider_calls().await, start + 1);
    let started = Instant::now();
    while f.audit().is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no audit entry"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(f.audit()[0]["path"], "/connector/v1/search");
}
