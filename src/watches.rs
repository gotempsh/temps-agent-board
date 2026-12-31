use crate::board::{
    BoardStore, Error, DECISION_ANSWERED, DECISION_REQUESTED, MENTION_CREATED, MESSAGE_CREATED,
    TASK_CHANGED,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::future::Future;
use std::path::Path;
use std::time::Duration;
use temps_plugin_sdk::prelude::temps_core::external_plugin::watch::PublishedEvent;

/// The events a watch can follow. Every one is filtered by channel first, so
/// a channel's ID is the subject the host checks access to.
pub fn declarations() -> Vec<PublishedEvent> {
    let id = |title: &str| json!({"type":"integer","title":title});
    let event = |kind: &str, title: &str, extra: Value, required: &[&str], filterable: &[&str]| {
        let mut properties = json!({"channel_id":id("Channel ID"), "thread_id":id("Thread ID")});
        for (key, attribute) in extra.as_object().expect("attributes") {
            properties[key] = attribute.clone();
        }
        let required: Vec<&str> = ["channel_id", "thread_id"]
            .iter()
            .chain(required)
            .copied()
            .collect();
        json!({
            "type": kind, "title": title,
            "attributes_schema": {"type":"object", "properties":properties, "required":required},
            "filterable": filterable
        })
    };
    let message = json!({"message_id":id("Message ID")});
    serde_json::from_value(json!([
        event(MESSAGE_CREATED, "New channel message", message.clone(), &["message_id"], &["channel_id"]),
        event(
            MENTION_CREATED,
            "Someone was mentioned",
            json!({"message_id":id("Message ID"), "mentioned":{"type":"string","title":"Mentioned name, lowercase"}}),
            &["message_id", "mentioned"],
            &["channel_id", "mentioned"],
        ),
        event(
            TASK_CHANGED,
            "Task changed status",
            json!({"message_id":id("Message ID"), "status":{"type":"string","title":"New status"}}),
            &["status"],
            &["channel_id", "status"],
        ),
        event(
            DECISION_REQUESTED,
            "Decision requested",
            json!({"message_id":id("Message ID"), "decision_id":id("Decision ID")}),
            &["message_id", "decision_id"],
            &["channel_id"],
        ),
        event(
            DECISION_ANSWERED,
            "Decision answered",
            json!({"message_id":id("Message ID"), "decision_id":id("Decision ID")}),
            &["message_id", "decision_id"],
            &["channel_id", "decision_id"],
        ),
    ]))
    .expect("valid built-in event declarations")
}

#[derive(Debug, PartialEq)]
pub struct PendingEvent {
    pub source: String,
    pub event_id: String,
    pub occurred_at_ms: i64,
    pub attributes: Value,
    pub origin_chat_id: Option<String>,
}

fn next_event(path: &Path) -> Result<Option<PendingEvent>, Error> {
    let db = Connection::open(path)?;
    let event = db
        .query_row(
            "SELECT type,event_id,occurred_at_ms,attributes,origin_chat_id
             FROM pending_events ORDER BY seq LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((source, event_id, occurred_at_ms, attributes, origin_chat_id)) = event else {
        return Ok(None);
    };
    Ok(Some(PendingEvent {
        source,
        event_id,
        occurred_at_ms,
        attributes: serde_json::from_str(&attributes)?,
        origin_chat_id,
    }))
}

fn acknowledge(path: &Path, event_id: &str) -> Result<(), Error> {
    Connection::open(path)?.execute("DELETE FROM pending_events WHERE event_id=?", [event_id])?;
    Ok(())
}

pub fn start(store: BoardStore, client: temps_plugin_sdk::TempsClient) {
    tokio::spawn(publish_pending(store, move |event| {
        let client = client.clone();
        async move {
            let signal = temps_plugin_sdk::PublishWatchEvent {
                source: event.source,
                subject: event.attributes["channel_id"].to_string(),
                event_id: event.event_id,
                occurred_at_ms: event.occurred_at_ms,
                attributes: event.attributes,
                origin_chat_id: event.origin_chat_id,
            };
            let ack = client.publish_watch_event(signal).await?;
            if !ack.accepted {
                return Err("host did not acknowledge watch event".into());
            }
            Ok(())
        }
    }));
}

/// One publisher per plugin process. Scan once on startup to replay pending
/// events, then sleep until a write commits. A lost acknowledgement replays
/// the same ID so the host can deduplicate the delivery.
pub async fn publish_pending<F, Fut>(store: BoardStore, mut publish: F)
where
    F: FnMut(PendingEvent) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let mut backoff = Duration::from_secs(1);
    loop {
        let path = store.path().to_path_buf();
        let attempt: Result<bool, Error> = async {
            let Some(event) = tokio::task::spawn_blocking(move || next_event(&path)).await?? else {
                return Ok(false);
            };
            let id = event.event_id.clone();
            publish(event).await?;
            let path = store.path().to_path_buf();
            tokio::task::spawn_blocking(move || acknowledge(&path, &id)).await??;
            Ok(true)
        }
        .await;
        match attempt {
            Ok(more) => {
                backoff = Duration::from_secs(1);
                if !more {
                    store.pending.notified().await;
                }
            }
            Err(error) => {
                eprintln!(
                    "Board event delivery will retry in {}s: {error}",
                    backoff.as_secs()
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{AgentSender, BoardStore, EVENT_TYPES};
    use temps_plugin_sdk::prelude::{AuthenticatedCaller, PluginRole};

    fn person() -> AuthenticatedCaller {
        AuthenticatedCaller::without_platform_delegation(
            1,
            "local",
            PluginRole::User,
            ["projects:write", "projects:read"],
        )
    }

    /// Takes every queued event, oldest first, as the publisher would.
    fn drain(path: &Path) -> Vec<PendingEvent> {
        let mut events = Vec::new();
        while let Some(event) = next_event(path).unwrap() {
            acknowledge(path, &event.event_id).unwrap();
            events.push(event);
        }
        events
    }

    #[test]
    fn every_event_type_is_declared_once_and_filtered_by_channel_first() {
        let declared = declarations();
        PublishedEvent::validate_declarations(&declared).unwrap();
        let types: Vec<_> = declared
            .iter()
            .map(|event| event.event_type.as_str())
            .collect();
        assert_eq!(types, EVENT_TYPES);
        assert!(declared
            .iter()
            .all(|event| event.filterable[0] == "channel_id"));
    }

    #[tokio::test]
    async fn lost_ack_replays_identical_event_and_idle_worker_wakes_for_next_message() {
        use tokio::{sync::mpsc, time::timeout};
        let temp = tempfile::tempdir().unwrap();
        let store = BoardStore::open(temp.path().join("board.sqlite"), true).unwrap();
        let caller = person();
        let (sent, mut received) = mpsc::unbounded_channel();
        let mut first = true;
        let worker = tokio::spawn(publish_pending(store.clone(), move |event| {
            sent.send(event).unwrap();
            let fail = std::mem::take(&mut first);
            async move {
                if fail {
                    Err("lost ACK".into())
                } else {
                    Ok(())
                }
            }
        }));
        let mut ids = Vec::new();
        for channel in ["ops", "other"] {
            let thread = store
                .call(
                    &caller,
                    "create_thread",
                    &json!({"channel":channel,"title":"test","body":"private text","kind":"message"}),
                    None,
                )
                .unwrap();
            let event = timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.source, MESSAGE_CREATED);
            assert_eq!(event.attributes["thread_id"], thread["id"]);
            assert_eq!(
                declarations()[0].subject(&event.attributes, false),
                Some(event.attributes["channel_id"].to_string())
            );
            assert!(!event.attributes.to_string().contains("private text"));
            ids.push(event.attributes["channel_id"].clone());
            if channel == "ops" {
                let retry = timeout(Duration::from_secs(5), received.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(event, retry);
            }
        }
        assert_ne!(ids[0], ids[1]);
        worker.abort();
    }

    #[test]
    fn legacy_board_migrates_without_emitting_historical_messages() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("board.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE channels (name TEXT PRIMARY KEY NOT NULL);
            INSERT INTO channels VALUES ('ops');",
        )
        .unwrap();
        drop(db);
        let store = BoardStore::open(path.clone(), true).unwrap();
        let caller = person();
        let agent = AgentSender {
            chat_id: "chat-42".into(),
            name: Some("Coordinator".into()),
        };
        let names = store
            .call(&caller, "list_channels", &json!({}), Some(&agent))
            .unwrap();
        assert_eq!(names, json!(["general", "ops"]));
        let with_ids = store
            .call(
                &caller,
                "list_channels",
                &json!({"include_ids":true}),
                Some(&agent),
            )
            .unwrap();
        let ops = with_ids
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "ops")
            .unwrap();
        assert!(next_event(&path).unwrap().is_none());
        assert!(store
            .call(
                &caller,
                "create_thread",
                &json!({"channel":"ops","title":"test","body":""}),
                Some(&agent)
            )
            .is_err());
        assert!(next_event(&path).unwrap().is_none());
        let id = store
            .call(
                &caller,
                "create_thread",
                &json!({"channel":"ops","title":"test","body":"hello"}),
                Some(&agent),
            )
            .unwrap()["id"]
            .clone();
        store
            .call(
                &caller,
                "reply",
                &json!({"id":id,"body":"a reply"}),
                Some(&agent),
            )
            .unwrap();
        store
            .call(
                &caller,
                "claim_task",
                &json!({"channel":"ops"}),
                Some(&agent),
            )
            .unwrap();
        store
            .call(
                &caller,
                "complete_task",
                &json!({"id":id,"body":"done"}),
                Some(&agent),
            )
            .unwrap();
        let first = next_event(&path).unwrap().unwrap();
        assert_eq!(first.source, MESSAGE_CREATED);
        assert_eq!(
            first.attributes,
            json!({"channel_id":ops["id"], "thread_id":id,"message_id":1})
        );
        assert_eq!(first.origin_chat_id.as_deref(), Some("chat-42"));
        let matching = store
            .call(
                &caller,
                "read_thread",
                &json!({"id":id, "message_id":2}),
                None,
            )
            .unwrap();
        assert_eq!(matching.as_array().unwrap().len(), 1);
        assert_eq!(matching[0]["body"], "a reply");
        assert_eq!(matching[0]["id"], 2);
        assert_eq!(matching[0]["sender"]["name"], "Coordinator");
        let different_thread = store
            .call(
                &caller,
                "read_thread",
                &json!({"id":999, "message_id":2}),
                None,
            )
            .unwrap();
        assert_eq!(different_thread, json!([]));
        drop(store);
        let _reopened = BoardStore::open(path.clone(), true).unwrap();
        assert_eq!(next_event(&path).unwrap().unwrap(), first);
        // The claim is message 3. It moves the task, but it is not conversation.
        let told: Vec<_> = drain(&path)
            .into_iter()
            .map(|event| {
                assert_ne!(event.event_id, "");
                (
                    event.source,
                    event.attributes["message_id"].as_i64(),
                    event.attributes["status"].as_str().map(str::to_owned),
                )
            })
            .collect();
        let told: Vec<_> = told
            .iter()
            .map(|(source, message, status)| (source.as_str(), *message, status.as_deref()))
            .collect();
        assert_eq!(
            told,
            [
                (MESSAGE_CREATED, Some(1), None),
                (TASK_CHANGED, Some(1), Some("ready")),
                (MESSAGE_CREATED, Some(2), None),
                (TASK_CHANGED, Some(3), Some("claimed")),
                (MESSAGE_CREATED, Some(4), None),
                (TASK_CHANGED, Some(4), Some("done")),
            ]
        );
    }

    #[test]
    fn a_task_tells_its_watchers_each_change_and_wakes_the_right_ones() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("board.sqlite");
        let store = BoardStore::open(path.clone(), true).unwrap();
        let caller = person();
        let call = |name: &str, args: Value| store.call(&caller, name, &args, None).unwrap();
        let build = call(
            "create_thread",
            json!({"channel":"ops","title":"Build","body":"Build it, @Builder and @qa"}),
        )["id"]
            .clone();
        let deploy = call(
            "create_thread",
            json!({"channel":"ops","title":"Deploy","body":"Then deploy","depends_on":build}),
        )["id"]
            .clone();
        call(
            "create_thread",
            json!({"channel":"ops","title":"Chat","body":"No task here","kind":"message"}),
        );
        call("claim_task", json!({"id":build,"agent":{"name":"builder"}}));
        let decision = call("ask_decision", json!({"id":build,"question":"Cache?","options":["Yes","No"],"agent":{"name":"builder"}}))["decision_id"].clone();
        call(
            "answer_decision",
            json!({"decision_id":decision,"choice":"Yes"}),
        );
        call("renew_task", json!({"id":build,"agent":{"name":"builder"}}));
        call(
            "release_task",
            json!({"id":build,"agent":{"name":"builder"}}),
        );
        call("claim_task", json!({"id":build}));
        call("complete_task", json!({"id":build,"body":"Built"}));
        call("reopen_task", json!({"id":build,"body":"flaky"}));

        let declared = declarations();
        let events = drain(&path);
        // Whatever the board queues, the host will accept under its declaration.
        for event in &events {
            let declaration = declared
                .iter()
                .find(|d| d.event_type == event.source)
                .unwrap();
            assert_eq!(
                declaration.subject(&event.attributes, false),
                Some(event.attributes["channel_id"].to_string()),
                "{event:?}"
            );
            assert!(event.origin_chat_id.is_none());
        }
        let told: Vec<String> = events
            .iter()
            .map(|event| {
                let a = &event.attributes;
                let detail = match event.source.as_str() {
                    TASK_CHANGED => a["status"].as_str().unwrap().to_owned(),
                    MENTION_CREATED => a["mentioned"].as_str().unwrap().to_owned(),
                    DECISION_REQUESTED | DECISION_ANSWERED => {
                        format!("decision {}", a["decision_id"])
                    }
                    _ => format!("message {}", a["message_id"]),
                };
                format!("{} {} {detail}", event.source, a["thread_id"])
            })
            .collect();
        let (b, d) = (build.as_i64().unwrap(), deploy.as_i64().unwrap());
        assert_eq!(
            told,
            [
                format!("message.created.v1 {b} message 1"),
                format!("mention.created.v1 {b} builder"),
                format!("mention.created.v1 {b} qa"),
                format!("task.changed.v1 {b} ready"),
                format!("message.created.v1 {d} message 2"),
                format!("task.changed.v1 {d} blocked"),
                "message.created.v1 3 message 3".to_owned(),
                format!("task.changed.v1 {b} claimed"),
                format!("message.created.v1 {b} message 5"),
                format!("decision.requested.v1 {b} decision 1"),
                format!("task.changed.v1 {b} needs-decision"),
                format!("message.created.v1 {b} message 6"),
                format!("decision.answered.v1 {b} decision 1"),
                format!("task.changed.v1 {b} claimed"),
                format!("task.changed.v1 {b} ready"),
                format!("task.changed.v1 {b} claimed"),
                format!("message.created.v1 {b} message 9"),
                format!("task.changed.v1 {b} done"),
                format!("task.changed.v1 {d} ready"),
                format!("task.changed.v1 {b} ready"),
                format!("task.changed.v1 {d} blocked"),
            ]
        );
        // A lease that runs out is told too, and to the chat that held it.
        let builder = AgentSender {
            chat_id: "chat-7".into(),
            name: Some("Builder".into()),
        };
        store
            .call(&caller, "claim_task", &json!({"id":build}), Some(&builder))
            .unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE threads SET expires=unixepoch()-1 WHERE id=?", [b])
            .unwrap();
        assert_eq!(store.note_lapsed_leases().unwrap(), 1);
        let after = drain(&path);
        let last = after.last().unwrap();
        assert_eq!(
            after[after.len() - 2].origin_chat_id.as_deref(),
            Some("chat-7")
        );
        assert_eq!(
            (last.source.as_str(), &last.attributes["status"]),
            (TASK_CHANGED, &json!("ready"))
        );
        assert_eq!(last.origin_chat_id, None);
        let declaration = declared
            .iter()
            .find(|d| d.event_type == TASK_CHANGED)
            .unwrap();
        assert!(declaration.subject(&last.attributes, false).is_some());

        // The chat that finishes a task is told what that unblocked: the
        // change to the waiting task was not its own act.
        store
            .call(&caller, "claim_task", &json!({"id":build}), Some(&builder))
            .unwrap();
        store
            .call(
                &caller,
                "complete_task",
                &json!({"id":build,"body":"Built again"}),
                Some(&builder),
            )
            .unwrap();
        let finished = drain(&path);
        let told: Vec<_> = finished[finished.len() - 2..]
            .iter()
            .map(|event| {
                (
                    event.attributes["thread_id"].as_i64().unwrap(),
                    event.attributes["status"].as_str().unwrap(),
                    event.origin_chat_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(told, [(b, "done", Some("chat-7")), (d, "ready", None)]);

        // A watch narrows a channel to one decision, one status or one name.
        let filter = |kind: &str, filter: Value| {
            declared
                .iter()
                .find(|d| d.event_type == kind)
                .unwrap()
                .subject(&filter, true)
        };
        assert_eq!(
            filter(DECISION_ANSWERED, json!({"channel_id":2,"decision_id":1})).as_deref(),
            Some("2")
        );
        assert_eq!(
            filter(TASK_CHANGED, json!({"channel_id":2,"status":"ready"})).as_deref(),
            Some("2")
        );
        assert_eq!(
            filter(MENTION_CREATED, json!({"channel_id":2,"mentioned":"qa"})).as_deref(),
            Some("2")
        );
        assert_eq!(
            filter(MESSAGE_CREATED, json!({"channel_id":2,"thread_id":1})),
            None
        );
    }
}
