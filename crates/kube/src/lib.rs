//! Minimal in-cluster Kubernetes API client, and what its users read from
//! the pod they run in: their namespace and the templates mounted in it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::Value;

const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The namespace of the pod's service account.
pub fn service_account_namespace() -> std::io::Result<String> {
    let namespace = std::fs::read_to_string(format!("{SERVICE_ACCOUNT_DIR}/namespace"))?;
    Ok(namespace.trim().to_string())
}

/// `POD_NAMESPACE`, or [`service_account_namespace`] when it is unset or empty.
pub fn namespace() -> std::io::Result<String> {
    match rbe_core::env::non_empty("POD_NAMESPACE") {
        Some(namespace) => Ok(namespace),
        None => service_account_namespace(),
    }
}

/// The template at `path`, a `v1` Pod with a container.
pub fn read_pod_template(path: &Path) -> anyhow::Result<Value> {
    read_template(path, "Pod", "/spec/containers/0")
}

/// The template at `path`, a `batch/v1` Job with a container.
pub fn read_job_template(path: &Path) -> anyhow::Result<Value> {
    read_template(path, "Job", "/spec/template/spec/containers/0")
}

fn read_template(path: &Path, kind: &str, container: &str) -> anyhow::Result<Value> {
    let template: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    anyhow::ensure!(
        template.pointer(container).is_some_and(Value::is_object),
        "{} is not a {kind} with a container",
        path.display()
    );
    Ok(template)
}

/// Minimal in-cluster Kubernetes API client.
pub struct Kube {
    http: reqwest::Client,
    base: String,
    token: PathBuf,
}

impl Kube {
    pub fn in_cluster() -> anyhow::Result<Self> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let ca = std::fs::read(format!("{SERVICE_ACCOUNT_DIR}/ca.crt"))?;
        let http = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(&ca)?)
            .timeout(Duration::from_secs(5))
            .build()?;
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        Ok(Self {
            http,
            base: format!("https://{host}:{port}"),
            token: PathBuf::from(format!("{SERVICE_ACCOUNT_DIR}/token")),
        })
    }

    /// A client of the API server at `base` that sends the token in the
    /// file `token`.
    pub fn at(base: String, token: PathBuf) -> Self {
        Self {
            http: reqwest::Client::new(),
            base,
            token,
        }
    }

    /// The projected token rotates, so it is read on every call.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<(&'static str, Value)>,
    ) -> anyhow::Result<(StatusCode, Value)> {
        let token = tokio::fs::read_to_string(&self.token).await?;
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token.trim());
        if let Some((content_type, body)) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(body.to_string());
        }
        let response = request.send().await?;
        let status = response.status();
        let body = response.bytes().await.unwrap_or_default();
        let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        Ok((status, value))
    }

    /// `GET path` for an endpoint that answers plain text, such as a pod's log.
    pub async fn text(&self, path: &str) -> anyhow::Result<(StatusCode, String)> {
        let token = tokio::fs::read_to_string(&self.token).await?;
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(token.trim())
            .send()
            .await?;
        let status = response.status();
        Ok((status, response.text().await.unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(json: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("template.json");
        std::fs::write(&path, json).unwrap();
        (dir, path)
    }

    #[test]
    fn a_template_must_hold_a_container_where_its_kind_puts_it() {
        let (_dir, pod) = template(r#"{"spec":{"containers":[{"name":"main"}]}}"#);
        assert!(read_pod_template(&pod).is_ok());
        assert!(read_job_template(&pod)
            .unwrap_err()
            .to_string()
            .ends_with("is not a Job with a container"));

        let (_dir, job) =
            template(r#"{"spec":{"template":{"spec":{"containers":[{"name":"main"}]}}}}"#);
        assert!(read_job_template(&job).is_ok());
        assert!(read_pod_template(&job).is_err());

        let (_dir, empty) = template(r#"{"spec":{"containers":[]}}"#);
        assert!(read_pod_template(&empty).is_err());
    }
}
