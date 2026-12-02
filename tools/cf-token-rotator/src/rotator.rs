//! Per-consumer rotate → sync → reload → revoke loop.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::{
    cloudflare::{CfToken, Cloudflare},
    config::{Config, Consumer, TOKEN_NAME_SEP},
    infisical::SecretStore,
    notify::{Notifier, Priority},
    reload::{ReloaderFactory, poll},
};

/// Whether a Cloudflare token name belongs to a consumer: the bootstrap
/// token uses the bare name, rotated ones add " @ <timestamp>".
pub fn managed_name(name: &str, base: &str) -> bool {
    name == base
        || name
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with(TOKEN_NAME_SEP))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsumerState {
    /// The token every reload hook last succeeded with.
    pub reloaded_token_id: String,
    pub reloaded_at: Timestamp,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub consumers: BTreeMap<String, ConsumerState>,
}

#[derive(Debug, Default)]
struct Report {
    rotated: Vec<String>,
    revoked: Vec<String>,
    warnings: Vec<String>,
}

pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

pub struct Rotator {
    pub cfg: Config,
    pub cf: Arc<dyn Cloudflare>,
    pub secrets: Arc<dyn SecretStore>,
    pub reloaders: Arc<dyn ReloaderFactory>,
    pub notify: Arc<dyn Notifier>,
    pub now: Clock,
    pub dry_run: bool,
    /// Consumer names to rotate regardless of age, or "all".
    pub force: HashSet<String>,
    /// Only process these consumers (empty = all).
    pub only: HashSet<String>,
    /// Never revoked.
    pub rotator_token_id: String,
    pub verify_timeout: Duration,
    pub verify_every: Duration,

    state: State,
    token_list: Option<Vec<CfToken>>,
}

fn plus(t: Timestamp, d: Duration) -> Timestamp {
    t.checked_add(SignedDuration::try_from(d).expect("duration fits"))
        .expect("timestamp in range")
}

fn sd(d: Duration) -> SignedDuration {
    SignedDuration::try_from(d).expect("duration fits")
}

impl Rotator {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        cf: Arc<dyn Cloudflare>,
        secrets: Arc<dyn SecretStore>,
        reloaders: Arc<dyn ReloaderFactory>,
        notify: Arc<dyn Notifier>,
        rotator_token_id: String,
    ) -> Self {
        Self {
            cfg,
            cf,
            secrets,
            reloaders,
            notify,
            now: Arc::new(Timestamp::now),
            dry_run: false,
            force: HashSet::new(),
            only: HashSet::new(),
            rotator_token_id,
            verify_timeout: Duration::from_secs(90),
            verify_every: Duration::from_secs(3),
            state: State::default(),
            token_list: None,
        }
    }

    fn title(&self, s: &str) -> String {
        if self.dry_run {
            format!("[dry-run] {s}")
        } else {
            s.to_owned()
        }
    }

    async fn notify_failure(&self, lines: &[String]) {
        self.notify
            .notify(
                &self.title("Cloudflare token rotation needs attention"),
                Priority::High,
                &lines.join("\n"),
            )
            .await;
    }

    async fn load_state(&mut self) -> Result<()> {
        let raw = self.secrets.get(&self.cfg.state).await?;
        self.state = match raw.as_deref().map(str::trim) {
            None | Some("") => {
                info!(r#ref = %self.cfg.state, "no rotator state yet, starting fresh");
                State::default()
            }
            Some(s) => serde_json::from_str(s)
                .with_context(|| format!("parse state {}", self.cfg.state))?,
        };
        Ok(())
    }

    async fn save_state(&self) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        self.secrets
            .set(&self.cfg.state, &serde_json::to_string(&self.state)?)
            .await
    }

    /// Processes every enabled consumer, sends one summary notification and
    /// returns an error if any consumer failed.
    pub async fn run(&mut self) -> Result<()> {
        if let Err(e) = self.load_state().await {
            self.notify_failure(&[format!("load state: {e:#}")]).await;
            return Err(e);
        }

        let mut rep = Report::default();
        let mut failures = Vec::new();
        for c in self.cfg.consumers.clone() {
            if c.disabled || (!self.only.is_empty() && !self.only.contains(&c.name)) {
                continue;
            }
            if let Err(e) = self.process_consumer(&c, &mut rep).await {
                error!(consumer = %c.name, err = format!("{e:#}"), "consumer failed");
                failures.push(format!("{}: {e:#}", c.name));
            }
        }

        if !failures.is_empty() || !rep.warnings.is_empty() {
            let mut lines = failures.clone();
            lines.extend(rep.warnings.iter().cloned());
            self.notify_failure(&lines).await;
        }
        if !rep.rotated.is_empty() || !rep.revoked.is_empty() {
            let mut msg = String::new();
            if !rep.rotated.is_empty() {
                msg += &format!("Rotated: {}\n", rep.rotated.join(", "));
            }
            if !rep.revoked.is_empty() {
                msg += &format!("Revoked: {}\n", rep.revoked.join(", "));
            }
            self.notify
                .notify(
                    &self.title("Cloudflare tokens rotated"),
                    Priority::Default,
                    &msg,
                )
                .await;
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("{}", failures.join("\n")))
        }
    }

    async fn process_consumer(&mut self, c: &Consumer, rep: &mut Report) -> Result<()> {
        let now = (self.now)();
        let primary = &c.targets[0];
        let name = c.name.as_str();

        // 1. Identify the current token from the source-of-truth secret.
        let mut cur = match self.secrets.get(primary).await? {
            Some(v) if !v.is_empty() => v,
            _ => {
                return Err(anyhow!(
                    "no token at {primary}: create an account-owned token named {:?} and store it there (see README)",
                    c.token_name
                ));
            }
        };
        let cur_id = self
            .cf
            .verify(&cur)
            .await
            .with_context(|| format!("current token at {primary} does not verify"))?;
        let mut cur_tok = self.cf.get_token(&cur_id).await?;
        if !managed_name(&cur_tok.name, &c.token_name) {
            return Err(anyhow!(
                "token {cur_id} at {primary} is named {:?}; rename it to {:?} so old copies can be found and revoked",
                cur_tok.name,
                c.token_name
            ));
        }

        // 2. Rotate when the token is old or close to expiry.
        let interval = self.cfg.rotation.interval;
        let age = now.duration_since(cur_tok.issued_on.unwrap_or(now));
        let expiring_soon = cur_tok
            .expires_on
            .is_some_and(|e| e.duration_since(now) < sd(interval));
        let forced = self.force.contains("all") || self.force.contains(name);
        let mut rotated = false;
        if forced || age >= sd(interval) || expiring_soon {
            info!(consumer = name, token_id = %cur_tok.id, age_hours = age.as_hours(), expiring_soon, forced, "rotating");
            if self.dry_run {
                info!(
                    consumer = name,
                    "dry-run: would create a new token and distribute it"
                );
            } else {
                let new_tok = self.issue(c, &cur_tok, now).await?;
                cur = new_tok.value.clone().expect("issue returns a value");
                cur_tok = new_tok;
                rotated = true;
                rep.rotated.push(c.name.clone());
            }
        }

        // 3. Make every other target hold the current value.
        let mut changed = rotated;
        for t in &c.targets[1..] {
            if self.secrets.get(t).await?.as_deref() == Some(cur.as_str()) {
                continue;
            }
            changed = true;
            info!(consumer = name, r#ref = %t, "syncing target");
            if !self.dry_run {
                self.secrets.set(t, &cur).await?;
            }
        }

        // 4. Reload consumers until they have all picked up the current token.
        let mut cs = self.state.consumers.get(name).cloned();
        match &cs {
            None if !changed => {
                // First run against an already-deployed token: assume it is live.
                info!(consumer = name, token_id = %cur_tok.id, "adopting current token without reloading");
                let st = ConsumerState {
                    reloaded_token_id: cur_tok.id.clone(),
                    reloaded_at: now,
                };
                self.state.consumers.insert(c.name.clone(), st.clone());
                cs = Some(st);
                self.save_state().await?;
            }
            Some(st) if st.reloaded_token_id == cur_tok.id && !changed => {}
            _ => {
                if self.dry_run {
                    info!(
                        consumer = name,
                        hooks = c.reload.len(),
                        "dry-run: would run reload hooks"
                    );
                    return Ok(());
                }
                self.reload(c, &cur).await?;
                let st = ConsumerState {
                    reloaded_token_id: cur_tok.id.clone(),
                    reloaded_at: (self.now)(),
                };
                self.state.consumers.insert(c.name.clone(), st.clone());
                cs = Some(st);
                self.save_state().await?;
            }
        }

        // 5. Revoke older tokens once everything has run on the new one for
        // the grace period.
        let cs = cs.expect("state set above");
        if cs.reloaded_token_id != cur_tok.id || now < plus(cs.reloaded_at, self.cfg.rotation.grace)
        {
            return Ok(());
        }
        self.revoke_old(c, &cur_tok, &cs, rep).await
    }

    /// Creates and verifies a clone of `cur`, then stores it at the primary
    /// target. On failure it deletes the new token so nothing dangles.
    async fn issue(&self, c: &Consumer, cur: &CfToken, now: Timestamp) -> Result<CfToken> {
        let expires =
            (!self.cfg.rotation.expiry.is_zero()).then(|| plus(now, self.cfg.rotation.expiry));
        let name = format!(
            "{}{TOKEN_NAME_SEP}{}",
            c.token_name,
            now.strftime("%Y-%m-%dT%H:%MZ")
        );
        let mut new_tok = self
            .cf
            .create_clone(cur, &name, expires)
            .await
            .context("create token")?;
        new_tok.issued_on.get_or_insert(now);
        let value = new_tok.value.clone().unwrap_or_default();
        info!(consumer = %c.name, new_token_id = %new_tok.id, name, "created token");

        let result: Result<()> = async {
            // New tokens can take a few seconds to propagate.
            let (cf, value, want) = (&self.cf, value.as_str(), new_tok.id.as_str());
            poll(self.verify_timeout, self.verify_every, move || async move {
                match cf.verify(value).await {
                    Ok(id) if id == want => Ok(true),
                    Ok(id) => Err(anyhow!("verify returned id {id}, want {want}")),
                    Err(e) => Err(e),
                }
            })
            .await
            .context("new token never verified")?;
            self.secrets.set(&c.targets[0], value).await
        }
        .await;

        if let Err(cause) = result {
            return Err(match self.cf.delete_token(&new_tok.id).await {
                Ok(()) => cause,
                Err(e) => cause.context(format!(
                    "and deleting new token {} failed: {e:#}",
                    new_tok.id
                )),
            });
        }
        Ok(new_tok)
    }

    async fn reload(&self, c: &Consumer, token: &str) -> Result<()> {
        for (i, spec) in c.reload.iter().enumerate() {
            let r = self
                .reloaders
                .build(spec)
                .await
                .with_context(|| format!("reload[{i}] {}", spec.kind()))?;
            info!(consumer = %c.name, hook = r.describe(), "reloading");
            r.reload(token).await.with_context(|| r.describe())?;
        }
        Ok(())
    }

    async fn revoke_old(
        &mut self,
        c: &Consumer,
        cur: &CfToken,
        cs: &ConsumerState,
        rep: &mut Report,
    ) -> Result<()> {
        if self.token_list.is_none() {
            self.token_list = Some(self.cf.list_tokens().await?);
        }
        let cutoff = plus(cs.reloaded_at, self.cfg.rotation.settle);
        let candidates: Vec<CfToken> = self
            .token_list
            .as_ref()
            .expect("listed above")
            .iter()
            .filter(|t| {
                t.id != cur.id
                    && t.id != self.rotator_token_id
                    && managed_name(&t.name, &c.token_name)
            })
            .cloned()
            .collect();

        let mut errs = Vec::new();
        for t in candidates {
            if let Some(used) = t.last_used_on.filter(|u| *u > cutoff) {
                let msg = format!(
                    "{}: old token {} ({:?}) was used at {used}, after every consumer was reloaded; not revoking. Find what still holds it.",
                    c.name, t.id, t.name
                );
                warn!("{msg}");
                rep.warnings.push(msg);
                continue;
            }
            info!(consumer = %c.name, old_token_id = %t.id, name = %t.name, "revoking");
            if self.dry_run {
                continue;
            }
            match self.cf.delete_token(&t.id).await {
                Ok(()) => {
                    rep.revoked.push(format!("{} ({})", c.name, t.id));
                    if let Some(list) = self.token_list.as_mut() {
                        list.retain(|x| x.id != t.id);
                    }
                }
                Err(e) => errs.push(format!("revoke {}: {e:#}", t.id)),
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("{}", errs.join("; ")))
        }
    }
}

#[cfg(test)]
#[path = "rotator_tests.rs"]
mod tests;
