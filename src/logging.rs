use chrono::Utc;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp: String,
    pub level: String,
    pub target: String,
    pub message: String,
}

#[derive(Clone)]
pub struct LogHub {
    entries: Arc<RwLock<VecDeque<LogEntry>>>,
    next_id: Arc<Mutex<u64>>,
    capacity: usize,
    log_file: Arc<Mutex<Option<std::fs::File>>>,
    log_to_file: Arc<RwLock<bool>>,
    reload_handle: Arc<Mutex<Option<reload::Handle<EnvFilter, tracing_subscriber::Registry>>>>,
}

impl LogHub {
    pub fn new(capacity: usize, log_to_file: bool, log_file_path: Option<PathBuf>) -> Self {
        let file = if let Some(path) = log_file_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(path).ok()
        } else {
            None
        };

        Self {
            entries: Arc::new(RwLock::new(VecDeque::with_capacity(capacity.min(10000)))),
            next_id: Arc::new(Mutex::new(1)),
            capacity: capacity.max(200),
            log_file: Arc::new(Mutex::new(file)),
            log_to_file: Arc::new(RwLock::new(log_to_file)),
            reload_handle: Arc::new(Mutex::new(None)),
        }
    }

    pub fn push(&self, level: &str, target: &str, message: String) {
        let id = {
            let mut guard = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            let id = *guard;
            *guard += 1;
            id
        };
        let timestamp = Utc::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string();

        let should_write = *self.log_to_file.read().unwrap_or_else(|e| e.into_inner());
        if should_write {
            if let Ok(mut guard) = self.log_file.lock() {
                if let Some(file) = guard.as_mut() {
                    let _ = writeln!(file, "{} [{}] {}: {}", timestamp, level, target, message);
                }
            }
        }

        if let Ok(mut buf) = self.entries.write() {
            if buf.len() >= self.capacity {
                buf.pop_front();
            }
            buf.push_back(LogEntry {
                id,
                timestamp,
                level: level.to_string(),
                target: target.to_string(),
                message,
            });
        }
    }

    pub fn list(&self, since_id: Option<u64>, level_filter: Option<&str>, q: Option<&str>) -> Vec<LogEntry> {
        let buf = match self.entries.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let query = q.map(|s| s.to_lowercase());
        let min_rank = level_filter.map(level_rank).unwrap_or(0);

        buf.iter()
            .filter(|e| since_id.map_or(true, |id| e.id > id))
            .filter(|e| level_rank(&e.level) >= min_rank)
            .filter(|e| {
                if let Some(ref qs) = query {
                    if qs.is_empty() {
                        true
                    } else {
                        e.message.to_lowercase().contains(qs) || e.target.to_lowercase().contains(qs)
                    }
                } else {
                    true
                }
            })
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        if let Ok(mut buf) = self.entries.write() {
            buf.clear();
        }
    }

    pub fn set_level(&self, level: &str) -> Result<(), String> {
        let filter = EnvFilter::try_new(format!("{},hyper=info,tower_http=info", level))
            .or_else(|_| EnvFilter::try_new(level))
            .map_err(|e| e.to_string())?;
        if let Ok(guard) = self.reload_handle.lock() {
            if let Some(ref handle) = *guard {
                handle.reload(filter).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    pub fn set_log_to_file(&self, enabled: bool) {
        if let Ok(mut guard) = self.log_to_file.write() {
            *guard = enabled;
        }
    }
}

fn level_rank(level: &str) -> u8 {
    match level.to_ascii_uppercase().as_str() {
        "TRACE" => 1,
        "DEBUG" => 2,
        "INFO" => 3,
        "WARN" | "WARNING" => 4,
        "ERROR" => 5,
        _ => 0,
    }
}

struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: Vec::new(),
        }
    }

    fn finish(self) -> String {
        if self.fields.is_empty() {
            self.message
        } else if self.message.is_empty() {
            self.fields.join(" ")
        } else {
            format!("{} | {}", self.message, self.fields.join(" "))
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{:?}", value);
        } else {
            self.fields.push(format!("{}={:?}", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{}={}", field.name(), value));
        }
    }
}

struct HubLayer {
    hub: LogHub,
}

impl<S: Subscriber> Layer<S> for HubLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);
        self.hub.push(meta.level().as_str(), meta.target(), visitor.finish());
    }
}

pub fn init_logging(level: &str, log_to_file: bool, capacity: usize, log_file_path: Option<PathBuf>) -> LogHub {
    let hub = LogHub::new(capacity, log_to_file, log_file_path);

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{},hyper=info,tower_http=info", level)));
    let (filter_layer, reload_handle) = reload::Layer::new(env_filter);
    if let Ok(mut guard) = hub.reload_handle.lock() {
        *guard = Some(reload_handle);
    }

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_thread_ids(false)
        .with_level(true);

    let hub_layer = HubLayer { hub: hub.clone() };

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .with(hub_layer)
        .init();

    hub
}
