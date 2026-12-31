//! Plays the Temps host against the real Agent Board binary, to check that
//! the events the board queues are accepted by the host and reach the watches
//! that should get them.
//!
//! The host side is Temps' own code from the pinned checkout: its channel to
//! a plugin, its check of each event against the plugin's declarations, and
//! its watch tables on a throwaway PostgreSQL that Docker provides. The plugin
//! is the compiled binary, started as the service Temps deploys it as.
//!
//! What this does not cover: the proxy that authenticates a caller (the calls
//! here carry the headers that proxy would set), and the step after a
//! delivery is recorded, where the host tells or wakes the watching chat.
//! A lease held through a slow decision is covered by the plugin's own tests.
//!
//! Run it with `checks/host-delivery/run.sh`. Pass `--no-lapse` to skip the
//! 80 second wait for a lease to run out.
use anyhow::{bail, ensure, Context, Result};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{process::Stdio, sync::Arc, time::Duration};
use temps_external_plugins::{endpoint::PluginEndpoint, PluginChannel};
use temps_plugin_protocol::{
    headers, PluginServiceHello, EXTERNAL_PLUGIN_PROTOCOL_VERSION, PLUGIN_HELLO_PATH,
    PLUGIN_SECRET_ENV,
};

const SECRET: &str = "delivery-check-secret-0123456789abcdef";
const ACTOR_CHAT: &str = "chat-agent";

struct Board {
    http: reqwest::Client,
    base: String,
}

impl Board {
    /// One tool call, proxied the way Temps proxies it: the secret plus the
    /// caller the host vouches for. `chat` marks a Temps Chat agent's call.
    async fn call(&self, user: i32, chat: Option<&str>, name: &str, args: Value) -> Result<Value> {
        let mut request = self
            .http
            .post(format!("{}/mcp", self.base))
            .header(headers::AUTH_SIGNATURE, SECRET)
            .header(headers::PLUGIN_NAME, "agent-board")
            .header(headers::USER_ID, user.to_string())
            .header(headers::USER_EMAIL, format!("user{user}@example.test"))
            .header(headers::USER_ROLE, "admin")
            .header(headers::USER_PERMISSIONS, "projects:read,projects:write")
            .header(headers::REQUEST_ID, format!("check-{name}"));
        if let Some(chat) = chat {
            request = request
                .header(headers::CHAT_ID, chat)
                .header(headers::AGENT_NAME, "pi");
        }
        let answer: Value = request
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let result = &answer["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        if answer.get("error").is_some() || result["isError"] == true {
            bail!("{name} refused: {answer}");
        }
        Ok(serde_json::from_str(text).unwrap_or_else(|_| json!(text)))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("temps_external_plugins=debug,warn")
        .with_writer(std::io::stderr)
        .init();
    let binary = std::env::args().nth(1).context("pass the plugin binary")?;
    let lapse = std::env::args().nth(2).as_deref() != Some("--no-lapse");
    let digest = hex::encode(Sha256::digest(std::fs::read(&binary)?));

    let database = temps_test_utils::TestDatabase::with_migrations().await?;
    let db = database.connection_arc();

    // The plugin, started as the service Temps deploys it as.
    let data = tempfile::tempdir()?;
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let log = std::fs::File::create(data.path().join("plugin.log"))?;
    let mut plugin = tokio::process::Command::new(&binary)
        .env_clear()
        .env("PORT", port.to_string())
        .env(PLUGIN_SECRET_ENV, SECRET)
        .env("TEMPS_PLUGIN_DATA_DIR", data.path().join("data"))
        .stdout(Stdio::null())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()?;
    let authority = format!("127.0.0.1:{port}");
    let base = format!("http://{authority}");
    let http = reqwest::Client::new();

    // The hello Temps reads a plugin service's manifest from.
    let mut hello = None;
    for _ in 0..100 {
        if let Ok(answer) = http
            .get(format!("{base}{PLUGIN_HELLO_PATH}"))
            .header(headers::AUTH_SIGNATURE, SECRET)
            .send()
            .await
        {
            hello = Some(
                answer
                    .error_for_status()?
                    .json::<PluginServiceHello>()
                    .await?,
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let hello = hello.context("the plugin never answered its hello")?;
    ensure!(
        hello.protocol_version == EXTERNAL_PLUGIN_PROTOCOL_VERSION,
        "protocol mismatch"
    );
    let manifest = *hello.manifest;
    println!(
        "hello: {} {} protocol {} declares {} events",
        manifest.name,
        manifest.version,
        hello.protocol_version,
        manifest.published_events.len()
    );
    for declaration in &manifest.published_events {
        ensure!(
            declaration.is_valid(),
            "host rejects declaration {}",
            declaration.event_type
        );
    }

    // The host's own channel, with the arguments its manager passes.
    let ready = Arc::new(tokio::sync::Notify::new());
    let channel = PluginChannel::connect(
        &PluginEndpoint::Tcp(authority.clone()),
        manifest.name.clone(),
        db.clone(),
        Arc::new(tokio::sync::RwLock::new(None)),
        manifest.capabilities.clone(),
        manifest.host_permissions.clone(),
        manifest.published_events.clone(),
        ready.clone(),
        digest.clone(),
        "check:agent-board".into(),
        false,
        Arc::new(tokio::sync::RwLock::new(None)),
        // The host records every host operation of a plugin; this run keeps no audit trail.
        Arc::new(tokio::sync::RwLock::new(Some(
            Arc::new(temps_core::NoopAuditLogger) as Arc<dyn temps_core::AuditLogger>,
        ))),
        SECRET,
    )
    .await
    .context("the host could not open its channel to the plugin")?;
    ensure!(channel.is_alive(), "channel closed at once");

    let rows = |sql: String| {
        let db = db.clone();
        async move {
            db.query_all(Statement::from_string(DatabaseBackend::Postgres, sql))
                .await
                .map_err(anyhow::Error::from)
        }
    };
    db.execute_unprepared(
        "INSERT INTO users(id,name,email) VALUES (9901,'Owner','owner@example.test');
         INSERT INTO sessions(id,user_id,session_token,expires_at,mfa_pending)
           VALUES(9901,9901,'synthetic-session',now()+interval '1 day',false);
         INSERT INTO ai_conversations(id,public_id,context_type,context_id,created_by) VALUES
           (9911,'chat-a','assistant','assistant',9901),(9912,'chat-b','assistant','assistant',9901),
           (9913,'chat-agent','assistant','assistant',9901),(9914,'chat-elsewhere','assistant','assistant',9901);
         UPDATE external_plugin_actors SET ai_tools_enabled=true WHERE plugin_name='agent-board';",
    )
    .await?;
    let actor = rows("SELECT id::text AS id FROM external_plugin_actors WHERE plugin_name='agent-board' AND active".into())
        .await?
        .first()
        .context("no active actor")?
        .try_get::<String>("", "id")?;

    let board = Board {
        http: http.clone(),
        base: base.clone(),
    };
    // The plugin serves its own routes once it has the channel and has run
    // its start hook, a moment after the host's side of the channel is open.
    for attempt in 0.. {
        let status = http
            .post(format!("{base}/mcp"))
            .header(headers::AUTH_SIGNATURE, SECRET)
            .json(&json!({"jsonrpc":"2.0","id":0,"method":"ping"}))
            .send()
            .await?
            .status();
        if status != reqwest::StatusCode::NOT_FOUND {
            break;
        }
        ensure!(attempt < 100, "the plugin never served its routes");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    board
        .call(1, None, "create_channel", json!({"channel":"ops"}))
        .await?;
    board
        .call(1, None, "create_channel", json!({"channel":"elsewhere"}))
        .await?;
    let channels = board
        .call(1, None, "list_channels", json!({"include_ids":true}))
        .await?;
    let channel_id = |name: &str| {
        channels
            .as_array()
            .and_then(|all| all.iter().find(|c| c["name"] == name))
            .and_then(|c| c["id"].as_i64())
            .context("channel id")
    };
    let (ops, elsewhere) = (channel_id("ops")?, channel_id("elsewhere")?);

    // A watch as the host stores one: the filter is checked against the
    // plugin's declaration and its subject is what the declaration derives.
    let watch = |conversation: i64, source: &'static str, filter: Value| {
        let declaration = manifest
            .published_events
            .iter()
            .find(|d| d.event_type == source)
            .cloned();
        let (db, actor, digest) = (db.clone(), actor.clone(), digest.clone());
        async move {
            let declaration = declaration.context("undeclared source")?;
            let subject = declaration
                .subject(&filter, true)
                .with_context(|| format!("host rejects filter {filter} for {source}"))?;
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO plugin_chat_watches(conversation_id,actor_id,digest,source,subject,predicate,mode,session_id)
                 VALUES($1,$2::uuid,$3,$4,$5,$6::jsonb,'notify',9901)",
                [conversation.into(), actor.into(), digest.into(), source.into(), subject.into(), filter.into()],
            )).await?;
            Ok::<_, anyhow::Error>(())
        }
    };
    watch(9911, "message.created.v1", json!({"channel_id":ops})).await?;
    watch(
        9911,
        "mention.created.v1",
        json!({"channel_id":ops,"mentioned":"pi"}),
    )
    .await?;
    watch(
        9912,
        "task.changed.v1",
        json!({"channel_id":ops,"status":"ready"}),
    )
    .await?;
    watch(
        9912,
        "task.changed.v1",
        json!({"channel_id":ops,"status":"done"}),
    )
    .await?;
    watch(9912, "decision.requested.v1", json!({"channel_id":ops})).await?;
    watch(9913, "message.created.v1", json!({"channel_id":ops})).await?;
    watch(
        9913,
        "task.changed.v1",
        json!({"channel_id":ops,"status":"ready"}),
    )
    .await?;
    watch(9914, "message.created.v1", json!({"channel_id":elsewhere})).await?;
    watch(
        9914,
        "task.changed.v1",
        json!({"channel_id":elsewhere,"status":"ready"}),
    )
    .await?;
    // Watches take effect for events that occur after they were made.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let agent = Some(ACTOR_CHAT);
    let task = board.call(1, agent, "create_thread", json!({"channel":"ops","title":"Ship it","body":"@pi please look at this","kind":"task"})).await?["id"].clone();
    board
        .call(
            2,
            None,
            "create_thread",
            json!({"channel":"ops","title":"Hello","body":"just saying hello","kind":"message"}),
        )
        .await?;
    let dependent = board
        .call(
            2,
            None,
            "create_thread",
            json!({"channel":"ops","title":"Announce it","body":"once it has shipped","kind":"task","depends_on":task}),
        )
        .await?["id"]
        .clone();
    board
        .call(
            1,
            agent,
            "claim_task",
            json!({"id":task,"lease_seconds":60}),
        )
        .await?;
    let asked = board
        .call(
            1,
            agent,
            "ask_decision",
            json!({"id":task,"question":"Roll out now?","options":["yes","no"]}),
        )
        .await?;
    let decision = asked["decision_id"]
        .as_i64()
        .or(asked["id"].as_i64())
        .with_context(|| format!("decision id in {asked}"))?;
    watch(
        9913,
        "decision.answered.v1",
        json!({"channel_id":ops,"decision_id":decision}),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    board
        .call(
            2,
            None,
            "answer_decision",
            json!({"decision_id":decision,"choice":"yes"}),
        )
        .await?;
    if lapse {
        // The answer gave the agent a full lease to carry on with. Cut it
        // short, so that this run sees it end.
        board
            .call(
                1,
                agent,
                "renew_task",
                json!({"id":task,"lease_seconds":60}),
            )
            .await?;
        println!("waiting for the 60 second lease to run out");
        tokio::time::sleep(Duration::from_secs(80)).await;
        board
            .call(2, None, "claim_task", json!({"id":task}))
            .await?;
    }
    board
        .call(
            if lapse { 2 } else { 1 },
            if lapse { None } else { agent },
            "complete_task",
            json!({"id":task,"body":"shipped"}),
        )
        .await?;

    // The board retries until the host acknowledges, so an empty outbox means
    // the host took every event.
    let store = data.path().join("data").join("board.sqlite");
    let waiting = || -> Result<i64> {
        let out = std::process::Command::new("sqlite3")
            .args(["-cmd", ".timeout 5000"])
            .arg(&store)
            .arg("SELECT count(*) FROM pending_events")
            .output()
            .context("the sqlite3 command reads the board's outbox")?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        text.parse()
            .with_context(|| format!("outbox count: {}", String::from_utf8_lossy(&out.stderr)))
    };
    let mut left = waiting()?;
    for _ in 0..100 {
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        left = waiting()?;
    }
    println!("plugin outbox: {left} waiting");

    let receipts = rows("SELECT count(*) AS n, count(*) FILTER (WHERE source<>'') AS matched FROM plugin_watch_events".into()).await?;
    let (total, matched): (i64, i64) = (
        receipts[0].try_get("", "n")?,
        receipts[0].try_get("", "matched")?,
    );
    println!("host receipts: {total} events accepted, {matched} matched a watch");
    println!("\ndeliveries (watching chat <- event):");
    let deliveries = rows(
        "SELECT c.public_id AS chat, e.source AS source, e.subject AS subject, coalesce(e.origin_chat_id,'-') AS origin, e.attributes::text AS attributes
         FROM plugin_watch_deliveries d JOIN plugin_chat_watches w ON w.id=d.watch_id
         JOIN ai_conversations c ON c.id=w.conversation_id
         JOIN plugin_watch_events e ON e.actor_id=w.actor_id AND e.event_id=d.event_id
         ORDER BY d.created_at, c.public_id".into(),
    ).await?;
    let mut seen: Vec<(String, String, String, Value)> = Vec::new();
    for row in &deliveries {
        let (chat, source, subject, origin, attributes): (String, String, String, String, String) = (
            row.try_get("", "chat")?,
            row.try_get("", "source")?,
            row.try_get("", "subject")?,
            row.try_get("", "origin")?,
            row.try_get("", "attributes")?,
        );
        println!("  {chat:<15} <- {source:<22} subject {subject} origin {origin:<11} {attributes}");
        seen.push((chat, source, origin, serde_json::from_str(&attributes)?));
    }
    let count = |chat: &str, source: &str, test: &dyn Fn(&str, &Value) -> bool| {
        seen.iter()
            .filter(|(c, s, origin, attributes)| {
                c == chat && s == source && test(origin, attributes)
            })
            .count()
    };
    let any = |_: &str, _: &Value| true;

    let trouble = std::fs::read_to_string(data.path().join("plugin.log"))?;
    let trouble: Vec<_> = trouble
        .lines()
        .filter(|line| {
            line.contains("\"level\":\"ERROR\"")
                || line.contains("\"level\":\"WARN\"")
                || line.contains("will retry")
        })
        .collect();
    println!("\nplugin warnings and errors: {}", trouble.len());
    for line in &trouble {
        println!("  {line}");
    }
    ensure!(trouble.is_empty(), "the plugin logged trouble");
    ensure!(left == 0, "the host left {left} events unacknowledged");
    // Three events for the task, one for the greeting, two for the task that
    // waits on it, one for the claim, three each for the question and the
    // answer, two for the result and one for what it unblocked, and two more
    // when the lease ran out and the task was claimed again.
    let queued = if lapse { 18 } else { 16 };
    ensure!(
        total == queued,
        "the host has {total} receipts for {queued} queued events"
    );
    // Six posts were made in ops: three first messages, the question, the
    // answer and the result.
    ensure!(
        count("chat-a", "message.created.v1", &any) == 6,
        "chat-a should hear every message in ops"
    );
    ensure!(
        count("chat-a", "mention.created.v1", &|_, a| a["mentioned"]
            == "pi")
            == 1,
        "one mention of pi"
    );
    // The agent's own chat is not told about what it did itself.
    ensure!(
        count("chat-agent", "message.created.v1", &|origin, _| origin
            == ACTOR_CHAT)
            == 0,
        "origin chat was told of its own event"
    );
    // The greeting, the waiting task and the answer are another person's; so
    // is the result when that person finished the task after the lease ran out.
    ensure!(
        count("chat-agent", "message.created.v1", &any) == if lapse { 4 } else { 3 },
        "the agent's chat should hear only the messages of others"
    );
    ensure!(
        count("chat-b", "decision.requested.v1", &any) == 1,
        "one decision requested"
    );
    ensure!(
        count("chat-agent", "decision.answered.v1", &|_, a| a
            ["decision_id"]
            == decision)
            == 1,
        "the asker hears its answer"
    );
    ensure!(
        count("chat-b", "task.changed.v1", &|_, a| a["status"] == "done") == 1,
        "one task done"
    );
    let ready_changes = count("chat-b", "task.changed.v1", &|_, a| a["status"] == "ready");
    ensure!(
        ready_changes == if lapse { 3 } else { 2 },
        "ready changes: {ready_changes}"
    );
    // Whoever finished the task, its chat hears of the task that unblocked:
    // that change is not its own act, so it carries no origin.
    ensure!(
        count("chat-agent", "task.changed.v1", &|origin, a| a["thread_id"]
            == dependent
            && a["status"] == "ready"
            && origin == "-")
            == 1,
        "the agent's chat hears what finishing the task unblocked"
    );
    ensure!(
        count("chat-agent", "task.changed.v1", &any) == if lapse { 2 } else { 1 },
        "the agent's chat is not told that the task it made itself is ready"
    );
    if lapse {
        ensure!(
            count("chat-b", "task.changed.v1", &|origin, a| a["thread_id"]
                == task
                && a["status"] == "ready"
                && origin == "-")
                == 1,
            "the lapsed lease reaches the watcher with no origin"
        );
    }
    ensure!(
        seen.iter().all(|(chat, ..)| chat != "chat-elsewhere"),
        "a watch on another channel was told"
    );
    ensure!(channel.is_alive(), "channel closed during the run");

    println!("\nOK: every event the board queued was accepted by the host and reached exactly the watches it should");
    plugin.kill().await.ok();
    Ok(())
}
