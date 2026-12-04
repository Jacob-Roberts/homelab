//! Hooks that make a consumer pick up a new token value.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use jiff::Timestamp;
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::{Instant, sleep};

use crate::{config::ReloadSpec, infisical::SecretStore};

#[async_trait]
pub trait Reloader: Send + Sync {
    fn describe(&self) -> String;
    async fn reload(&self, token: &str) -> Result<()>;
}

#[async_trait]
pub trait ReloaderFactory: Send + Sync {
    async fn build(&self, spec: &ReloadSpec) -> Result<Box<dyn Reloader>>;
}

/// Calls `check` every `every` until it returns `Ok(true)` or `timeout`
/// passes. The last error, if any, is reported on timeout.
pub async fn poll<F, Fut>(timeout: Duration, every: Duration, mut check: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        let last_err = match check().await {
            Ok(true) => return Ok(()),
            Ok(false) => None,
            Err(e) => Some(e),
        };
        if Instant::now() + every > deadline {
            return Err(match last_err {
                Some(e) => e.context(format!("timed out after {timeout:?}")),
                None => anyhow!("timed out after {timeout:?}"),
            });
        }
        sleep(every).await;
    }
}

async fn body_snippet(resp: reqwest::Response) -> String {
    let text = resp.text().await.unwrap_or_default();
    text.chars().take(512).collect::<String>().trim().to_owned()
}

pub struct DefaultReloaders {
    secrets: Arc<dyn SecretStore>,
    kube: Mutex<Option<Arc<KubeClient>>>,
}

impl DefaultReloaders {
    pub fn new(secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            secrets,
            kube: Mutex::new(None),
        }
    }

    fn kube(&self) -> Result<Arc<KubeClient>> {
        let mut guard = self.kube.lock().expect("kube client lock");
        if let Some(k) = guard.as_ref() {
            return Ok(k.clone());
        }
        let k = Arc::new(KubeClient::in_cluster()?);
        *guard = Some(k.clone());
        Ok(k)
    }

    async fn secret(&self, r: &crate::config::SecretRef) -> Result<String> {
        self.secrets
            .get(r)
            .await?
            .ok_or_else(|| anyhow!("secret {r} does not exist"))
    }
}

#[async_trait]
impl ReloaderFactory for DefaultReloaders {
    async fn build(&self, spec: &ReloadSpec) -> Result<Box<dyn Reloader>> {
        Ok(match spec {
            ReloadSpec::K8sSecret {
                namespace,
                secret,
                secret_key,
                timeout,
            } => Box::new(K8sSecretWait {
                kube: self.kube()?,
                namespace: namespace.clone(),
                name: secret.clone(),
                key: secret_key.clone(),
                timeout: timeout.unwrap_or(Duration::from_secs(600)),
            }),
            ReloadSpec::K8sRollout {
                namespace,
                deployment,
                timeout,
            } => Box::new(K8sRollout {
                kube: self.kube()?,
                namespace: namespace.clone(),
                name: deployment.clone(),
                timeout: timeout.unwrap_or(Duration::from_secs(600)),
            }),
            ReloadSpec::DocoCd {
                url,
                project,
                api_key,
                timeout,
                proxy,
            } => Box::new(DocoCd {
                url: url.trim_end_matches('/').into(),
                project: project.clone(),
                api_key: self.secret(api_key).await?,
                timeout: timeout.unwrap_or(Duration::from_secs(180)),
                proxy: proxy.clone(),
            }),
            ReloadSpec::Proxmox {
                url,
                plugin,
                token_var,
                api_key,
                insecure_skip_verify,
            } => Box::new(ProxmoxPlugin {
                url: url.trim_end_matches('/').into(),
                plugin: plugin.clone(),
                token_var: token_var.clone(),
                api_token: self.secret(api_key).await?,
                insecure: *insecure_skip_verify,
            }),
        })
    }
}

// ------------------------------------------------------------------ k8s

pub struct KubeClient {
    http: reqwest::Client,
    host: String,
    token: String,
}

const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

impl KubeClient {
    fn in_cluster() -> Result<Self> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST")
            .context("k8s reload: not running in a cluster")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT")
            .context("k8s reload: not running in a cluster")?;
        let token = std::fs::read_to_string(format!("{SA_DIR}/token"))
            .context("read service account token")?;
        let ca = std::fs::read(format!("{SA_DIR}/ca.crt")).context("read service account CA")?;
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .tls_certs_only(reqwest::Certificate::from_pem_bundle(&ca)?)
                .build()?,
            host: format!("https://{host}:{port}"),
            token: token.trim().into(),
        })
    }

    async fn call(&self, method: Method, path: &str, patch: Option<String>) -> Result<Value> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.host))
            .bearer_auth(&self.token);
        if let Some(body) = patch {
            req = req
                .header("Content-Type", "application/strategic-merge-patch+json")
                .body(body);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("k8s {method} {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "k8s {method} {path}: HTTP {status}: {}",
                body_snippet(resp).await
            );
        }
        Ok(resp.json().await?)
    }
}

/// Waits until the Infisical operator has synced the new value into a
/// Secret. Consumers that read the Secret live (cert-manager) need nothing
/// more; others follow with a k8s-rollout.
struct K8sSecretWait {
    kube: Arc<KubeClient>,
    namespace: String,
    name: String,
    key: String,
    timeout: Duration,
}

#[async_trait]
impl Reloader for K8sSecretWait {
    fn describe(&self) -> String {
        format!(
            "wait for Secret {}/{}[{}]",
            self.namespace, self.name, self.key
        )
    }

    async fn reload(&self, token: &str) -> Result<()> {
        let path = format!(
            "/api/v1/namespaces/{}/secrets/{}",
            self.namespace, self.name
        );
        let (kube, path, key) = (&self.kube, path.as_str(), self.key.as_str());
        poll(self.timeout, Duration::from_secs(10), move || async move {
            let s = kube.call(Method::GET, path, None).await?;
            let synced = s
                .pointer(&format!("/data/{key}"))
                .and_then(Value::as_str)
                .and_then(|b64| STANDARD.decode(b64).ok())
                .is_some_and(|v| v == token.as_bytes());
            Ok(synced)
        })
        .await
    }
}

/// `kubectl rollout restart` plus `rollout status`.
struct K8sRollout {
    kube: Arc<KubeClient>,
    namespace: String,
    name: String,
    timeout: Duration,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DeploymentStatus {
    observed_generation: i64,
    replicas: i32,
    updated_replicas: i32,
    available_replicas: i32,
}

fn rolled_out(d: &Value, generation: i64) -> bool {
    let want = d
        .pointer("/spec/replicas")
        .and_then(Value::as_i64)
        .unwrap_or(1) as i32;
    let s: DeploymentStatus = d
        .get("status")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    s.observed_generation >= generation
        && s.updated_replicas == want
        && s.replicas == want
        && s.available_replicas == want
}

#[async_trait]
impl Reloader for K8sRollout {
    fn describe(&self) -> String {
        format!(
            "rollout restart deployment {}/{}",
            self.namespace, self.name
        )
    }

    async fn reload(&self, _token: &str) -> Result<()> {
        let path = format!(
            "/apis/apps/v1/namespaces/{}/deployments/{}",
            self.namespace, self.name
        );
        let now = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
        let patch = serde_json::json!({"spec": {"template": {"metadata": {"annotations": {
            "kubectl.kubernetes.io/restartedAt": now
        }}}}});
        let dep = self
            .kube
            .call(Method::PATCH, &path, Some(patch.to_string()))
            .await?;
        let generation = dep
            .pointer("/metadata/generation")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let (kube, path) = (&self.kube, path.as_str());
        poll(self.timeout, Duration::from_secs(5), move || async move {
            Ok(rolled_out(
                &kube.call(Method::GET, path, None).await?,
                generation,
            ))
        })
        .await
    }
}

// ------------------------------------------------------------------ doco-cd

/// Recreates a Compose project through the doco-cd REST API. A recreate
/// re-resolves external_secrets from Infisical (checked against doco-cd
/// v0.133.2), so the containers restart with the new token.
struct DocoCd {
    url: String,
    project: String,
    api_key: String,
    timeout: Duration,
    proxy: Option<String>,
}

/// How long to keep retrying when the doco-cd host can't be reached at all.
/// Over a NetBird sidecar the tunnel to a peer can take a few seconds to come
/// up after the sidecar reports ready.
const DOCO_CD_CONNECT_RETRY: Duration = Duration::from_secs(90);

#[async_trait]
impl Reloader for DocoCd {
    fn describe(&self) -> String {
        match &self.proxy {
            Some(p) => format!("doco-cd recreate {} at {} via {p}", self.project, self.url),
            None => format!("doco-cd recreate {} at {}", self.project, self.url),
        }
    }

    async fn reload(&self, _token: &str) -> Result<()> {
        let url = format!("{}/v1/api/project/{}/recreate", self.url, self.project);
        let mut client = reqwest::Client::builder()
            .timeout(self.timeout + Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(10));
        client = match &self.proxy {
            Some(p) => client.proxy(reqwest::Proxy::all(p.as_str())?),
            None => client.no_proxy(),
        };
        let client = client.build()?;
        let send = || {
            client
                .post(&url)
                .query(&[("timeout", self.timeout.as_secs())])
                .header("x-api-key", &self.api_key)
                .send()
        };
        // Retry only failures to connect: then the request never reached
        // doco-cd. Anything else (including a timeout mid-recreate) is final.
        let deadline = Instant::now() + DOCO_CD_CONNECT_RETRY;
        let resp = loop {
            match send().await {
                Err(e) if e.is_connect() && Instant::now() < deadline => {
                    tracing::info!(project = %self.project, url = %self.url, err = %e, "doco-cd not reachable yet, retrying");
                    sleep(Duration::from_secs(5)).await;
                }
                r => break r.with_context(|| format!("doco-cd recreate {}", self.project))?,
            }
        };
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "doco-cd recreate {}: HTTP {status}: {}",
                self.project,
                body_snippet(resp).await
            );
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ proxmox

/// Rewrites one key in a Proxmox ACME DNS plugin's data, keeping every
/// other key. The API returns data decoded ("K=V" lines) and takes it
/// base64url-encoded on update.
struct ProxmoxPlugin {
    url: String,
    plugin: String,
    token_var: String,
    api_token: String,
    insecure: bool,
}

#[async_trait]
impl Reloader for ProxmoxPlugin {
    fn describe(&self) -> String {
        format!(
            "proxmox ACME plugin {:?} ({}) at {}",
            self.plugin, self.token_var, self.url
        )
    }

    async fn reload(&self, token: &str) -> Result<()> {
        let endpoint = format!(
            "{}/api2/json/cluster/acme/plugins/{}",
            self.url, self.plugin
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .tls_danger_accept_invalid_certs(self.insecure)
            .build()?;
        let auth = format!("PVEAPIToken={}", self.api_token);

        let resp = client
            .get(&endpoint)
            .header("Authorization", &auth)
            .send()
            .await?;
        if !resp.status().is_success() {
            bail!("proxmox get plugin {}: HTTP {}", self.plugin, resp.status());
        }
        let got: Value = resp.json().await.context("proxmox get plugin")?;
        let data = got
            .pointer("/data/data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let digest = got
            .pointer("/data/digest")
            .and_then(Value::as_str)
            .unwrap_or_default();

        let new_data = replace_plugin_var(data, &self.token_var, token);
        let mut form = vec![("data", URL_SAFE_NO_PAD.encode(new_data))];
        if !digest.is_empty() {
            // Fail instead of clobbering a concurrent edit.
            form.push(("digest", digest.to_owned()));
        }
        let resp = client
            .put(&endpoint)
            .header("Authorization", &auth)
            .form(&form)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "proxmox update plugin {}: HTTP {status}: {}",
                self.plugin,
                body_snippet(resp).await
            );
        }
        Ok(())
    }
}

/// Sets key=value in newline-separated plugin data, keeping other lines in
/// order and dropping blank lines and duplicates of the key.
pub fn replace_plugin_var(data: &str, key: &str, value: &str) -> String {
    let mut out = Vec::new();
    let mut found = false;
    for line in data.lines() {
        if line.split_once('=').is_some_and(|(k, _)| k.trim() == key) {
            if !found {
                out.push(format!("{key}={value}"));
                found = true;
            }
        } else if !line.trim().is_empty() {
            out.push(line.to_owned());
        }
    }
    if !found {
        out.push(format!("{key}={value}"));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_var_is_replaced_in_place() {
        assert_eq!(
            replace_plugin_var("CF_Account_ID=abc\nCF_Token=old\n", "CF_Token", "new"),
            "CF_Account_ID=abc\nCF_Token=new"
        );
        assert_eq!(replace_plugin_var("", "CF_Token", "new"), "CF_Token=new");
        assert_eq!(
            replace_plugin_var("CF_Token=a\nCF_Token=b", "CF_Token", "c"),
            "CF_Token=c"
        );
    }

    #[test]
    fn rollout_status() {
        let d = serde_json::json!({"spec": {"replicas": 1}, "status": {
            "observedGeneration": 3, "replicas": 1, "updatedReplicas": 1, "availableReplicas": 1}});
        assert!(rolled_out(&d, 3));
        assert!(!rolled_out(&d, 4));
    }

    #[tokio::test]
    async fn poll_times_out_with_last_error() {
        let err = poll(
            Duration::from_millis(30),
            Duration::from_millis(10),
            || async { Err(anyhow!("nope")) },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("nope"));
    }
}
