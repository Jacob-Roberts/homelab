//! Infisical v3 raw secrets API (the endpoints the official SDKs use) with a
//! universal-auth machine identity.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::SecretRef;

#[async_trait]
pub trait SecretStore: Send + Sync {
    /// `Ok(None)` when the secret does not exist.
    async fn get(&self, r: &SecretRef) -> Result<Option<String>>;
    /// Updates the secret, creating it if needed.
    async fn set(&self, r: &SecretRef, value: &str) -> Result<()>;
}

pub struct InfisicalClient {
    http: reqwest::Client,
    api_url: String,
    project_id: String,
    token: String,
}

enum Outcome {
    Ok(Value),
    NotFound,
}

fn secret_path(p: &str) -> &str {
    if p.is_empty() { "/" } else { p }
}

impl InfisicalClient {
    pub async fn login(
        site_url: &str,
        project_id: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<Self> {
        let site = site_url.trim_end_matches('/').trim_end_matches("/api");
        let mut c = Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()?,
            api_url: format!("{site}/api"),
            project_id: project_id.into(),
            token: String::new(),
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Login {
            access_token: String,
        }
        let body = json!({"clientId": client_id, "clientSecret": client_secret});
        let Outcome::Ok(v) = c
            .call(
                Method::POST,
                "/v1/auth/universal-auth/login",
                &[],
                Some(body),
            )
            .await?
        else {
            bail!("infisical login: not found");
        };
        let login: Login = serde_json::from_value(v).context("infisical login")?;
        if login.access_token.is_empty() {
            bail!("infisical login: empty access token");
        }
        c.token = login.access_token;
        Ok(c)
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Outcome> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.api_url))
            .query(query);
        if !self.token.is_empty() {
            req = req.bearer_auth(&self.token);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("infisical {method} {path}"))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(Outcome::NotFound);
        }
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            // Never include the request body: it may carry a secret value.
            let msg = v.get("message").and_then(Value::as_str).unwrap_or_default();
            return Err(anyhow!("infisical {method} {path}: HTTP {status}: {msg}"));
        }
        Ok(Outcome::Ok(v))
    }
}

#[async_trait]
impl SecretStore for InfisicalClient {
    async fn get(&self, r: &SecretRef) -> Result<Option<String>> {
        let query = [
            ("workspaceId", self.project_id.as_str()),
            ("environment", r.environment.as_str()),
            ("secretPath", secret_path(&r.path)),
            ("type", "shared"),
            ("expandSecretReferences", "true"),
            ("include_imports", "false"),
        ];
        let path = format!("/v3/secrets/raw/{}", r.key);
        match self
            .call(Method::GET, &path, &query, None)
            .await
            .with_context(|| format!("get {r}"))?
        {
            Outcome::NotFound => Ok(None),
            Outcome::Ok(v) => Ok(Some(
                v.pointer("/secret/secretValue")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("get {r}: response has no secretValue"))?
                    .to_owned(),
            )),
        }
    }

    async fn set(&self, r: &SecretRef, value: &str) -> Result<()> {
        let body = json!({
            "workspaceId": self.project_id,
            "environment": r.environment,
            "secretPath": secret_path(&r.path),
            "type": "shared",
            "secretValue": value,
        });
        let path = format!("/v3/secrets/raw/{}", r.key);
        let res = match self
            .call(Method::PATCH, &path, &[], Some(body.clone()))
            .await?
        {
            Outcome::NotFound => self.call(Method::POST, &path, &[], Some(body)).await?,
            ok => ok,
        };
        match res {
            Outcome::Ok(_) => Ok(()),
            Outcome::NotFound => bail!("set {r}: folder or project not found"),
        }
    }
}
