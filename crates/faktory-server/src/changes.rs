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
    /// Changes older than `max_age_ms` are not replayed and count as missed.
    pub fn resume(&self, cursor: Option<&str>, max_age_ms: Option<u64>) -> (u64, bool) {
        let latest = *self.latest.borrow();
        let Some(cursor) = cursor else {
            return (latest, false);
        };
        let sequence = cursor
            .strip_prefix(&*self.boot)
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|value| value.parse::<u64>().ok());
        let floor = max_age_ms
            .and_then(|age| chrono::TimeDelta::try_milliseconds(i64::try_from(age).ok()?))
            .and_then(|age| chrono::Utc::now().checked_sub_signed(age))
            .map(stamp);
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let oldest = entries.front().map_or(latest, |change| change.sequence - 1);
        let expired = entries
            .iter()
            .rev()
            .find(|change| floor.as_ref().is_some_and(|floor| change.at < *floor))
            .map(|change| change.sequence);
        drop(entries);
        match sequence {
            Some(sequence) if (oldest..=latest).contains(&sequence) => match expired {
                Some(expired) if expired > sequence => (expired, true),
                _ => (sequence, false),
            },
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
    stamp(chrono::Utc::now())
}

fn stamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn replays_from_a_cursor_and_reports_gaps() {
        let changes = Changes::default();
        assert_eq!(changes.resume(None, None), (0, false));
        changes.push("part", json!({"kind":"model"}));
        let cursor = changes.cursor(1);
        changes.push("other", json!({"kind":"draft"}));
        assert_eq!(changes.resume(Some(&cursor), None), (1, false));
        assert_eq!(changes.resume(Some(&cursor), Some(3_600_000)), (1, false));
        assert_eq!(changes.resume(Some(&cursor), Some(u64::MAX)), (1, false));
        let since = changes.since(1);
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].data["model_id"], "other");
        for _ in 0..CAPACITY {
            changes.push("part", json!({"kind":"model"}));
        }
        assert_eq!(changes.resume(Some(&cursor), None), (514, true));
        assert_eq!(changes.resume(Some("other-boot:3"), None), (514, true));
    }

    #[test]
    fn does_not_replay_changes_past_the_age_limit() {
        let changes = Changes::default();
        for id in ["old", "older-gap", "new"] {
            changes.push(id, json!({"kind":"model"}));
        }
        for change in changes.entries.lock().unwrap().iter_mut().take(2) {
            change.at = "2020-01-01T00:00:00.000Z".into();
        }
        let start = changes.cursor(0);
        assert_eq!(changes.resume(Some(&start), None), (0, false));
        assert_eq!(changes.resume(Some(&start), Some(60_000)), (2, true));
        assert_eq!(changes.since(2)[0].model_id, "new");
        let current = changes.cursor(2);
        assert_eq!(changes.resume(Some(&current), Some(60_000)), (2, false));
    }
}
