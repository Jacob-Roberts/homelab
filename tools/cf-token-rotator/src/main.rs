//! cf-token-rotator issues fresh Cloudflare API tokens, distributes them
//! through Infisical, reloads every consumer, and revokes the old tokens
//! after a grace period. See README.md.

mod cloudflare;
mod config;
mod infisical;
mod notify;
mod reload;
mod rotator;

use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use jiff::{SignedDuration, Timestamp};
use tracing::{error, info, warn};

use crate::{
    cloudflare::{Cloudflare, CloudflareClient},
    config::Config,
    infisical::{InfisicalClient, SecretStore},
    notify::{LogNotifier, Notifier, NtfyNotifier, Priority},
    reload::DefaultReloaders,
    rotator::Rotator,
};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Config file.
    #[arg(long, default_value = "/etc/cf-token-rotator/config.yaml")]
    config: PathBuf,
    /// Log what would happen without changing anything.
    #[arg(long)]
    dry_run: bool,
    /// Consumers to rotate now regardless of age, or "all".
    #[arg(long, value_delimiter = ',')]
    force: Vec<String>,
    /// Only process these consumers (default: all).
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Only validate the config file.
    #[arg(long)]
    validate: bool,
}

fn env_or_file(name: &str) -> Result<String> {
    if let Ok(v) = std::env::var(name)
        && !v.is_empty()
    {
        return Ok(v);
    }
    if let Ok(p) = std::env::var(format!("{name}_FILE")) {
        return Ok(std::fs::read_to_string(&p)
            .with_context(|| format!("read {p}"))?
            .trim()
            .to_owned());
    }
    bail!("{name} or {name}_FILE must be set")
}

async fn required(store: &dyn SecretStore, r: &config::SecretRef) -> Result<String> {
    store
        .get(r)
        .await?
        .ok_or_else(|| anyhow!("secret {r} does not exist"))
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        Ok(s) => s,
        Err(e) => {
            error!(err = %e, "install SIGTERM handler");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(45 * 60), run()) => r.unwrap_or_else(|_| Err(anyhow!("timed out after 45m"))),
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
        _ = sigterm.recv() => Err(anyhow!("terminated")),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            error!(err = format!("{e:#}"), "run failed");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let args = Args::parse();
    let cfg = Config::load(&args.config)?;
    if args.validate {
        println!("config OK");
        return Ok(());
    }
    let names: HashSet<&str> = cfg.consumers.iter().map(|c| c.name.as_str()).collect();
    for n in &args.only {
        if !names.contains(n.as_str()) {
            bail!("--only: unknown consumer {n:?}");
        }
    }
    for n in &args.force {
        if n != "all" && !names.contains(n.as_str()) {
            bail!("--force: unknown consumer {n:?}");
        }
    }

    let inf: Arc<InfisicalClient> = Arc::new(
        InfisicalClient::login(
            &cfg.infisical.site_url,
            &cfg.infisical.project_id,
            &env_or_file("INFISICAL_CLIENT_ID")?,
            &env_or_file("INFISICAL_CLIENT_SECRET")?,
        )
        .await?,
    );

    let notifier: Arc<dyn Notifier> = match &cfg.ntfy.url {
        Some(url_ref) => {
            let url = required(inf.as_ref(), url_ref).await.context("ntfy url")?;
            let token = match &cfg.ntfy.token {
                Some(t) => Some(required(inf.as_ref(), t).await.context("ntfy token")?),
                None => None,
            };
            Arc::new(NtfyNotifier { url, token })
        }
        None => Arc::new(LogNotifier),
    };

    let setup = async {
        let account_id = required(inf.as_ref(), &cfg.cloudflare.account_id)
            .await
            .context("cloudflare account id")?;
        let rotator_token = required(inf.as_ref(), &cfg.cloudflare.rotator_token)
            .await
            .context("rotator token")?;
        let cf = CloudflareClient::new(account_id, rotator_token.clone())?;
        let rotator_id = cf.verify(&rotator_token).await.context(
            "rotator token does not verify (it must be account-owned with Account API Tokens: Edit)",
        )?;
        anyhow::Ok((cf, rotator_id))
    };
    let (cf, rotator_id) = match setup.await {
        Ok(v) => v,
        Err(e) => {
            notifier
                .notify(
                    "Cloudflare token rotation needs attention",
                    Priority::High,
                    &format!("{e:#}"),
                )
                .await;
            return Err(e);
        }
    };

    // Warn before the hand-rotated rotator token lapses.
    match cf.get_token(&rotator_id).await {
        Ok(t) => {
            if t.expires_on.is_some_and(|e| {
                e.duration_since(Timestamp::now()) < SignedDuration::from_hours(30 * 24)
            }) {
                notifier
                    .notify(
                        "Cloudflare rotator token expires soon",
                        Priority::High,
                        &format!(
                            "The rotator's own token expires within 30 days. Create a new one and update {}",
                            cfg.cloudflare.rotator_token
                        ),
                    )
                    .await;
            }
        }
        Err(e) => warn!(
            err = format!("{e:#}"),
            "could not read rotator token details"
        ),
    }

    let secrets: Arc<dyn SecretStore> = inf;
    let mut rotator = Rotator::new(
        cfg,
        Arc::new(cf),
        secrets.clone(),
        Arc::new(DefaultReloaders::new(secrets)),
        notifier,
        rotator_id,
    );
    rotator.dry_run = args.dry_run;
    rotator.force = args.force.into_iter().collect();
    rotator.only = args.only.into_iter().collect();
    rotator.run().await?;
    info!(dry_run = args.dry_run, "done");
    Ok(())
}
