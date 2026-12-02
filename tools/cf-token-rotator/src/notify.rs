//! Run summaries: ntfy, or the log when ntfy is not configured.

use std::time::Duration;

use async_trait::async_trait;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Default,
    High,
}

#[async_trait]
pub trait Notifier: Send + Sync {
    async fn notify(&self, title: &str, priority: Priority, message: &str);
}

pub struct LogNotifier;

#[async_trait]
impl Notifier for LogNotifier {
    async fn notify(&self, title: &str, priority: Priority, message: &str) {
        tracing::info!(title, ?priority, message, "notify");
    }
}

pub struct NtfyNotifier {
    pub url: String,
    pub token: Option<String>,
}

#[async_trait]
impl Notifier for NtfyNotifier {
    async fn notify(&self, title: &str, priority: Priority, message: &str) {
        let (prio, tags) = match priority {
            Priority::Default => ("default", "key"),
            Priority::High => ("high", "warning"),
        };
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(err = %e, "ntfy client");
                return;
            }
        };
        let mut req = client
            .post(&self.url)
            .header("Title", title)
            .header("Priority", prio)
            .header("Tags", tags)
            .body(message.to_owned());
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => tracing::error!(status = %r.status(), "ntfy send failed"),
            Err(e) => tracing::error!(err = %e, "ntfy send failed"),
        }
    }
}
