//! A Kubernetes API that keeps sandbox pods in memory, for tests that go
//! through [`Sandboxes`]: a pod creation takes a while, as a real one does.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as UrlPath, State};
use axum::routing::get;
use axum::{Json, Router};
use reqwest::StatusCode;
use serde_json::{json, Value};

use rbe_kube::Kube;
use rbe_sandbox::sandbox::{SandboxConfig, SandboxRequest, Sandboxes};

/// The pods, and the names of those patched as cancelled.
#[derive(Default)]
pub struct Pods(pub Mutex<Vec<Value>>, pub Mutex<Vec<String>>);

/// [`Sandboxes`] allowing `max` at once over a fake API, and its pods;
/// `dir` holds the pod template and the token.
pub async fn sandboxes(dir: &std::path::Path, max: usize, open: bool) -> (Sandboxes, Arc<Pods>) {
    async fn list(State(pods): State<Arc<Pods>>) -> Json<Value> {
        Json(json!({"items": *pods.0.lock().unwrap()}))
    }
    async fn create(
        State(pods): State<Arc<Pods>>,
        Json(mut pod): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut all = pods.0.lock().unwrap();
        pod["metadata"]["name"] = json!(format!("ferris-sandbox-{}", all.len()));
        all.push(pod.clone());
        (StatusCode::CREATED, Json(pod))
    }
    async fn one(
        State(pods): State<Arc<Pods>>,
        UrlPath(name): UrlPath<String>,
    ) -> (StatusCode, Json<Value>) {
        match pods
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|p| p["metadata"]["name"] == name.as_str())
        {
            Some(pod) => (StatusCode::OK, Json(pod.clone())),
            None => (StatusCode::NOT_FOUND, Json(Value::Null)),
        }
    }
    async fn remove(State(pods): State<Arc<Pods>>, UrlPath(name): UrlPath<String>) -> StatusCode {
        pods.0
            .lock()
            .unwrap()
            .retain(|p| p["metadata"]["name"] != name.as_str());
        StatusCode::OK
    }
    async fn patch(
        State(pods): State<Arc<Pods>>,
        UrlPath(name): UrlPath<String>,
        body: String,
    ) -> Json<Value> {
        assert!(body.contains("ferrisrbe.dev/cancelled"), "{body}");
        pods.1.lock().unwrap().push(name);
        Json(Value::Null)
    }
    async fn log(UrlPath(name): UrlPath<String>) -> String {
        format!("log of {name}")
    }
    let pods = Arc::new(Pods::default());
    let app = Router::new()
        .route("/api/v1/namespaces/gitlab/pods", get(list).post(create))
        .route(
            "/api/v1/namespaces/gitlab/pods/{name}",
            get(one).patch(patch).delete(remove),
        )
        .route("/api/v1/namespaces/gitlab/pods/{name}/log", get(log))
        .with_state(pods.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let template = dir.join("pod.json");
    std::fs::write(&template, serde_json::to_vec(&pod_template()).unwrap()).unwrap();
    let token = dir.join("token");
    std::fs::write(&token, "token").unwrap();
    let config = SandboxConfig {
        namespace: "gitlab".into(),
        template,
        max,
        default_ttl: Duration::from_secs(3600),
        max_ttl: Duration::from_secs(4 * 3600),
        port: 4096,
        run_retention: Duration::from_secs(600),
        open,
        run_placement: None,
    };
    (Sandboxes::new(config, Kube::at(base, token)), pods)
}

pub fn pod_template() -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"labels": {"app": "ferris-sandbox"}},
        "spec": {"containers": [{"name": "sandbox", "args": ["/bin/bash"]}]}
    })
}

pub fn request(run: &str) -> SandboxRequest {
    SandboxRequest {
        job: "quality:build".into(),
        repo: "https://git.example.com/acme/monorepo".into(),
        git_ref: "main".into(),
        run_id: run.into(),
        ttl_secs: None,
        command: None,
        git_url: None,
    }
}
