//! Cloudflare account-owned API token endpoints.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use jiff::Timestamp;
use reqwest::Method;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};

/// Accepts null, "" and RFC 3339.
fn de_ts<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Timestamp>, D::Error> {
    match Option::<String>::deserialize(d)? {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CfPermissionGroup {
    pub id: String,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CfPolicy {
    pub effect: String,
    #[serde(default)]
    pub resources: Value,
    #[serde(default)]
    pub permission_groups: Vec<CfPermissionGroup>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CfToken {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "de_ts")]
    pub issued_on: Option<Timestamp>,
    #[serde(default, deserialize_with = "de_ts")]
    pub last_used_on: Option<Timestamp>,
    #[serde(default, deserialize_with = "de_ts")]
    pub expires_on: Option<Timestamp>,
    #[serde(default)]
    pub policies: Vec<CfPolicy>,
    #[serde(default)]
    pub condition: Option<Value>,
    /// Only present in the create response.
    #[serde(default)]
    pub value: Option<String>,
}

#[async_trait]
pub trait Cloudflare: Send + Sync {
    /// Returns the ID of the active token whose value is given.
    async fn verify(&self, value: &str) -> Result<String>;
    async fn get_token(&self, id: &str) -> Result<CfToken>;
    async fn list_tokens(&self) -> Result<Vec<CfToken>>;
    /// Creates a token with `src`'s policies and condition.
    async fn create_clone(
        &self,
        src: &CfToken,
        name: &str,
        expires_on: Option<Timestamp>,
    ) -> Result<CfToken>;
    async fn delete_token(&self, id: &str) -> Result<()>;
}

pub struct CloudflareClient {
    http: reqwest::Client,
    base_url: String,
    account_id: String,
    token: String,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    errors: Vec<CfError>,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    result_info: Option<ResultInfo>,
}

#[derive(Deserialize)]
struct CfError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct ResultInfo {
    #[serde(default)]
    total_pages: u32,
}

impl CloudflareClient {
    pub fn new(account_id: String, rotator_token: String) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()?,
            base_url: "https://api.cloudflare.com/client/v4".into(),
            account_id,
            token: rotator_token,
        })
    }

    fn tokens_path(&self) -> String {
        format!("/accounts/{}/tokens", self.account_id)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<Value>,
    ) -> Result<(T, Option<ResultInfo>)> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.base_url))
            .bearer_auth(bearer);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("cloudflare {method} {path}"))?;
        let status = resp.status();
        let env: Envelope = resp
            .json()
            .await
            .map_err(|_| anyhow!("cloudflare {method} {path}: HTTP {status}, unparseable body"))?;
        if !env.success || !status.is_success() {
            let msgs: Vec<String> = env
                .errors
                .iter()
                .map(|e| format!("{} {}", e.code, e.message))
                .collect();
            bail!(
                "cloudflare {method} {path}: HTTP {status}: {}",
                msgs.join("; ")
            );
        }
        let out = serde_json::from_value(env.result)
            .with_context(|| format!("cloudflare {method} {path}: decode result"))?;
        Ok((out, env.result_info))
    }
}

#[async_trait]
impl Cloudflare for CloudflareClient {
    async fn verify(&self, value: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Verify {
            id: String,
            #[serde(default)]
            status: String,
        }
        let (v, _): (Verify, _) = self
            .call(
                Method::GET,
                &format!("{}/verify", self.tokens_path()),
                value,
                None,
            )
            .await?;
        if v.status != "active" {
            bail!("token {} status is {:?}", v.id, v.status);
        }
        Ok(v.id)
    }

    async fn get_token(&self, id: &str) -> Result<CfToken> {
        let (t, _) = self
            .call(
                Method::GET,
                &format!("{}/{id}", self.tokens_path()),
                &self.token,
                None,
            )
            .await?;
        Ok(t)
    }

    async fn list_tokens(&self) -> Result<Vec<CfToken>> {
        let mut all = Vec::new();
        for page in 1..1000 {
            let path = format!("{}?per_page=50&page={page}", self.tokens_path());
            let (batch, info): (Vec<CfToken>, _) =
                self.call(Method::GET, &path, &self.token, None).await?;
            let empty = batch.is_empty();
            all.extend(batch);
            if empty || info.is_none_or(|i| page >= i.total_pages) {
                break;
            }
        }
        Ok(all)
    }

    async fn create_clone(
        &self,
        src: &CfToken,
        name: &str,
        expires_on: Option<Timestamp>,
    ) -> Result<CfToken> {
        if src.policies.is_empty() {
            bail!("token {} has no policies to clone", src.id);
        }
        let policies: Vec<Value> = src
            .policies
            .iter()
            .map(|p| {
                let groups: Vec<Value> = p
                    .permission_groups
                    .iter()
                    .map(|g| match &g.meta {
                        Some(meta) if !meta.is_null() => json!({"id": g.id, "meta": meta}),
                        _ => json!({"id": g.id}),
                    })
                    .collect();
                json!({"effect": p.effect, "resources": p.resources, "permission_groups": groups})
            })
            .collect();
        let mut body = json!({"name": name, "policies": policies});
        if let Some(c) = &src.condition
            && !c.is_null()
            && c.as_object().is_none_or(|o| !o.is_empty())
        {
            body["condition"] = c.clone();
        }
        if let Some(exp) = expires_on {
            body["expires_on"] = json!(exp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string());
        }
        let (t, _): (CfToken, _) = self
            .call(Method::POST, &self.tokens_path(), &self.token, Some(body))
            .await?;
        if t.id.is_empty() || t.value.as_deref().is_none_or(str::is_empty) {
            bail!("create token {name:?}: response had no id/value");
        }
        Ok(t)
    }

    async fn delete_token(&self, id: &str) -> Result<()> {
        let _: (Value, _) = self
            .call(
                Method::DELETE,
                &format!("{}/{id}", self.tokens_path()),
                &self.token,
                None,
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_token_with_null_and_empty_times() {
        let t: CfToken = serde_json::from_value(json!({
            "id": "abc", "name": "homelab/x",
            "issued_on": "2026-01-01T00:00:00Z", "last_used_on": null, "expires_on": "",
            "policies": [{"id": "p", "effect": "allow",
                "resources": {"com.cloudflare.api.account.zone.z": "*"},
                "permission_groups": [{"id": "g", "name": "DNS Write"}]}],
            "condition": {"request_ip": {"in": ["192.0.2.1/32"]}}
        }))
        .unwrap();
        assert!(t.issued_on.is_some());
        assert!(t.last_used_on.is_none() && t.expires_on.is_none());
        assert_eq!(t.policies[0].permission_groups[0].id, "g");
    }
}
