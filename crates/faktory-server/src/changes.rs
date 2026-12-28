//! Bounded in-memory journal of model and draft changes for live clients.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
};

use serde_json::Value;
use tokio::sync::watch;

const CAPACITY: usize = 512;

#[derive(Clone, Debug)]
pub struct Change {
    pub sequence: u64,
    pub model_id: String,
    pub at: String,
    pub data: Value,
}

#[derive(Clone, Debug)]
pub struct Changes {
    boot: Arc<str>,
    entries: Arc<Mutex<VecDeque<Change>>>,
    latest: watch::Sender<u64>,
}

impl Default for Changes {
    fn default() -> Self {
        Self {
            boot: uuid::Uuid::new_v4().to_string().into(),
            entries: Arc::default(),
            latest: watch::Sender::new(0),
        }
    }
}

impl Changes {
    pub fn push(&self, model_id: &str, mut data: Value) {
        data["model_id"] = Value::String(model_id.to_owned());
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let sequence = *self.latest.borrow() + 1;
        entries.push_back(Change {
            sequence,
            model_id: model_id.to_owned(),
            at: now(),
            data,
        });
        if entries.len() > CAPACITY {
            entries.pop_front();
        }
        drop(entries);
        self.latest.send_replace(sequence);
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.latest.subscribe()
    }

    pub fn cursor(&self, sequence: u64) -> String {
        format!("{}:{sequence}", self.boot)
    }

    /// Resolve a cursor to a sequence, reporting whether changes were missed.
    pub fn resume(&self, cursor: Option<&str>) -> (u64, bool) {
        let latest = *self.latest.borrow();
        let Some(cursor) = cursor else {
            return (latest, false);
        };
        let sequence = cursor
            .strip_prefix(&*self.boot)
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|value| value.parse::<u64>().ok());
        let oldest = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .front()
            .map_or(latest, |change| change.sequence - 1);
        match sequence {
            Some(sequence) if (oldest..=latest).contains(&sequence) => (sequence, false),
            _ => (latest, true),
        }
    }

    pub fn since(&self, sequence: u64) -> Vec<Change> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|change| change.sequence > sequence)
            .cloned()
            .collect()
    }
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn replays_from_a_cursor_and_reports_gaps() {
        let changes = Changes::default();
        assert_eq!(changes.resume(None), (0, false));
        changes.push("part", json!({"kind":"model"}));
        let cursor = changes.cursor(1);
        changes.push("other", json!({"kind":"draft"}));
        assert_eq!(changes.resume(Some(&cursor)), (1, false));
        let since = changes.since(1);
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].data["model_id"], "other");
        for _ in 0..CAPACITY {
            changes.push("part", json!({"kind":"model"}));
        }
        assert_eq!(changes.resume(Some(&cursor)), (514, true));
        assert_eq!(changes.resume(Some("other-boot:3")), (514, true));
    }
}
