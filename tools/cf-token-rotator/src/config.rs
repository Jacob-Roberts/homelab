//! Config file schema and validation.

use std::{collections::HashSet, fmt, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer};

/// Points at one secret in the configured Infisical project.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRef {
    pub environment: String,
    pub path: String,
    pub key: String,
}

impl SecretRef {
    #[cfg(test)]
    pub fn new(environment: &str, path: &str, key: &str) -> Self {
        Self {
            environment: environment.into(),
            path: path.into(),
            key: key.into(),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.environment.is_empty() || self.key.is_empty() || !self.path.starts_with('/') {
            bail!("secret ref {self} needs environment, key and an absolute path");
        }
        Ok(())
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}/{}",
            self.environment,
            self.path.trim_end_matches('/'),
            self.key
        )
    }
}

/// Parses "30d", "24h", "1h30m", "90s". "0" or "" is zero.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s.is_empty() || s == "0" {
        return Ok(Duration::ZERO);
    }
    let mut total = Duration::ZERO;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num
            .parse()
            .with_context(|| format!("invalid duration {s:?}"))?;
        num.clear();
        let unit = match c {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => bail!("invalid duration {s:?}: unknown unit {c:?}"),
        };
        total += Duration::from_secs(n * unit);
    }
    if !num.is_empty() {
        bail!("invalid duration {s:?}: missing unit");
    }
    Ok(total)
}

fn de_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    parse_duration(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}

fn de_opt_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|s| parse_duration(&s).map_err(serde::de::Error::custom))
        .transpose()
}

fn default_site_url() -> String {
    "https://app.infisical.com".into()
}

fn one_hour() -> Duration {
    Duration::from_secs(3600)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub infisical: InfisicalConfig,
    pub cloudflare: CloudflareConfig,
    pub rotation: Rotation,
    /// The rotator's JSON bookkeeping: which token each consumer was last
    /// reloaded with, and when.
    pub state: SecretRef,
    #[serde(default)]
    pub ntfy: Ntfy,
    pub consumers: Vec<Consumer>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InfisicalConfig {
    #[serde(default = "default_site_url")]
    pub site_url: String,
    pub project_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudflareConfig {
    /// Account that owns the consumer tokens.
    pub account_id: SecretRef,
    /// Account-owned token with "Account API Tokens: Edit" and nothing else.
    pub rotator_token: SecretRef,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Rotation {
    /// Token age at which a new token is issued.
    #[serde(deserialize_with = "de_duration")]
    pub interval: Duration,
    /// How long the previous token stays valid after every consumer has
    /// been reloaded with the new one.
    #[serde(deserialize_with = "de_duration")]
    pub grace: Duration,
    /// A previous token used later than reloadedAt + settle is still held
    /// by something, so it is not revoked.
    #[serde(default = "one_hour", deserialize_with = "de_duration")]
    pub settle: Duration,
    /// expires_on for new tokens (0 = none), so a dead rotator fails loudly.
    #[serde(default, deserialize_with = "de_duration")]
    pub expiry: Duration,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ntfy {
    pub url: Option<SecretRef>,
    pub token: Option<SecretRef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Consumer {
    pub name: String,
    /// Cloudflare token name. Rotated tokens are "<tokenName> @ <timestamp>".
    /// Only tokens with this exact name or that prefix are ever revoked.
    pub token_name: String,
    #[serde(default)]
    pub disabled: bool,
    /// Every Infisical secret that holds this token. The first is the
    /// source of truth for the current value.
    pub targets: Vec<SecretRef>,
    /// Runs in order after the token changes.
    #[serde(default)]
    pub reload: Vec<ReloadSpec>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ReloadSpec {
    /// Wait until the Infisical operator has synced the value into a Secret.
    K8sSecret {
        namespace: String,
        secret: String,
        secret_key: String,
        #[serde(default, deserialize_with = "de_opt_duration")]
        timeout: Option<Duration>,
    },
    /// `kubectl rollout restart` plus `rollout status`.
    K8sRollout {
        namespace: String,
        deployment: String,
        #[serde(default, deserialize_with = "de_opt_duration")]
        timeout: Option<Duration>,
    },
    /// Recreate a Compose project through the doco-cd REST API.
    DocoCd {
        url: String,
        project: String,
        api_key: SecretRef,
        #[serde(default, deserialize_with = "de_opt_duration")]
        timeout: Option<Duration>,
        /// Proxy for the API call, e.g. "socks5://127.0.0.1:1080" for a
        /// NetBird sidecar in netstack mode. Only this call uses it.
        #[serde(default)]
        proxy: Option<String>,
    },
    /// Rewrite one key of a Proxmox ACME DNS plugin's data.
    Proxmox {
        url: String,
        plugin: String,
        token_var: String,
        api_key: SecretRef,
        #[serde(default)]
        insecure_skip_verify: bool,
    },
}

impl ReloadSpec {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::K8sSecret { .. } => "k8s-secret",
            Self::K8sRollout { .. } => "k8s-rollout",
            Self::DocoCd { .. } => "doco-cd",
            Self::Proxmox { .. } => "proxmox",
        }
    }

    fn validate(&self) -> Result<()> {
        let required: Vec<(&str, &str)> = match self {
            Self::K8sSecret {
                namespace,
                secret,
                secret_key,
                ..
            } => {
                vec![
                    ("namespace", namespace),
                    ("secret", secret),
                    ("secretKey", secret_key),
                ]
            }
            Self::K8sRollout {
                namespace,
                deployment,
                ..
            } => {
                vec![("namespace", namespace), ("deployment", deployment)]
            }
            Self::DocoCd {
                url,
                project,
                api_key,
                proxy,
                ..
            } => {
                api_key.validate()?;
                if let Some(p) = proxy {
                    reqwest::Proxy::all(p.as_str())
                        .with_context(|| format!("invalid proxy {p:?}"))?;
                }
                vec![("url", url), ("project", project)]
            }
            Self::Proxmox {
                url,
                plugin,
                token_var,
                api_key,
                ..
            } => {
                api_key.validate()?;
                vec![("url", url), ("plugin", plugin), ("tokenVar", token_var)]
            }
        };
        for (field, value) in required {
            if value.is_empty() {
                bail!("{} requires {field}", self.kind());
            }
        }
        Ok(())
    }
}

pub const TOKEN_NAME_SEP: &str = " @ ";

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let cfg: Config =
            serde_yaml_ng::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        let mut errs: Vec<String> = Vec::new();
        let mut check = |what: &str, r: Result<()>| {
            if let Err(e) = r {
                errs.push(format!("{what}: {e:#}"));
            }
        };

        check(
            "infisical.projectId",
            if self.infisical.project_id.is_empty() {
                Err(anyhow::anyhow!("required"))
            } else {
                Ok(())
            },
        );
        check(
            "cloudflare.accountId",
            self.cloudflare.account_id.validate(),
        );
        check(
            "cloudflare.rotatorToken",
            self.cloudflare.rotator_token.validate(),
        );
        check("state", self.state.validate());

        let r = &self.rotation;
        let day = Duration::from_secs(86_400);
        if r.interval < day {
            check(
                "rotation.interval",
                Err(anyhow::anyhow!("must be at least 24h")),
            );
        }
        if r.grace.is_zero() {
            check("rotation.grace", Err(anyhow::anyhow!("must be > 0")));
        }
        if !r.expiry.is_zero() && r.expiry < r.interval + r.grace + 2 * day {
            check(
                "rotation.expiry",
                Err(anyhow::anyhow!(
                    "must be 0 or at least interval + grace + 48h, so a token never expires before its successor is live"
                )),
            );
        }

        let mut names = HashSet::new();
        let mut token_names = HashSet::new();
        for (i, c) in self.consumers.iter().enumerate() {
            let at = format!("consumers[{i}] ({})", c.name);
            if c.name.is_empty() || !names.insert(&c.name) {
                check(&at, Err(anyhow::anyhow!("name must be set and unique")));
            }
            if c.token_name.len() < 8 || !token_names.insert(&c.token_name) {
                check(
                    &at,
                    Err(anyhow::anyhow!(
                        "tokenName must be unique and at least 8 characters"
                    )),
                );
            }
            for other in &self.consumers {
                if other.token_name != c.token_name
                    && other
                        .token_name
                        .starts_with(&format!("{}{TOKEN_NAME_SEP}", c.token_name))
                {
                    check(
                        &at,
                        Err(anyhow::anyhow!(
                            "tokenName {:?} is a prefix of {:?}",
                            c.token_name,
                            other.token_name
                        )),
                    );
                }
            }
            if c.targets.is_empty() {
                check(&at, Err(anyhow::anyhow!("at least one target is required")));
            }
            for t in &c.targets {
                check(&at, t.validate());
            }
            for (j, spec) in c.reload.iter().enumerate() {
                check(&format!("{at} reload[{j}]"), spec.validate());
            }
        }

        if errs.is_empty() {
            Ok(())
        } else {
            bail!("invalid config:\n  {}", errs.join("\n  "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(
            parse_duration("30d").unwrap(),
            Duration::from_secs(30 * 86_400)
        );
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5_400));
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert!(parse_duration("5").is_err());
        assert!(parse_duration("5w").is_err());
    }

    #[test]
    fn example_config_validates() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.yaml");
        let cfg = Config::load(&path).unwrap();
        let kinds: HashSet<&str> = cfg
            .consumers
            .iter()
            .flat_map(|c| &c.reload)
            .map(ReloadSpec::kind)
            .collect();
        assert_eq!(kinds.len(), 4, "example should show every reload type");
    }

    #[test]
    fn deployed_config_validates() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../kubernetes/apps/base/cf-token-rotator/config.yaml");
        Config::load(&path).unwrap();
    }

    #[test]
    fn invalid_proxy_is_rejected() {
        let spec: ReloadSpec = serde_yaml_ng::from_str(
            "{type: doco-cd, url: 'http://x', project: p, proxy: '::nope', apiKey: {environment: prod, path: /x, key: K}}",
        )
        .unwrap();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn unknown_reload_type_is_rejected() {
        let yaml = r#"
infisical: {projectId: p}
cloudflare:
  accountId: {environment: prod, path: /g, key: A}
  rotatorToken: {environment: prod, path: /g, key: R}
rotation: {interval: 30d, grace: 24h}
state: {environment: prod, path: /g, key: S}
consumers:
  - name: x
    tokenName: homelab/x
    targets: [{environment: prod, path: /x, key: T}]
    reload: [{type: nope}]
"#;
        assert!(serde_yaml_ng::from_str::<Config>(yaml).is_err());
    }
}
