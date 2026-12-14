//! Model catalog downloads against a local stand-in for GitHub.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use kory_router::candidate::BUILTIN_PROVIDERS;
use kory_router::model_catalog::{self, REFRESH_EVERY, Snapshot, Source};
use serde_yaml::Value;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Default)]
struct Fixture {
    files: HashMap<String, String>,
    committed: String,
    /// Every request: path, `ref` query, authorization header.
    requests: Vec<(String, Option<String>, Option<String>)>,
}

type FixtureState = Arc<Mutex<Fixture>>;

async fn head(
    State(fixture): State<FixtureState>,
    headers: HeaderMap,
) -> axum::Json<serde_json::Value> {
    let mut fixture = fixture.lock().unwrap();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    fixture.requests.push(("commits/main".into(), None, auth));
    axum::Json(serde_json::json!({
        "sha": COMMIT,
        "commit": {"committer": {"date": fixture.committed}},
    }))
}

async fn contents(
    State(fixture): State<FixtureState>,
    UrlPath(file): UrlPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<String, StatusCode> {
    let mut fixture = fixture.lock().unwrap();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    fixture
        .requests
        .push((file.clone(), query.get("ref").cloned(), auth));
    let name = file.strip_suffix(".yaml").ok_or(StatusCode::NOT_FOUND)?;
    fixture
        .files
        .get(name)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)
}

async fn serve(fixture: FixtureState) -> String {
    let app = axum::Router::new()
        .route("/repos/hickoryai/kory-cli/commits/main", get(head))
        .route(
            "/repos/hickoryai/kory-cli/contents/crates/kory-router/data/providers/{file}",
            get(contents),
        )
        .with_state(fixture);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn source(api: &str, token: Option<&str>) -> Source {
    Source {
        api: api.to_string(),
        repository: model_catalog::REPOSITORY.to_string(),
        branch: model_catalog::BRANCH.to_string(),
        token: token.map(str::to_string),
    }
}

/// The built-in provider files, codex with a GPT-6.4 Astra row (6.2 Astra's numbers).
fn files_with_a_new_astra() -> HashMap<String, String> {
    let mut files: HashMap<String, String> = BUILTIN_PROVIDERS
        .iter()
        .map(|(name, text)| (name.to_string(), text.to_string()))
        .collect();
    let mut codex: Value = serde_yaml::from_str(&files["codex"]).unwrap();
    let astra = codex["models"]["astra"].as_sequence_mut().unwrap();
    let mut newer = astra
        .iter()
        .find(|row| row["id"] == Value::from("gpt-6.2-astra"))
        .unwrap()
        .clone();
    newer["id"] = "gpt-6.4-astra".into();
    newer["version"] = 6.4.into();
    newer["display_name"] = "GPT-6.4 Astra".into();
    astra.insert(0, newer);
    files.insert("codex".into(), serde_yaml::to_string(&codex).unwrap());
    files
}

fn fixture(files: HashMap<String, String>) -> FixtureState {
    Arc::new(Mutex::new(Fixture {
        files,
        committed: "2099-01-01T00:00:00Z".into(),
        requests: Vec::new(),
    }))
}

#[tokio::test]
async fn a_download_reads_every_provider_file_at_the_head_commit() {
    let fixture = fixture(files_with_a_new_astra());
    let api = serve(fixture.clone()).await;

    let snapshot = model_catalog::fetch(&source(&api, Some("t0k")), None, 1_000)
        .await
        .unwrap();
    assert_eq!(snapshot.commit, COMMIT);
    assert_eq!(
        snapshot.committed_at,
        chrono::DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z")
            .unwrap()
            .timestamp()
    );
    assert_eq!(snapshot.fetched_at, 1_000);
    assert_eq!(snapshot.files.len(), BUILTIN_PROVIDERS.len());
    assert!(snapshot.files["codex"].contains("gpt-6.4-astra"));
    {
        let fixture = fixture.lock().unwrap();
        assert_eq!(fixture.requests.len(), 1 + BUILTIN_PROVIDERS.len());
        for (path, reference, auth) in &fixture.requests {
            assert_eq!(auth.as_deref(), Some("Bearer t0k"), "{path}");
            if path != "commits/main" {
                assert_eq!(reference.as_deref(), Some(COMMIT), "{path}");
            }
        }
    }

    let again = model_catalog::fetch(&source(&api, None), Some(&snapshot), 2_000)
        .await
        .unwrap();
    assert_eq!(again.files, snapshot.files);
    assert_eq!(again.fetched_at, 2_000);
    let fixture_now = fixture.lock().unwrap();
    assert_eq!(
        fixture_now.requests.len(),
        2 + BUILTIN_PROVIDERS.len(),
        "an unchanged head reads no file"
    );
    assert_eq!(
        fixture_now.requests.last().unwrap().2,
        None,
        "no token, no header"
    );
}

#[tokio::test]
async fn a_download_missing_any_file_fails_whole() {
    let mut files = files_with_a_new_astra();
    files.remove("grok");
    let api = serve(fixture(files)).await;
    let err = model_catalog::fetch(&source(&api, None), None, 0)
        .await
        .unwrap_err();
    assert!(err.contains("grok.yaml"), "{err}");
    assert!(err.contains("404"), "{err}");
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_last_good_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model-catalog.json");
    let good = Snapshot {
        commit: "f".repeat(40),
        committed_at: 1,
        fetched_at: 0,
        files: Default::default(),
    };
    std::fs::write(&path, serde_json::to_string(&good).unwrap()).unwrap();
    let mut files = files_with_a_new_astra();
    files.remove("kimi");
    let api = serve(fixture(files)).await;
    assert!(
        model_catalog::refresh_cache(&path, &source(&api, None), REFRESH_EVERY.as_secs() as i64)
            .await
            .is_err()
    );
    assert_eq!(model_catalog::load_cache(&path), Some(good));
}
