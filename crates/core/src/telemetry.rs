//! Best-effort Langfuse ingestion. The turn thread never opens a connection,
//! waits for queue capacity or joins the worker.
mod observations;
use std::{
    env,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use openharness_provider::ingestion::{IngestionClient, valid_host};
use openharness_tools::SecretRedactor;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DEFAULT_HOST: &str = "http://127.0.0.1:3000";
const MAX_BATCH: usize = 32;
const MAX_EVENT_BYTES: usize = 64 * 1024;
const EXIT_WAIT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    pub enabled: Option<bool>,
    pub langfuse_host: String,
    pub flush_interval_ms: u64,
    pub max_queue_size: usize,
}

fn setting(name: &str) -> Option<String> {
    [format!("OPENHARNESS_{name}"), name.to_owned()]
        .into_iter()
        .filter_map(|key| env::var(key).ok())
        .map(|v| v.trim().to_owned())
        .find(|v| !v.is_empty())
}

// Deliberately not serializable or Debug. No keys pass through TurnConfig.
struct Credentials {
    public: String,
    secret: String,
}
impl Credentials {
    fn load() -> Option<Self> {
        // Keep key pairs together if both namespaces are present.
        ["OPENHARNESS_LANGFUSE", "LANGFUSE"]
            .into_iter()
            .find_map(|prefix| {
                let key = |suffix: &str| {
                    env::var(format!("{prefix}_{suffix}_KEY"))
                        .ok()
                        .map(|v| v.trim().to_owned())
                        .filter(|v| !v.is_empty())
                };
                Some(Self {
                    public: key("PUBLIC")?,
                    secret: key("SECRET")?,
                })
            })
    }

    fn scrub(&self, value: &mut Value) {
        match value {
            Value::String(s) => {
                *s = SecretRedactor::new().redact_str(s);
                for key in [&self.public, &self.secret] {
                    if s.contains(key) {
                        *s = s.replace(key, "[REDACTED:API_KEY]");
                    }
                }
                // Only clip after redaction, so a split key cannot evade it.
                if s.len() > 16_384 {
                    let mut end = 16_384;
                    while !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    s.truncate(end);
                    s.push('…');
                }
            }
            Value::Object(fields) => {
                for field in fields.values_mut() {
                    self.scrub(field);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.scrub(item);
                }
            }
            _ => {}
        }
    }
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            langfuse_host: setting("LANGFUSE_HOST").unwrap_or_else(|| DEFAULT_HOST.into()),
            flush_interval_ms: 500,
            max_queue_size: 1024,
        }
    }
}

impl TelemetryConfig {
    pub fn resolve_host(cli: Option<String>, file: Option<String>) -> Result<String, String> {
        let host = cli
            .or_else(|| setting("LANGFUSE_HOST"))
            .or(file)
            .unwrap_or_else(|| DEFAULT_HOST.into());
        let host = host.trim_end_matches('/');
        if !valid_host(host) {
            return Err("invalid langfuse_host (expected an HTTP or HTTPS URL without credentials, query or fragment)".into());
        }
        Ok(host.to_owned())
    }

    pub fn configured(&self) -> bool {
        self.enabled != Some(false)
            && valid_host(&self.langfuse_host)
            && Credentials::load().is_some()
    }

    pub fn diagnostic(&self) -> Value {
        let mut host = Value::String(self.langfuse_host.clone());
        if let Some(keys) = Credentials::load() {
            keys.scrub(&mut host);
        }
        serde_json::json!({"configured":self.configured(),"langfuse_host":host})
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryCounters {
    pub telemetry_exported_events: u64,
    pub telemetry_dropped_events: u64,
    pub telemetry_export_errors: u64,
}

impl TelemetryCounters {
    /// The same top-level names are used for CLI output, health and snapshots.
    pub fn attach(self, value: &mut Value) {
        if !value.is_object() {
            return;
        }
        value["telemetry_exported_events"] = self.telemetry_exported_events.into();
        value["telemetry_dropped_events"] = self.telemetry_dropped_events.into();
        value["telemetry_export_errors"] = self.telemetry_export_errors.into();
    }
}

#[derive(Default)]
struct Counts {
    exported: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
}

struct Queued {
    event: Vec<u8>,
    flush: bool,
}

struct Active {
    tx: SyncSender<Queued>,
    credentials: Arc<Credentials>,
    // Only the single-use CLI shutdown path takes this receiver.
    done: Mutex<Receiver<()>>,
}

#[derive(Default)]
pub struct LangfuseExporter {
    active: Option<Active>,
    counts: Arc<Counts>,
}

impl LangfuseExporter {
    #[must_use]
    pub fn new(config: &TelemetryConfig) -> Self {
        let mut exporter = Self::default();
        if config.enabled == Some(false) {
            return exporter;
        }
        let Some(keys) = Credentials::load() else {
            return exporter;
        };
        let keys = Arc::new(keys);
        let credentials = keys.clone();
        let counts = exporter.counts.clone();
        let config = config.clone();
        let (tx, rx) = mpsc::sync_channel(config.max_queue_size.clamp(1, 65536));
        let (signal, done) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("langfuse-export".into())
            .spawn(move || {
                let client = IngestionClient::new(&config.langfuse_host);
                let interval = Duration::from_millis(config.flush_interval_ms.max(1));
                drain(rx, interval, &counts, |batch| {
                    client.as_ref()?.accepted(&keys.public, &keys.secret, batch)
                });
                let _ = signal.try_send(());
            });
        if worker.is_ok() {
            exporter.active = Some(Active {
                tx,
                credentials,
                done: Mutex::new(done),
            });
        } else {
            exporter.counts.errors.fetch_add(1, Relaxed);
        }
        exporter
    }

    pub fn counters(&self) -> TelemetryCounters {
        TelemetryCounters {
            telemetry_exported_events: self.counts.exported.load(Relaxed),
            telemetry_dropped_events: self.counts.dropped.load(Relaxed),
            telemetry_export_errors: self.counts.errors.load(Relaxed),
        }
    }

    fn enqueue(&self, mut event: Value, flush: bool) {
        let Some(active) = &self.active else { return };
        active.credentials.scrub(&mut event);
        // Bound both the number and serialized size of queued records.
        if let Ok(event) = serde_json::to_vec(&event)
            && event.len() <= MAX_EVENT_BYTES
            && active.tx.try_send(Queued { event, flush }).is_ok()
        {
            return;
        }
        self.counts.dropped.fetch_add(1, Relaxed);
    }

    /// Disconnecting the only sender drains pending work, even when the
    /// channel was full. CLI exit is the only bounded wait in the exporter.
    pub fn shutdown(mut self) -> TelemetryCounters {
        if let Some(active) = self.active.take() {
            drop(active.tx);
            if let Ok(done) = active.done.into_inner() {
                let _ = done.recv_timeout(EXIT_WAIT);
            }
        }
        self.counters()
    }
}

fn drain(
    rx: Receiver<Queued>,
    interval: Duration,
    counts: &Counts,
    mut send: impl FnMut(&[Vec<u8>]) -> Option<usize>,
) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    while let Ok(first) = rx.recv() {
        let start = Instant::now();
        let mut next = first;
        loop {
            batch.push(next.event);
            if next.flush || batch.len() == MAX_BATCH {
                break;
            }
            let remaining = interval.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining) {
                Ok(item) => next = item,
                Err(_) => break,
            }
        }
        let accepted = send(&batch).unwrap_or(0);
        counts.exported.fetch_add(accepted as u64, Relaxed);
        if accepted < batch.len() {
            counts.errors.fetch_add(1, Relaxed);
            counts
                .dropped
                .fetch_add((batch.len() - accepted) as u64, Relaxed);
        }
        batch.clear();
    }
}
