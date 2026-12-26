//! `GET /api/v1/sessions/by-intent` against a counting fake embedding provider.
//!
//! The endpoint once embedded every session's intent text on request, which on
//! the production substrate meant thousands of paid calls per query. These
//! tests pin the replacement's contract: one request makes at most one
//! provider call, whatever the substrate holds and however the provider fails.
//!
//! The provider is a local `wiremock` server and the API key is a literal dummy,
//! so a real key in the environment is never used.

use axum_test::TestServer;
use contextnest::api::{create_simple_app, tools::restore_sidecars_bulk};
use contextnest::config::{EmbeddingModelType, EmbeddingServicesConfig};
use contextnest::ingest::claude_code::{MemoryKind, MemoryRecord, ServicesSink, Sink};
use contextnest::services::{checkpoint, consolidation::drain_for_test, ContextNestServices};
use contextnest::Config;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

const DIM: usize = 64;

#[derive(Clone, Copy)]
enum Mode {
    Answer,
    OutOfCredit,
    RateLimited,
    Hang,
}

/// Bag-of-words vectors: texts that share words are similar, so ranking is
/// meaningful without a real model.
struct FakeProvider(Arc<Mutex<Mode>>);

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
        let mode = *self.0.lock().unwrap();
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
        match mode {
            Mode::Answer => ok,
            Mode::OutOfCredit => ResponseTemplate::new(402)
                .set_body_string("You need positive balance to use inference"),
            Mode::RateLimited => ResponseTemplate::new(429).set_body_string("Too many requests"),
            Mode::Hang => ok.set_delay(Duration::from_secs(60)),
        }
    }
}

struct Fixture {
    provider: MockServer,
    mode: Arc<Mutex<Mode>>,
    services: ContextNestServices,
    server: TestServer,
}

fn config(provider_url: &str) -> Config {
    let mut embedding = EmbeddingServicesConfig::default();
    let model = embedding.models.values_mut().next().unwrap();
    model.model_type = EmbeddingModelType::OpenAI;
    model.dimensions = DIM;
    embedding.dimensions = DIM;
    embedding.base_url = Some(provider_url.to_string());
    embedding.api_key = Some("test-key".to_string());
    let mut config = Config::default();
    config.services.embedding = Some(embedding);
    config
}

async fn store(
    services: &ContextNestServices,
    session: &str,
    kind: MemoryKind,
    text: &str,
    ts: &str,
) {
    let name = match kind {
        MemoryKind::Domain => "domain",
        MemoryKind::GoalPhase => "goal_phase",
        MemoryKind::State => "state",
        _ => unreachable!("not used by these tests"),
    };
    let mut record = MemoryRecord::new(kind, text.to_string(), session.to_string());
    record.metadata.insert("kind".into(), json!(name));
    record.metadata.insert("ts".into(), json!(ts));
    ServicesSink::new(services.clone())
        .store(&record)
        .await
        .unwrap();
}

impl Fixture {
    async fn new() -> Self {
        let provider = MockServer::start().await;
        let mode = Arc::new(Mutex::new(Mode::Answer));
        Mock::given(method("POST"))
            .respond_with(FakeProvider(mode.clone()))
            .mount(&provider)
            .await;
        let services = ContextNestServices::new(config(&provider.uri()))
            .await
            .unwrap();
        let app = create_simple_app(services.clone()).await.unwrap();
        let server = TestServer::new(app).unwrap();
        Self {
            provider,
            mode,
            services,
            server,
        }
    }

    async fn store(&self, session: &str, kind: MemoryKind, text: &str, ts: &str) {
        store(&self.services, session, kind, text, ts).await;
    }

    async fn index(&self) {
        drain_for_test(&self.services, &self.services.consolidation_queue, 4).await;
    }

    async fn calls(&self) -> usize {
        self.provider.received_requests().await.unwrap().len()
    }

    /// Run one query; return status, body and how many provider calls it made.
    async fn query(&self, params: &str) -> (u16, Value, usize) {
        let before = self.calls().await;
        let response = self
            .server
            .get(&format!("/api/v1/sessions/by-intent?{params}"))
            .await;
        let status = response.status_code().as_u16();
        let body = serde_json::from_str(&response.text()).unwrap_or(Value::Null);
        (status, body, self.calls().await - before)
    }
}

fn session_ids(body: &Value) -> Vec<&str> {
    body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["session_id"].as_str().unwrap())
        .collect()
}

const T1: &str = "2026-12-01T00:00:00Z";
const T2: &str = "2026-12-02T00:00:00Z";

#[tokio::test]
async fn one_request_makes_at_most_one_provider_call() {
    let f = Fixture::new().await;
    for i in 0..60 {
        let goal = format!("goal number{i} subject{i}");
        f.store(&format!("s{i}"), MemoryKind::GoalPhase, &goal, T1)
            .await;
    }
    f.index().await;

    let (status, body, calls) = f.query("q=subject7+number7&top_k=5").await;
    assert_eq!((status, calls), (200, 1), "a new query costs one call");
    assert_eq!(session_ids(&body)[0], "s7");
    assert_eq!(body["considered"], 60);
    assert_eq!(body["hits"].as_array().unwrap().len(), 5);

    let (status, repeat, calls) = f.query("q=subject7+number7&top_k=5").await;
    assert_eq!((status, calls), (200, 0), "a repeated query costs none");
    assert_eq!(repeat, body);
}

#[tokio::test]
async fn sessions_without_a_vector_are_counted_and_never_embedded() {
    let f = Fixture::new().await;
    f.store("indexed", MemoryKind::GoalPhase, "ship the parser", T1)
        .await;
    f.index().await;
    for i in 0..20 {
        f.store(&format!("late{i}"), MemoryKind::GoalPhase, "waiting", T1)
            .await;
    }
    f.store("stateonly", MemoryKind::State, "half done", T1)
        .await;

    let (status, body, calls) = f.query("q=parser").await;
    assert_eq!((status, calls), (200, 1));
    assert_eq!(session_ids(&body), ["indexed"]);
    assert_eq!(body["considered"], 1);
    assert_eq!(body["unindexed"], 20);
    assert_eq!(body["without_goal"], 1);
}

#[tokio::test]
async fn provider_refusals_fail_clearly_after_one_call() {
    let f = Fixture::new().await;
    for i in 0..10 {
        f.store(&format!("s{i}"), MemoryKind::GoalPhase, "some goal", T1)
            .await;
    }
    f.index().await;
    let (status, _, _) = f.query("q=known").await;
    assert_eq!(status, 200);

    for (mode, q) in [(Mode::OutOfCredit, "q=new"), (Mode::RateLimited, "q=newer")] {
        *f.mode.lock().unwrap() = mode;
        let (status, body, calls) = f.query(q).await;
        assert_eq!((status, calls), (503, 1));
        assert!(body["error"].as_str().unwrap().contains("provider"));
        // A query embedded earlier needs no provider, so it still works.
        let (status, body, calls) = f.query("q=known").await;
        assert_eq!((status, calls), (200, 0));
        assert_eq!(body["considered"], 10);
    }
}

#[tokio::test]
async fn a_silent_provider_fails_within_the_time_limit() {
    let f = Fixture::new().await;
    f.store("s", MemoryKind::GoalPhase, "some goal", T1).await;
    f.index().await;
    *f.mode.lock().unwrap() = Mode::Hang;

    let start = Instant::now();
    let (status, body, calls) = f.query("q=anything").await;
    assert_eq!((status, calls), (503, 1));
    assert!(body["error"].as_str().unwrap().contains("provider"));
    assert!(
        start.elapsed() < Duration::from_secs(12),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn a_session_is_found_by_an_earlier_goal_and_listed_once() {
    let f = Fixture::new().await;
    f.store("s", MemoryKind::GoalPhase, "compare raven modules", T1)
        .await;
    f.store("s", MemoryKind::GoalPhase, "publish release notes", T2)
        .await;
    f.index().await;

    let (_, body, _) = f.query("q=raven+modules").await;
    assert_eq!(session_ids(&body), ["s"]);
    assert_eq!(body["hits"][0]["intent_text"], "compare raven modules");
}

#[tokio::test]
async fn domain_filter_uses_the_latest_domain_and_deleted_goals_are_ignored() {
    let f = Fixture::new().await;
    for (session, old, new) in [("a", "backend", "research"), ("b", "research", "backend")] {
        f.store(session, MemoryKind::Domain, old, T1).await;
        f.store(session, MemoryKind::Domain, new, T2).await;
        let goal = format!("study topic {session}");
        f.store(session, MemoryKind::GoalPhase, &goal, T1).await;
    }
    f.store("gone", MemoryKind::GoalPhase, "study topic gone", T1)
        .await;
    f.index().await;
    for id in f.services.session_index.list_active("gone").await {
        f.services.session_index.soft_remove("gone", &id).await;
    }

    let (_, body, _) = f.query("q=topic&domain=RESEARCH").await;
    assert_eq!(session_ids(&body), ["a"]);
    assert_eq!(body["hits"][0]["domain"], "research");
    let (_, body, _) = f.query("q=topic").await;
    let mut all = session_ids(&body);
    all.sort_unstable();
    assert_eq!(all, ["a", "b"]);
}

#[tokio::test]
async fn stored_vectors_survive_a_restart_without_new_calls() {
    let f = Fixture::new().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canonical.sqlite");

    // The first run has no web app: its sweeper task would outlive the drop
    // below and keep the checkpoint locked.
    let first = ContextNestServices::new(config(&f.provider.uri()))
        .await
        .unwrap();
    checkpoint::bootstrap(&first, &path).await.unwrap();
    for i in 0..10 {
        let goal = format!("goal number{i}");
        store(&first, &format!("s{i}"), MemoryKind::GoalPhase, &goal, T1).await;
    }
    drain_for_test(&first, &first.consolidation_queue, 4).await;
    let texts = first.fragment_texts.read().await.clone();
    let metadata = first.fragment_metadata.read().await.clone();
    let rows = first
        .session_index
        .active_fragments_session_map()
        .await
        .into_iter()
        .map(|(id, session)| {
            let (text, meta) = (texts[&id].clone(), metadata[&id].clone());
            (id, session, text, meta)
        })
        .collect();
    drop(first);

    // What startup does: the input WAL replays, then the checkpoint restores.
    restore_sidecars_bulk(&f.services, rows).await;
    checkpoint::bootstrap(&f.services, &path).await.unwrap();

    let (status, body, calls) = f.query("q=number3").await;
    assert_eq!((status, calls), (200, 1), "only the query is embedded");
    assert_eq!(session_ids(&body)[0], "s3");
    assert_eq!(
        (&body["considered"], &body["unindexed"]),
        (&json!(10), &json!(0))
    );
}
