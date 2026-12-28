//! Live notices about models, drafts and requests.

use std::time::Duration;

use mcp::{McpEventDefinition, McpEventList, McpEventMessage, McpEventStreamRequest};
use tokio::{sync::Semaphore, time::Instant};

use super::{
    Deserialize, FaktoryMcp, ServerContext, ServerError, ServerResult, Value, json, uniform,
};

static STREAMS: Semaphore = Semaphore::const_new(32);
const LIFETIME: Duration = Duration::from_mins(5);
const HEARTBEAT: Duration = Duration::from_secs(15);
const EVENTS: [(&str, Option<&str>, &str); 4] = [
    (
        "faktory.changed",
        None,
        "Any model, draft or request changed.",
    ),
    (
        "model.changed",
        Some("model"),
        "A saved model was created, renamed, edited, rendered or deleted.",
    ),
    (
        "work.changed",
        Some("work"),
        "A draft started building, built, failed, was saved or was discarded.",
    ),
    (
        "request.changed",
        Some("request"),
        "Someone asked for a change to a model, or a request was answered.",
    ),
];

// OpenCode skips an event type when a schema has a `pattern`.
pub(super) fn list() -> McpEventList {
    let object = |value: Value| value.as_object().cloned();
    McpEventList {
        events: EVENTS
            .iter()
            .map(|(name, _, description)| McpEventDefinition {
                name: (*name).into(),
                description: Some(format!(
                    "{description} Read the linked resource for details. Replays up to 512 recent notices from a cursor; after a truncated start, read again."
                )),
                input_schema: object(json!({
                    "type":"object","properties":{"model_id":{
                        "type":"string","maxLength":64,"description":"Only this model."
                    }},
                    "additionalProperties":false
                })),
                payload_schema: object(json!({
                    "type":"object","required":["kind","model_id","uri"],
                    "properties":{
                        "kind":{"enum":["model","work","request"]},
                        "model_id":{"type":"string"},"uri":{"type":"string"},
                        "state":{"type":"string"},"revision":{"type":"string"},
                        "step":{"type":"integer"},"note":{"type":"string"}
                    }
                })),
                delivery: Some(vec!["push".into()]),
            })
            .collect(),
        next_cursor: None,
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    model_id: Option<String>,
}

pub(super) async fn stream(
    server: FaktoryMcp,
    request: McpEventStreamRequest,
    context: ServerContext,
) -> ServerResult<()> {
    let invalid = || ServerError::invalid_params("invalid event stream arguments");
    let (name, kind, _) = EVENTS
        .iter()
        .find(|(name, _, _)| *name == request.name)
        .ok_or_else(invalid)?;
    let filter: Filter =
        serde_json::from_value(Value::Object(request.arguments.unwrap_or_default()))
            .map_err(|_| invalid())?;
    let _permit = STREAMS
        .try_acquire()
        .map_err(|_| ServerError::internal("event stream capacity exhausted"))?;
    let deadline = Instant::now() + LIFETIME;
    let changes = server.repository.changes();
    let mut latest = changes.subscribe();
    let (mut sequence, truncated) = changes.resume(request.cursor.as_deref(), request.max_age_ms);
    bounded(context.notify(
        "notifications/events/active",
        Some(active(&changes.cursor(sequence), truncated)),
    ))
    .await?;
    loop {
        latest.borrow_and_update();
        for change in changes.since(sequence) {
            sequence = change.sequence;
            let shown = change.data["kind"].as_str();
            if kind.is_some() && shown != *kind
                || filter
                    .model_id
                    .as_ref()
                    .is_some_and(|id| *id != change.model_id)
            {
                continue;
            }
            let mut data = change.data.clone();
            let base = uniform::model_uri(&change.model_id);
            data["uri"] = json!(match shown {
                Some("work") => format!("{base}/work"),
                Some("request") => format!("{base}/requests"),
                _ => base,
            });
            let cursor = changes.cursor(sequence);
            send(
                &context,
                McpEventMessage::Event {
                    event_id: cursor.clone(),
                    name: (*name).into(),
                    timestamp: change.at,
                    data,
                    cursor: Some(cursor),
                },
            )
            .await?;
        }
        tokio::select! {
            () = context.cancelled() => return Ok(()),
            () = tokio::time::sleep_until(deadline) => return Ok(()),
            waited = tokio::time::timeout(HEARTBEAT, latest.changed()) => {
                if waited.is_err() {
                    let cursor = Some(changes.cursor(sequence));
                    send(&context, McpEventMessage::Heartbeat { cursor }).await?;
                }
            }
        }
    }
}

/// The library's own `active` message has no `heartbeatMs`, and `OpenCode` refuses one without it.
fn active(cursor: &str, truncated: bool) -> Value {
    json!({
        "cursor": cursor,
        "truncated": truncated,
        "heartbeatMs": u64::try_from(HEARTBEAT.as_millis()).unwrap_or(u64::MAX),
    })
}

async fn send(context: &ServerContext, message: McpEventMessage) -> ServerResult<()> {
    bounded(context.event(message)).await
}

async fn bounded<E>(sent: impl Future<Output = Result<(), E>>) -> ServerResult<()> {
    tokio::time::timeout(Duration::from_secs(10), sent)
        .await
        .map_err(|_| ServerError::internal("event stream expired"))?
        .map_err(|_| ServerError::internal("event stream closed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opened_stream_grants_a_heartbeat() {
        assert_eq!(
            active("a:1", true),
            json!({"cursor": "a:1", "truncated": true, "heartbeatMs": 15000})
        );
    }

    #[test]
    fn event_types_are_ones_opencode_accepts() {
        let list = json!(list());
        for event in list["events"].as_array().unwrap() {
            assert_eq!(event["delivery"], json!(["push"]));
            assert_eq!(event["inputSchema"]["type"], "object");
            assert_eq!(event["payloadSchema"]["type"], "object");
        }
        assert!(!list.to_string().contains("\"pattern\""));
    }
}
