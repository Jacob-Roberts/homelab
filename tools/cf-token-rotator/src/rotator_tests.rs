use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::{
    cloudflare::{CfPermissionGroup, CfPolicy},
    config::{CloudflareConfig, InfisicalConfig, Ntfy, ReloadSpec, Rotation, SecretRef},
    reload::Reloader,
};

const DAY: Duration = Duration::from_secs(86_400);
const HOUR: Duration = Duration::from_secs(3_600);

// ---------------------------------------------------------------- fakes

#[derive(Default)]
struct CfInner {
    tokens: HashMap<String, CfToken>,
    by_value: HashMap<String, String>,
    seq: u32,
    deleted: Vec<String>,
}

struct FakeCf {
    inner: Mutex<CfInner>,
    clock: Clock,
    /// When set, only this value verifies (simulates a new token that never propagates).
    only_verify: Option<String>,
}

impl FakeCf {
    fn add(&self, name: &str, value: &str, issued: Timestamp) -> String {
        let mut g = self.inner.lock().unwrap();
        g.seq += 1;
        let id = format!("tok{}", g.seq);
        g.tokens.insert(
            id.clone(),
            CfToken {
                id: id.clone(),
                name: name.into(),
                issued_on: Some(issued),
                policies: vec![CfPolicy {
                    effect: "allow".into(),
                    resources: json!({"com.cloudflare.api.account.zone.z1": "*"}),
                    permission_groups: vec![CfPermissionGroup {
                        id: "dns-edit".into(),
                        meta: None,
                    }],
                }],
                ..Default::default()
            },
        );
        g.by_value.insert(value.into(), id.clone());
        id
    }
    fn exists(&self, id: &str) -> bool {
        self.inner.lock().unwrap().tokens.contains_key(id)
    }
    fn id_of(&self, value: &str) -> String {
        self.inner.lock().unwrap().by_value[value].clone()
    }
    fn token(&self, id: &str) -> CfToken {
        self.inner.lock().unwrap().tokens[id].clone()
    }
    fn set_last_used(&self, id: &str, t: Timestamp) {
        self.inner
            .lock()
            .unwrap()
            .tokens
            .get_mut(id)
            .unwrap()
            .last_used_on = Some(t);
    }
    fn insert(&self, t: CfToken) {
        self.inner.lock().unwrap().tokens.insert(t.id.clone(), t);
    }
    fn deleted(&self) -> Vec<String> {
        self.inner.lock().unwrap().deleted.clone()
    }
}

#[async_trait]
impl Cloudflare for FakeCf {
    async fn verify(&self, value: &str) -> Result<String> {
        if self.only_verify.as_deref().is_some_and(|v| v != value) {
            return Err(anyhow!("not yet"));
        }
        let g = self.inner.lock().unwrap();
        match g.by_value.get(value) {
            Some(id) if g.tokens.contains_key(id) => Ok(id.clone()),
            _ => Err(anyhow!("invalid token")),
        }
    }
    async fn get_token(&self, id: &str) -> Result<CfToken> {
        self.inner
            .lock()
            .unwrap()
            .tokens
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("not found"))
    }
    async fn list_tokens(&self) -> Result<Vec<CfToken>> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .tokens
            .values()
            .cloned()
            .collect())
    }
    async fn create_clone(
        &self,
        src: &CfToken,
        name: &str,
        exp: Option<Timestamp>,
    ) -> Result<CfToken> {
        let value = format!("value-{}", self.inner.lock().unwrap().seq + 1);
        let id = self.add(name, &value, (self.clock)());
        let mut g = self.inner.lock().unwrap();
        let t = g.tokens.get_mut(&id).unwrap();
        t.policies = src.policies.clone();
        t.expires_on = exp;
        let mut out = t.clone();
        out.value = Some(value);
        Ok(out)
    }
    async fn delete_token(&self, id: &str) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.tokens.remove(id);
        g.deleted.push(id.into());
        Ok(())
    }
}

#[derive(Default)]
struct FakeStore(Mutex<HashMap<String, String>>);

impl FakeStore {
    fn get_now(&self, r: &SecretRef) -> Option<String> {
        self.0.lock().unwrap().get(&r.to_string()).cloned()
    }
    fn put(&self, r: &SecretRef, v: &str) {
        self.0.lock().unwrap().insert(r.to_string(), v.into());
    }
}

#[async_trait]
impl SecretStore for FakeStore {
    async fn get(&self, r: &SecretRef) -> Result<Option<String>> {
        Ok(self.get_now(r))
    }
    async fn set(&self, r: &SecretRef, value: &str) -> Result<()> {
        self.put(r, value);
        Ok(())
    }
}

#[derive(Default)]
struct FakeReloaders {
    calls: Arc<Mutex<Vec<String>>>,
    fail: Arc<AtomicBool>,
}

struct FakeReloader {
    calls: Arc<Mutex<Vec<String>>>,
    fail: Arc<AtomicBool>,
    kind: &'static str,
}

#[async_trait]
impl Reloader for FakeReloader {
    fn describe(&self) -> String {
        self.kind.into()
    }
    async fn reload(&self, token: &str) -> Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(anyhow!("boom"));
        }
        self.calls
            .lock()
            .unwrap()
            .push(format!("{}={token}", self.kind));
        Ok(())
    }
}

#[async_trait]
impl ReloaderFactory for FakeReloaders {
    async fn build(&self, spec: &ReloadSpec) -> Result<Box<dyn Reloader>> {
        Ok(Box::new(FakeReloader {
            calls: self.calls.clone(),
            fail: self.fail.clone(),
            kind: spec.kind(),
        }))
    }
}

#[derive(Default)]
struct FakeNotifier(Mutex<Vec<String>>);

#[async_trait]
impl Notifier for FakeNotifier {
    async fn notify(&self, title: &str, _priority: Priority, message: &str) {
        self.0.lock().unwrap().push(format!("{title}: {message}"));
    }
}

// ---------------------------------------------------------------- harness

struct Harness {
    now: Arc<Mutex<Timestamp>>,
    cf: Arc<FakeCf>,
    store: Arc<FakeStore>,
    reloaders: Arc<FakeReloaders>,
    notes: Arc<FakeNotifier>,
    cfg: Config,
    primary: SecretRef,
    second: SecretRef,
}

impl Harness {
    fn new() -> Self {
        Self::with_verify(None)
    }

    fn with_verify(only_verify: Option<&str>) -> Self {
        let now = Arc::new(Mutex::new(
            "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(),
        ));
        let clock = Self::clock_of(&now);
        let primary = SecretRef::new("prod", "/pbj/traefik", "CF_DNS_API_TOKEN");
        let second = SecretRef::new("prod", "/pbj/k8s", "COPY");
        let cfg = Config {
            infisical: InfisicalConfig {
                site_url: "x".into(),
                project_id: "p".into(),
            },
            cloudflare: CloudflareConfig {
                account_id: SecretRef::new("prod", "/global", "ACCT"),
                rotator_token: SecretRef::new("prod", "/global", "ROT"),
            },
            rotation: Rotation {
                interval: 30 * DAY,
                grace: 24 * HOUR,
                settle: HOUR,
                expiry: 60 * DAY,
            },
            state: SecretRef::new("prod", "/global/cf-token-rotator", "STATE"),
            ntfy: Ntfy::default(),
            consumers: vec![Consumer {
                name: "traefik-pbj".into(),
                token_name: "homelab/traefik-pbj".into(),
                disabled: false,
                targets: vec![primary.clone(), second.clone()],
                reload: vec![ReloadSpec::DocoCd {
                    url: "http://x".into(),
                    project: "traefik".into(),
                    api_key: SecretRef::new("prod", "/pbj/doco-cd", "API_SECRET"),
                    timeout: None,
                    proxy: None,
                }],
            }],
        };
        cfg.validate().unwrap();
        Self {
            cf: Arc::new(FakeCf {
                inner: Default::default(),
                clock,
                only_verify: only_verify.map(Into::into),
            }),
            now,
            store: Default::default(),
            reloaders: Default::default(),
            notes: Default::default(),
            cfg,
            primary,
            second,
        }
    }

    fn clock_of(now: &Arc<Mutex<Timestamp>>) -> Clock {
        let now = now.clone();
        Arc::new(move || *now.lock().unwrap())
    }

    fn now(&self) -> Timestamp {
        *self.now.lock().unwrap()
    }

    fn advance(&self, d: Duration) {
        let mut n = self.now.lock().unwrap();
        *n = plus(*n, d);
    }

    async fn run_with(&self, dry_run: bool, force: &[&str]) -> Result<()> {
        let mut r = Rotator::new(
            self.cfg.clone(),
            self.cf.clone(),
            self.store.clone(),
            self.reloaders.clone(),
            self.notes.clone(),
            "rotator".into(),
        );
        r.now = Self::clock_of(&self.now);
        r.dry_run = dry_run;
        r.force = force.iter().map(|s| s.to_string()).collect();
        r.verify_timeout = Duration::from_millis(30);
        r.verify_every = Duration::from_millis(5);
        r.run().await
    }

    async fn run(&self) -> Result<()> {
        self.run_with(false, &[]).await
    }

    fn state(&self) -> State {
        serde_json::from_str(&self.store.get_now(&self.cfg.state).unwrap()).unwrap()
    }

    fn calls(&self) -> Vec<String> {
        self.reloaders.calls.lock().unwrap().clone()
    }

    fn notes(&self) -> String {
        self.notes.0.lock().unwrap().join("\n")
    }

    /// An existing token named like the consumer, already deployed.
    fn bootstrap(&self) -> String {
        let id = self.cf.add(
            "homelab/traefik-pbj",
            "initial",
            plus_neg(self.now(), 10 * DAY),
        );
        self.store.put(&self.primary, "initial");
        self.store.put(&self.second, "initial");
        id
    }
}

fn plus_neg(t: Timestamp, d: Duration) -> Timestamp {
    t.checked_sub(SignedDuration::try_from(d).unwrap()).unwrap()
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn adopts_existing_token_without_reload() {
    let h = Harness::new();
    let id = h.bootstrap();
    h.run().await.unwrap();
    assert!(h.calls().is_empty());
    assert_eq!(h.state().consumers["traefik-pbj"].reloaded_token_id, id);
}

#[tokio::test]
async fn full_lifecycle() {
    let h = Harness::new();
    let old = h.bootstrap();
    h.run().await.unwrap(); // adopt

    // 25 days later the token is 35 days old: rotate.
    h.advance(25 * DAY);
    h.run().await.unwrap();
    let new_val = h.store.get_now(&h.primary).unwrap();
    assert_ne!(new_val, "initial");
    assert_eq!(h.store.get_now(&h.second).unwrap(), new_val);
    assert_eq!(h.calls(), vec![format!("doco-cd={new_val}")]);
    assert!(h.cf.exists(&old), "old token revoked before grace");
    let new_id = h.cf.id_of(&new_val);
    let new_tok = h.cf.token(&new_id);
    assert!(
        new_tok.name.starts_with("homelab/traefik-pbj @ "),
        "bad name {:?}",
        new_tok.name
    );
    assert!(new_tok.expires_on.is_some());
    assert!(h.notes().contains("Rotated: traefik-pbj"));

    // 12h later: still in grace.
    h.advance(12 * HOUR);
    h.run().await.unwrap();
    assert!(h.cf.exists(&old), "old token revoked during grace");

    // 25h after reload: revoke, and leave the current token alone.
    h.advance(13 * HOUR);
    h.run().await.unwrap();
    assert!(!h.cf.exists(&old), "old token not revoked after grace");
    assert!(h.cf.exists(&new_id), "current token was revoked");
    assert_eq!(h.calls().len(), 1, "unexpected extra reloads");
    assert!(h.notes().contains("Revoked: traefik-pbj"));
}

#[tokio::test]
async fn reload_failure_blocks_revocation_and_retries() {
    let h = Harness::new();
    let old = h.bootstrap();
    h.run().await.unwrap();

    h.reloaders.fail.store(true, Ordering::SeqCst);
    assert!(h.run_with(false, &["traefik-pbj"]).await.is_err());
    assert!(h.notes().contains("boom"));

    // Days pass with reloads failing: the old token must survive.
    h.advance(5 * DAY);
    let _ = h.run().await;
    assert!(
        h.cf.exists(&old),
        "old token revoked although reload never succeeded"
    );

    // Reload recovers; revocation waits a full grace from then.
    h.reloaders.fail.store(false, Ordering::SeqCst);
    h.run().await.unwrap();
    assert_eq!(h.calls().len(), 1);
    assert!(
        h.cf.exists(&old),
        "old token revoked without grace after late reload"
    );
    h.advance(25 * HOUR);
    h.run().await.unwrap();
    assert!(!h.cf.exists(&old));
}

#[tokio::test]
async fn old_token_still_in_use_is_not_revoked() {
    let h = Harness::new();
    let old = h.bootstrap();
    h.run().await.unwrap();
    h.run_with(false, &["traefik-pbj"]).await.unwrap();

    h.advance(25 * HOUR);
    h.cf.set_last_used(&old, plus_neg(h.now(), HOUR)); // well after the reload
    h.run().await.unwrap();
    assert!(h.cf.exists(&old), "in-use token was revoked");
    assert!(h.notes().contains("not revoking"));
}

#[tokio::test]
async fn unmanaged_and_rotator_tokens_are_never_revoked() {
    let h = Harness::new();
    h.bootstrap();
    let other = h.cf.add(
        "homelab/traefik-pbj-backup",
        "x",
        plus_neg(h.now(), 100 * DAY),
    );
    // Named like a managed token, but it is the rotator's own ID.
    h.cf.insert(CfToken {
        id: "rotator".into(),
        name: "homelab/traefik-pbj @ x".into(),
        issued_on: Some(h.now()),
        ..Default::default()
    });
    h.run().await.unwrap();
    h.run_with(false, &["traefik-pbj"]).await.unwrap();
    h.advance(48 * HOUR);
    h.run().await.unwrap();
    assert!(
        h.cf.exists(&other),
        "token with a different name was revoked"
    );
    assert!(h.cf.exists("rotator"), "rotator token was revoked");
}

#[tokio::test]
async fn dry_run_changes_nothing() {
    let h = Harness::new();
    let old = h.bootstrap();
    h.advance(60 * DAY);
    h.run_with(true, &[]).await.unwrap();
    assert!(h.cf.exists(&old));
    assert!(h.cf.deleted().is_empty());
    assert!(h.calls().is_empty());
    assert!(
        h.store.get_now(&h.cfg.state).is_none(),
        "dry run wrote state"
    );
    assert_eq!(h.store.get_now(&h.primary).unwrap(), "initial");
}

#[tokio::test]
async fn new_token_that_never_verifies_is_deleted() {
    let h = Harness::with_verify(Some("initial"));
    h.bootstrap();
    h.run().await.unwrap();
    assert!(h.run_with(false, &["all"]).await.is_err());
    assert_eq!(
        h.cf.deleted().len(),
        1,
        "unverifiable new token not deleted"
    );
    assert_eq!(
        h.store.get_now(&h.primary).unwrap(),
        "initial",
        "primary overwritten"
    );
}

#[tokio::test]
async fn misnamed_token_is_rejected() {
    let h = Harness::new();
    h.cf.add("some other name", "initial", h.now());
    h.store.put(&h.primary, "initial");
    let err = h.run().await.unwrap_err();
    assert!(format!("{err:#}").contains("rename it"), "{err:#}");
}

#[tokio::test]
async fn target_drift_is_repaired_and_reloaded() {
    let h = Harness::new();
    h.bootstrap();
    h.run().await.unwrap();
    h.store.put(&h.second, "stale");
    h.run().await.unwrap();
    assert_eq!(h.store.get_now(&h.second).unwrap(), "initial");
    assert_eq!(h.calls(), vec!["doco-cd=initial".to_string()]);
}

#[test]
fn managed_names() {
    assert!(managed_name("homelab/x", "homelab/x"));
    assert!(managed_name("homelab/x @ 2026-01-01T00:00Z", "homelab/x"));
    assert!(!managed_name("homelab/x-backup", "homelab/x"));
    assert!(!managed_name("homelab/x@1", "homelab/x"));
}
