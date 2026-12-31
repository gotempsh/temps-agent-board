use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use temps_plugin_sdk::prelude::*;
use tokio::sync::Notify;

/// The schema as 0.1.1 left it. Later changes are numbered migrations.
const BASELINE: &str = include_str!("schema.sql");
const MIGRATION_2: &str = include_str!("migrations/002.sql");
const SCHEMA_VERSION: i64 = 2;
const CATALOG: &str = include_str!("tools.json");

pub(crate) const MESSAGE_CREATED: &str = "message.created.v1";
pub(crate) const MENTION_CREATED: &str = "mention.created.v1";
pub(crate) const TASK_CHANGED: &str = "task.changed.v1";
pub(crate) const DECISION_REQUESTED: &str = "decision.requested.v1";
pub(crate) const DECISION_ANSWERED: &str = "decision.answered.v1";
/// Every event the board publishes. Each one's subject is a channel ID.
pub(crate) const EVENT_TYPES: [&str; 5] = [
    MESSAGE_CREATED,
    MENTION_CREATED,
    TASK_CHANGED,
    DECISION_REQUESTED,
    DECISION_ANSWERED,
];

/// The columns `row_sender` reads, for a message and its `message_agents` row.
fn author_columns(message: &str, agent: &str) -> String {
    format!("{agent}.chat_id,{agent}.name,{message}.sender_email,{message}.declared_agent,{message}.declared_model")
}

fn catalog() -> Vec<Value> {
    serde_json::from_str(CATALOG).expect("valid board catalog")
}

/// Decides the HTTP method a tool is served under and the permission it needs.
fn is_read(name: &str) -> bool {
    matches!(
        name,
        "list_threads" | "read_thread" | "list_channels" | "catch_up" | "list_decisions"
    )
}

// The preview example compiles this file too and has no host to describe its
// tools to, so there this function goes unused.
#[allow(dead_code)]
pub fn ai_schema() -> utoipa::openapi::OpenApi {
    let mut paths = serde_json::Map::new();
    for tool in catalog() {
        let name = tool["name"].as_str().expect("tool name");
        let schema = &tool["inputSchema"];
        let mut operation = json!({
            "operationId":name, "summary":tool["description"], "x-temps-ai-tool":{},
            "responses":{"200":{"description":"Board operation result"}}
        });
        let method = if is_read(name) {
            let parameters: Vec<_> = schema["properties"].as_object().expect("properties").iter()
                .map(|(key, property)| json!({"name":key,"in":"query","schema":property,
                    "required":schema["required"].as_array().is_some_and(|keys| keys.iter().any(|item| item.as_str()==Some(key.as_str()))) }))
                .collect();
            operation["parameters"] = json!(parameters);
            "get"
        } else {
            operation["requestBody"] =
                json!({"required":true,"content":{"application/json":{"schema":schema}}});
            "post"
        };
        paths.insert(format!("/tools/{name}"), json!({(method):operation}));
    }
    serde_json::from_value(json!({"openapi":"3.1.0","info":{"title":"Agent Board","version":env!("CARGO_PKG_VERSION")},"paths":paths}))
        .expect("valid board OpenAPI schema")
}

fn authorized(caller: &AuthenticatedCaller, name: &str) -> bool {
    caller.is_admin()
        || caller.has_permission(if is_read(name) {
            PluginPermission::PROJECTS_READ
        } else {
            PluginPermission::PROJECTS_WRITE
        })
}

#[derive(Clone)]
pub struct BoardStore {
    path: PathBuf,
    pub(crate) pending: Arc<Notify>,
    publish_events: bool,
}

impl BoardStore {
    pub fn open(path: PathBuf, publish_events: bool) -> Result<Self, Error> {
        let mut db = Connection::open(&path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err("This board was written by a newer Agent Board".into());
        }
        // Boards from before migrations were numbered carry version 0, whatever
        // shape they are in, so this step probes for what it has to change.
        if version < 1 {
            let legacy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('channels') WHERE name='name')
                 AND NOT EXISTS(SELECT 1 FROM pragma_table_info('channels') WHERE name='id')",
                [],
                |row| row.get(0),
            )?;
            if legacy {
                tx.execute_batch(
                    "ALTER TABLE channels RENAME TO legacy_channels;
                    CREATE TABLE channels (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL);
                    INSERT INTO channels(id,name) SELECT rowid,name FROM legacy_channels;
                    DROP TABLE legacy_channels;",
                )?;
            }
            tx.execute_batch(BASELINE)?;
            let has_sender_email: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name='sender_email')",
                [],
                |row| row.get(0),
            )?;
            if !has_sender_email {
                tx.execute_batch("ALTER TABLE messages ADD COLUMN sender_email TEXT")?;
            }
        }
        if version < 2 {
            tx.execute_batch(MIGRATION_2)?;
        }
        tx.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))?;
        tx.commit()?;
        Ok(Self {
            path,
            pending: Arc::new(Notify::new()),
            publish_events,
        })
    }

    pub(crate) fn call(
        &self,
        caller: &AuthenticatedCaller,
        name: &str,
        args: &Value,
        sender: Option<&AgentSender>,
    ) -> Result<Value, Error> {
        let result = run(self, caller, sender, name, args)?;
        if !is_read(name) {
            self.pending.notify_one();
        }
        Ok(result)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Notes in its thread each lease that ran out since the last look, as a
    /// state change by whoever held it, and tells watchers where the task
    /// stands now. A lease ends by the clock, so nothing else would say so.
    pub(crate) fn note_lapsed_leases(&self) -> Result<usize, Error> {
        let mut database = Connection::open(self.path())?;
        database.busy_timeout(std::time::Duration::from_secs(5))?;
        database.execute_batch("PRAGMA foreign_keys=ON")?;
        let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lapsed = note_lapses(&tx, self.publish_events, None)?;
        if lapsed > 0 {
            tx.execute("UPDATE board_state SET revision=revision+1", [])?;
        }
        tx.commit()?;
        if lapsed > 0 {
            self.pending.notify_one();
        }
        Ok(lapsed)
    }

    fn channel_name(&self, id: i64) -> rusqlite::Result<Option<String>> {
        Connection::open(self.path())?
            .query_row("SELECT name FROM channels WHERE id=?", [id], |row| {
                row.get(0)
            })
            .optional()
    }
}

/// Notes each lease that ran out and was not yet noted, in `only` or in every
/// thread, and returns how many it found.
fn note_lapses(tx: &Transaction<'_>, publish: bool, only: Option<i64>) -> Result<usize, Error> {
    let lapsed = tx
        .prepare(
            "SELECT t.id,t.owner,t.holder FROM threads t JOIN overview o ON o.id=t.id
             WHERE t.kind='task' AND t.done=0 AND t.expires>0 AND t.expires<=unixepoch()
             AND t.lapse_told=0 AND NOT o.held AND (?1 IS NULL OR t.id=?1) ORDER BY t.id",
        )?
        .query_map([only], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i32>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (thread, owner, holder) in &lapsed {
        let holder: Value = holder
            .as_deref()
            .and_then(|holder| serde_json::from_str(holder).ok())
            .unwrap_or_default();
        let declared = holder["kind"] == "declared-agent";
        tx.execute(
            "INSERT INTO messages(thread,actor,body,sender_email,kind,declared_agent,declared_model)
             VALUES (?,?,'let the lease run out',?,'system',?,?)",
            params![
                thread,
                owner.unwrap_or(0),
                holder["email"].as_str(),
                holder["name"].as_str().filter(|_| declared),
                holder["model"].as_str().filter(|_| declared),
            ],
        )?;
        let message = tx.last_insert_rowid();
        if let Some(chat_id) = holder["chat_id"].as_str() {
            tx.execute(
                "INSERT INTO message_agents(message_id,chat_id,name) VALUES (?,?,?)",
                params![message, chat_id, holder["name"].as_str()],
            )?;
        }
        tx.execute("UPDATE threads SET lapse_told=1 WHERE id=?", [thread])?;
        if publish {
            let status: Option<String> =
                tx.query_row("SELECT status FROM overview WHERE id=?", [thread], |row| {
                    row.get(0)
                })?;
            if let Some(status) = status {
                // No origin: the agent that lost the lease should hear of it too.
                queue_event(
                    tx,
                    TASK_CHANGED,
                    *thread,
                    json!({"status":status,"message_id":message}),
                    None,
                )?;
            }
        }
    }
    Ok(lapsed.len())
}

/// Looks for lapsed leases every 15 seconds, a quarter of the shortest lease.
pub fn watch_leases(store: BoardStore) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            let board = store.clone();
            match tokio::task::spawn_blocking(move || board.note_lapsed_leases()).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("Board could not note lapsed leases: {error}"),
                Err(error) => eprintln!("Board lease check failed: {error}"),
            }
        }
    });
}

async fn ai_call(
    store: BoardStore,
    caller: AuthenticatedCaller,
    name: String,
    args: Value,
    sender: Option<AgentSender>,
) -> Response {
    if !authorized(&caller, &name) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match tokio::task::spawn_blocking(move || store.call(&caller, &name, &args, sender.as_ref()))
        .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":error.to_string()})),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub fn router_with(store: BoardStore, endpoint: axum::routing::MethodRouter<BoardStore>) -> Router {
    let mut routes = Router::new();
    for tool in catalog() {
        let name = tool["name"].as_str().expect("tool name").to_owned();
        let route = format!("/tools/{name}");
        let handler = if is_read(&name) {
            let schema = tool["inputSchema"].clone();
            get(
                move |State(path),
                      caller: AuthenticatedCaller,
                      Query(query): Query<HashMap<String, String>>| async move {
                    let Some(args) = query_args(&schema, query) else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    ai_call(path, caller, name, args, None).await
                },
            )
        } else {
            post(
                move |State(path), caller: AuthenticatedCaller, headers: HeaderMap, Json(args)| {
                    ai_call(
                        path,
                        caller,
                        name,
                        args,
                        AgentSender::from_headers(&headers),
                    )
                },
            )
        };
        routes = routes.route(&route, handler);
    }
    routes
        // The page's addresses are relative to `ui/`, so it is served there only.
        .route(
            "/ui",
            get(|| async { axum::response::Redirect::permanent("ui/") }),
        )
        .route("/ui/", get(ui))
        .route(
            "/assets/board.css",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/css")],
                    include_str!("../web/dist/board.css"),
                )
            }),
        )
        .route(
            "/assets/board.js",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../web/dist/board.js"),
                )
            }),
        )
        .route("/watch-subjects", get(watch_subject_access))
        .route("/mcp", endpoint)
        .with_state(store)
}

/// A query string carries text only, so each value is read as the type the
/// tool declares for it. `None` when a value is not of that type.
fn query_args(schema: &Value, query: HashMap<String, String>) -> Option<Value> {
    let mut args = serde_json::Map::new();
    for (key, raw) in query {
        let value = match schema["properties"][&key]["type"].as_str() {
            Some("integer") => Value::from(raw.parse::<i64>().ok()?),
            Some("boolean") => Value::from(raw.parse::<bool>().ok()?),
            _ => Value::String(raw),
        };
        args.insert(key, value);
    }
    Some(Value::Object(args))
}

#[derive(Deserialize)]
struct WatchScope {
    source: String,
    subject: String,
}

async fn watch_subject_access(
    State(store): State<BoardStore>,
    caller: AuthenticatedCaller,
    Query(scope): Query<WatchScope>,
) -> Response {
    if !authorized(&caller, "list_channels") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(channel_id) = scope.subject.parse::<i64>() else {
        return Json(json!({"allowed":false})).into_response();
    };
    if !EVENT_TYPES.contains(&scope.source.as_str())
        || channel_id <= 0
        || scope.subject != channel_id.to_string()
    {
        return Json(json!({"allowed":false})).into_response();
    }
    match tokio::task::spawn_blocking(move || store.channel_name(channel_id)).await {
        Ok(Ok(Some(name))) => {
            Json(json!({"allowed":true, "label":format!("#{name}")})).into_response()
        }
        Ok(Ok(None)) => Json(json!({"allowed":false})).into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// An agent the Temps host names: the chat a request was sent from.
#[derive(Debug)]
pub(crate) struct AgentSender {
    pub(crate) chat_id: String,
    pub(crate) name: Option<String>,
}

impl AgentSender {
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let chat_id = headers
            .get(temps_core::external_plugin::headers::CHAT_ID)?
            .to_str()
            .ok()?
            .trim();
        if chat_id.is_empty() {
            return None;
        }
        let name = headers
            .get("x-temps-agent-name")
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        Some(Self {
            chat_id: chat_id.to_owned(),
            name: name.map(str::to_owned),
        })
    }
}

/// Who a write is from: the authenticated person, acting themselves, through
/// an agent the host names, or through one that named itself in `agent`.
struct Author<'a> {
    caller: &'a AuthenticatedCaller,
    chat: Option<&'a AgentSender>,
    declared: Option<(String, Option<String>)>,
}

impl<'a> Author<'a> {
    fn new(
        caller: &'a AuthenticatedCaller,
        chat: Option<&'a AgentSender>,
        args: &Value,
    ) -> Result<Self, Error> {
        // The host's word wins: a named chat cannot rename itself.
        let declared = match args.get("agent").filter(|agent| !agent.is_null()) {
            Some(agent) if chat.is_none() => {
                let name = agent["name"].as_str().ok_or("Expected agent.name")?;
                let model = match &agent["model"] {
                    Value::Null => None,
                    model => Some(model.as_str().ok_or("Expected text for agent.model")?),
                };
                Some((
                    short(name, "agent.name")?.to_owned(),
                    model
                        .map(|model| short(model, "agent.model"))
                        .transpose()?
                        .map(str::to_owned),
                ))
            }
            _ => None,
        };
        Ok(Self {
            caller,
            chat,
            declared,
        })
    }

    /// Tells one agent of a person from another. A declared name is the
    /// client's own word, so this keeps cooperating agents apart; it is not
    /// a boundary between them.
    fn key(&self) -> Option<String> {
        match (self.chat, &self.declared) {
            (Some(chat), _) => Some(format!("chat:{}", chat.chat_id)),
            (None, Some((name, _))) => Some(format!("declared:{name}")),
            (None, None) => None,
        }
    }

    fn email(&self) -> Option<&str> {
        let email = self.caller.email.trim();
        (self.chat.is_none() && !email.is_empty()).then_some(email)
    }

    fn shown(&self) -> Option<Value> {
        sender(
            self.chat.map(|chat| chat.chat_id.clone()),
            self.chat.and_then(|chat| chat.name.clone()),
            self.email().map(str::to_owned),
            self.declared.as_ref().map(|(name, _)| name.clone()),
            self.declared.as_ref().and_then(|(_, model)| model.clone()),
        )
    }

    /// How an answer reached the board. `person` is the caller's own
    /// credentials with no agent named: the board page, or a client that did
    /// not say what it is.
    fn via(&self) -> &'static str {
        match (self.chat, &self.declared) {
            (Some(_), _) => "temps-chat-agent",
            (None, Some(_)) => "declared-agent",
            (None, None) => "person",
        }
    }
}

// The numeric actor stays available to clients independently of display attribution.
fn sender(
    chat_id: Option<String>,
    chat_name: Option<String>,
    email: Option<String>,
    declared: Option<String>,
    model: Option<String>,
) -> Option<Value> {
    if let Some(chat_id) = chat_id {
        let name = chat_name.unwrap_or_else(|| format!("Chat agent {chat_id}"));
        return Some(json!({"kind":"agent","chat_id":chat_id,"name":name}));
    }
    if let Some(name) = declared {
        let mut agent = json!({"kind":"declared-agent","name":name});
        if let Some(model) = model {
            agent["model"] = json!(model);
        }
        if let Some(email) = email {
            agent["email"] = json!(email);
        }
        return Some(agent);
    }
    email.map(|email| json!({"kind":"user","email":email}))
}

/// Reads the `author_columns` starting at `col`.
fn row_sender(row: &rusqlite::Row<'_>, col: usize) -> rusqlite::Result<Option<Value>> {
    Ok(sender(
        row.get(col)?,
        row.get(col + 1)?,
        row.get(col + 2)?,
        row.get(col + 3)?,
        row.get(col + 4)?,
    ))
}

async fn ui() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

pub async fn mcp(
    State(store): State<BoardStore>,
    caller: AuthenticatedCaller,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let id = &request["id"];
    let fail = |code, message| {
        Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
            .into_response()
    };
    if request["jsonrpc"] != "2.0" || !request["method"].is_string() {
        return fail(-32600, "Invalid request");
    }
    if request.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let tools: Value = serde_json::from_str(CATALOG).expect("valid tool catalog");
    let result = match request["method"].as_str() {
        Some("initialize") => {
            json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"temps-agent-board","version":env!("CARGO_PKG_VERSION")}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":tools}),
        Some("tools/call") => {
            let name = request["params"]["name"].as_str().unwrap_or("").to_owned();
            if !tools
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name)
            {
                return fail(-32602, "Unknown tool");
            }
            if !authorized(&caller, &name) {
                return StatusCode::FORBIDDEN.into_response();
            }
            let args = request["params"]["arguments"].clone();
            let sender = AgentSender::from_headers(&headers);
            let outcome = tokio::task::spawn_blocking(move || {
                store.call(&caller, &name, &args, sender.as_ref())
            })
            .await;
            match outcome {
                Ok(Ok(value)) => json!({"content":[{"type":"text","text":value.to_string()}]}),
                Ok(Err(error)) => {
                    json!({"isError":true,"content":[{"type":"text","text":error.to_string()}]})
                }
                Err(_) => return fail(-32603, "Board worker failed"),
            }
        }
        _ => return fail(-32601, "Unknown method"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;

fn field<'a>(args: &'a Value, key: &str) -> Result<&'a str, Error> {
    args[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 8192)
        .ok_or_else(|| format!("Invalid {key}").into())
}

/// An optional text argument; absent and null are the same.
fn text<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Error> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("Expected text for {key}").into()),
    }
}

fn integer(args: &Value, key: &str) -> Result<Option<i64>, Error> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("Expected an integer for {key}").into()),
    }
}

fn flag(args: &Value, key: &str) -> Result<Option<bool>, Error> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("Expected boolean {key}").into()),
    }
}

/// A name or label: one line of up to 80 characters.
fn short<'a>(value: &'a str, key: &str) -> Result<&'a str, Error> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 80 || value.chars().any(char::is_control) {
        return Err(format!("Use up to 80 characters on one line for {key}").into());
    }
    Ok(value)
}

/// The page size a caller asked for, if it asked for one.
fn page(args: &Value) -> Result<Option<i64>, Error> {
    match integer(args, "limit")? {
        Some(limit) if !(1..=200).contains(&limit) => Err("limit must be between 1 and 200".into()),
        limit => Ok(limit),
    }
}

/// What SQLite reads as no limit. The two reads that 0.1 had return everything
/// unless the caller asks for a page, so a client written for 0.1 sees no less.
const EVERYTHING: i64 = -1;

/// How long a lease runs when its holder names no length.
const DEFAULT_LEASE: i64 = 900;

fn lease(args: &Value) -> Result<i64, Error> {
    match integer(args, "lease_seconds")? {
        None => Ok(DEFAULT_LEASE),
        Some(seconds) if (60..=3600).contains(&seconds) => Ok(seconds),
        Some(_) => Err("lease_seconds must be between 60 and 3600".into()),
    }
}

/// The names a message addresses with `@name`, lowercased, each once. An `@`
/// inside a word, as in an email address, is not a mention.
fn mentions(body: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut previous: Option<char> = None;
    for (index, character) in body.char_indices() {
        let starts = character == '@'
            && !previous.is_some_and(|p| p.is_alphanumeric() || "._-@".contains(p));
        previous = Some(character);
        if !starts || found.len() == 10 {
            continue;
        }
        let rest = &body[index + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)))
            .unwrap_or(rest.len());
        let name = rest[..end].trim_end_matches('.').to_ascii_lowercase();
        if !name.is_empty() && name.len() <= 80 && !found.contains(&name) {
            found.push(name);
        }
    }
    found
}

/// Queues an event in the transaction that made the change it reports.
/// `origin` is the chat that caused it, which the host does not wake for it.
fn queue_event(
    tx: &Transaction<'_>,
    kind: &str,
    thread: i64,
    mut attributes: Value,
    origin: Option<&str>,
) -> Result<(), Error> {
    let channel: i64 = tx.query_row(
        "SELECT c.id FROM threads t JOIN channels c ON c.name=t.channel WHERE t.id=?",
        [thread],
        |row| row.get(0),
    )?;
    attributes["channel_id"] = json!(channel);
    attributes["thread_id"] = json!(thread);
    tx.execute(
        "INSERT INTO pending_events(type,attributes,origin_chat_id) VALUES (?,?,?)",
        params![kind, attributes.to_string(), origin],
    )?;
    Ok(())
}

/// One tool call: its transaction and who is making it.
struct Session<'a, 'c> {
    tx: &'a Transaction<'c>,
    publish: bool,
    author: Author<'a>,
}

impl Session<'_, '_> {
    /// `None` for a message thread, which has no status.
    fn status(&self, thread: i64) -> Result<Option<String>, Error> {
        self.tx
            .query_row("SELECT status FROM overview WHERE id=?", [thread], |row| {
                row.get::<_, Option<String>>(0)
            })
            .optional()?
            .ok_or_else(|| "Thread not found".into())
    }

    fn emit(&self, kind: &str, thread: i64, attributes: Value) -> Result<(), Error> {
        if !self.publish {
            return Ok(());
        }
        let origin = self.author.chat.map(|chat| chat.chat_id.as_str());
        queue_event(self.tx, kind, thread, attributes, origin)
    }

    /// Appends a message. `system` messages record a state change; they are
    /// part of the thread but are not announced as new conversation.
    fn post(&self, thread: i64, body: &str, kind: &str) -> Result<i64, Error> {
        let declared = self.author.declared.as_ref();
        self.tx.execute(
            "INSERT INTO messages(thread,actor,body,sender_email,kind,declared_agent,declared_model)
             VALUES (?,?,?,?,?,?,?)",
            params![
                thread,
                self.author.caller.user_id,
                body,
                self.author.email(),
                kind,
                declared.map(|(name, _)| name),
                declared.and_then(|(_, model)| model.as_ref()),
            ],
        )?;
        let id = self.tx.last_insert_rowid();
        if let Some(agent) = self.author.chat {
            self.tx.execute(
                "INSERT INTO message_agents(message_id,chat_id,name) VALUES (?,?,?)",
                params![id, agent.chat_id, agent.name],
            )?;
        }
        if kind != "system" {
            self.emit(MESSAGE_CREATED, thread, json!({"message_id":id}))?;
            for name in mentions(body) {
                self.emit(
                    MENTION_CREATED,
                    thread,
                    json!({"message_id":id,"mentioned":name}),
                )?;
            }
        }
        Ok(id)
    }

    /// Reports the status a task has now, after a change that may have moved it.
    fn task_changed(&self, thread: i64, message: Option<i64>) -> Result<(), Error> {
        self.task_moved(thread, None, message)
    }

    /// Reports the status a task has now, unless it is still `before`. A
    /// question on a finished task, or one of two answers, moves nothing.
    fn task_moved(
        &self,
        thread: i64,
        before: Option<&str>,
        message: Option<i64>,
    ) -> Result<(), Error> {
        if !self.publish {
            return Ok(());
        }
        let Some(status) = self.status(thread)? else {
            return Ok(());
        };
        if before == Some(status.as_str()) {
            return Ok(());
        }
        let mut attributes = json!({"status":status});
        if let Some(message) = message {
            attributes["message_id"] = json!(message);
        }
        self.emit(TASK_CHANGED, thread, attributes)
    }

    /// Finishing or reopening a task unblocks or blocks the tasks that wait on it.
    fn dependents_changed(&self, thread: i64) -> Result<(), Error> {
        if !self.publish {
            return Ok(());
        }
        let mut statement = self
            .tx
            .prepare("SELECT id FROM threads WHERE dependency=? AND kind='task' AND done=0")?;
        let waiting = statement
            .query_map([thread], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for id in waiting {
            if let Some(status) = self.status(id)? {
                // No origin: the chat that finished or reopened the task did
                // not touch these, and should hear what became of them too.
                queue_event(self.tx, TASK_CHANGED, id, json!({"status":status}), None)?;
            }
        }
        Ok(())
    }

    /// Applies `change` only while this author holds the task's lease, which
    /// includes the time the task waits on a decision. A lease taken before
    /// holders were recorded belongs to any agent of its user.
    fn while_held(&self, thread: i64, change: &str) -> Result<(), Error> {
        let changed = self.tx.execute(
            &format!(
                "UPDATE threads SET {change} WHERE id=?3 AND kind='task' AND done=0
                 AND (SELECT held FROM overview WHERE id=?3)
                 AND owner=?1 AND (owner_agent IS ?2 OR holder IS NULL)"
            ),
            params![self.author.caller.user_id, self.author.key(), thread],
        )?;
        if changed == 0 {
            return Err("Active lease required".into());
        }
        Ok(())
    }
}

fn run(
    store: &BoardStore,
    caller: &AuthenticatedCaller,
    sender: Option<&AgentSender>,
    name: &str,
    args: &Value,
) -> Result<Value, Error> {
    let mut database = Connection::open(store.path())?;
    database.busy_timeout(std::time::Duration::from_secs(5))?;
    database.execute_batch("PRAGMA foreign_keys=ON")?;
    let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let board = Session {
        tx: &tx,
        publish: store.publish_events,
        author: Author::new(
            caller,
            sender,
            if is_read(name) { &Value::Null } else { args },
        )?,
    };
    let actor = caller.user_id;
    let thread = || {
        args["id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or("Expected a positive thread id")
    };
    let result = match name {
        "create_channel" => {
            let channel = field(args, "channel")?;
            if channel.starts_with('#')
                || channel.chars().count() > 80
                || channel.chars().any(char::is_control)
            {
                return Err("Use a channel name of up to 80 characters without a leading #".into());
            }
            if tx.execute("INSERT OR IGNORE INTO channels(name) VALUES (?)", [channel])? == 0 {
                return Err("A channel with that name already exists".into());
            }
            json!({"name":channel})
        }
        "list_channels" => {
            let mut statement =
                tx.prepare("SELECT name,id FROM channels ORDER BY name COLLATE NOCASE")?;
            let include_ids = flag(args, "include_ids")?.unwrap_or(false);
            let rows = statement.query_map([], |row| {
                let name: String = row.get(0)?;
                Ok(if include_ids {
                    json!({"id":row.get::<_, i64>(1)?, "name":name})
                } else {
                    json!(name)
                })
            })?;
            json!(rows.collect::<Result<Vec<_>, _>>()?)
        }
        "create_thread" => {
            let kind = match text(args, "kind")? {
                None | Some("task") => "task",
                Some("message") => "message",
                Some(_) => return Err("kind is task or message".into()),
            };
            let label = text(args, "label")?.map(str::trim).unwrap_or("");
            let dependency = integer(args, "depends_on")?;
            if kind == "message" && (dependency.is_some() || !label.is_empty()) {
                return Err("Only a task takes a label or depends_on".into());
            }
            if !label.is_empty() {
                short(label, "label")?;
            }
            if let Some(dependency) = dependency {
                let waits_on: Option<String> = tx
                    .query_row("SELECT kind FROM threads WHERE id=?", [dependency], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if waits_on.as_deref() != Some("task") {
                    return Err("depends_on must name an existing task".into());
                }
            }
            tx.execute(
                "INSERT OR IGNORE INTO channels(name) VALUES (?)",
                [field(args, "channel")?],
            )?;
            tx.execute(
                "INSERT INTO threads(channel,title,label,dependency,kind) VALUES (?,?,?,?,?)",
                params![
                    field(args, "channel")?,
                    field(args, "title")?,
                    label,
                    dependency,
                    kind
                ],
            )?;
            let id = tx.last_insert_rowid();
            let message = board.post(id, field(args, "body")?, "message")?;
            board.task_changed(id, Some(message))?;
            json!({"id":id})
        }
        "list_threads" => {
            let preview = flag(args, "preview")?.unwrap_or(false);
            let author = author_columns("m", "a");
            let mut statement = tx.prepare(&format!(
                "SELECT t.id,t.channel,t.title,t.label,t.kind,t.status,t.owner,t.holder,
                    t.lease_expires,t.dependency,m.actor,m.body,m.created,
                    (SELECT count(*) FROM messages WHERE thread=t.id AND id>m.id AND kind<>'system'),
                    (SELECT max(id) FROM messages WHERE thread=t.id), {author}
                 FROM overview t JOIN messages m ON m.id=(SELECT min(id) FROM messages WHERE thread=t.id)
                 LEFT JOIN message_agents a ON a.message_id=m.id
                 WHERE (?1 IS NULL OR t.channel=?1) AND (?2 IS NULL OR t.status=?2)
                   AND (?3 IS NULL OR t.kind=?3) AND (?4 IS NULL OR t.id<?4)
                 ORDER BY t.id DESC LIMIT ?5"
            ))?;
            let rows = statement.query_map(
                params![
                    text(args, "channel")?,
                    text(args, "status")?,
                    text(args, "kind")?,
                    integer(args, "before_id")?,
                    page(args)?.unwrap_or(EVERYTHING)
                ],
                |row| {
                    let kind: String = row.get(4)?;
                    let body: String = row.get(11)?;
                    let cut = preview
                        .then(|| body.char_indices().nth(280).map(|(index, _)| index))
                        .flatten();
                    let mut thread = json!({
                        "id":row.get::<_,i64>(0)?, "channel":row.get::<_,String>(1)?,
                        "title":row.get::<_,String>(2)?, "kind":kind,
                        "actor":row.get::<_,i32>(10)?, "body":&body[..cut.unwrap_or(body.len())],
                        "created":row.get::<_,i64>(12)?, "replies":row.get::<_,i64>(13)?,
                        "last_message_id":row.get::<_,i64>(14)?
                    });
                    if cut.is_some() {
                        thread["body_truncated"] = json!(true);
                    }
                    if kind == "task" {
                        thread["label"] = json!(row.get::<_, String>(3)?);
                        thread["status"] = json!(row.get::<_, Option<String>>(5)?);
                        thread["owner"] = json!(row.get::<_, Option<i32>>(6)?);
                        thread["depends_on"] = json!(row.get::<_, Option<i64>>(9)?);
                        let holder = row.get::<_, Option<String>>(7)?;
                        if let Some(holder) =
                            holder.and_then(|holder| serde_json::from_str::<Value>(&holder).ok())
                        {
                            thread["holder"] = holder;
                        }
                        if let Some(expires) = row.get::<_, Option<i64>>(8)? {
                            thread["lease_expires"] = json!(expires);
                        }
                    }
                    if let Some(sender) = row_sender(row, 15)? {
                        thread["sender"] = sender;
                    }
                    Ok(thread)
                },
            )?;
            json!(rows.collect::<Result<Vec<_>, _>>()?)
        }
        "read_thread" => {
            let author = author_columns("m", "a");
            let mut statement = tx.prepare(&format!(
                "SELECT m.id,m.actor,m.body,m.created,m.kind,d.id,d.options,d.choice, {author}
                 FROM messages m LEFT JOIN message_agents a ON a.message_id=m.id
                 LEFT JOIN decisions d ON d.question_message=m.id
                 WHERE m.thread=?1 AND (?2 IS NULL OR m.id=?2) AND (?3 IS NULL OR m.id>?3)
                 ORDER BY m.id LIMIT ?4"
            ))?;
            let rows = statement.query_map(
                params![
                    thread()?,
                    integer(args, "message_id")?,
                    integer(args, "after_id")?,
                    page(args)?.unwrap_or(EVERYTHING)
                ],
                |row| {
                    let mut message = json!({
                        "id":row.get::<_,i64>(0)?,
                        "actor":row.get::<_,i32>(1)?,
                        "body":row.get::<_,String>(2)?,
                        "created":row.get::<_,i64>(3)?
                    });
                    let kind: String = row.get(4)?;
                    if kind != "message" {
                        message["kind"] = json!(kind);
                    }
                    if let Some(decision) = row.get::<_, Option<i64>>(5)? {
                        let options: String = row.get(6)?;
                        message["decision"] = json!({
                            "id":decision,
                            "options":serde_json::from_str::<Value>(&options).unwrap_or_default(),
                            "choice":row.get::<_,Option<String>>(7)?
                        });
                    }
                    if let Some(sender) = row_sender(row, 8)? {
                        message["sender"] = sender;
                    }
                    Ok(message)
                },
            )?;
            json!(rows.collect::<Result<Vec<_>, _>>()?)
        }
        "catch_up" => {
            let channel = text(args, "channel")?;
            let mut summary = json!({
                "cursor":tx.query_row("SELECT coalesce(max(id),0) FROM messages", [], |row| row.get::<_,i64>(0))?,
                "revision":tx.query_row("SELECT revision FROM board_state", [], |row| row.get::<_,i64>(0))?
            });
            if let Some(after) = integer(args, "after_id")? {
                // One answer names at most 50 threads. When more have changed
                // it covers the oldest changes only and its cursor stops where
                // they end, so the next call continues without a gap.
                let beyond: Option<i64> = tx
                    .query_row(
                        "SELECT min(m.id) FROM threads t JOIN messages m ON m.thread=t.id AND m.id>?1
                         WHERE (?2 IS NULL OR t.channel=?2)
                         GROUP BY t.id ORDER BY min(m.id) LIMIT 1 OFFSET 50",
                        params![after, channel],
                        |row| row.get(0),
                    )
                    .optional()?;
                let through = match beyond {
                    Some(beyond) => {
                        summary["cursor"] = json!(beyond - 1);
                        summary["more_updated"] = json!(true);
                        beyond - 1
                    }
                    None => i64::MAX,
                };
                let mut statement = tx.prepare(
                    "SELECT t.id,t.channel,t.title,t.kind,t.status,count(m.id),max(m.id)
                     FROM overview t JOIN messages m ON m.thread=t.id AND m.id>?1 AND m.id<=?3
                     WHERE (?2 IS NULL OR t.channel=?2)
                     GROUP BY t.id ORDER BY max(m.id) DESC",
                )?;
                let updated = statement
                    .query_map(params![after, channel, through], |row| {
                        let mut thread = json!({
                            "id":row.get::<_,i64>(0)?, "channel":row.get::<_,String>(1)?,
                            "title":row.get::<_,String>(2)?, "kind":row.get::<_,String>(3)?,
                            "new_messages":row.get::<_,i64>(5)?, "last_message_id":row.get::<_,i64>(6)?
                        });
                        if let Some(status) = row.get::<_, Option<String>>(4)? {
                            thread["status"] = json!(status);
                        }
                        Ok(thread)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                summary["updated"] = json!(updated);
            }
            let mut counts = serde_json::Map::new();
            let mut statement = tx.prepare(
                "SELECT status,count(*) FROM overview
                 WHERE kind='task' AND status<>'done' AND (?1 IS NULL OR channel=?1) GROUP BY status",
            )?;
            for row in statement.query_map([channel], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })? {
                let (status, count) = row?;
                counts.insert(status, json!(count));
            }
            let mut tasks = json!({"counts":counts});
            // Oldest first: the order claim_task hands tasks out in.
            let mut statement = tx.prepare(
                "SELECT id,channel,title,label FROM overview
                 WHERE kind='task' AND status=?1 AND (?2 IS NULL OR channel=?2) ORDER BY id LIMIT 25",
            )?;
            for status in ["ready", "blocked", "needs-decision"] {
                let rows = statement.query_map(params![status, channel], |row| {
                    let mut task = json!({
                        "id":row.get::<_,i64>(0)?, "channel":row.get::<_,String>(1)?,
                        "title":row.get::<_,String>(2)?
                    });
                    let label: String = row.get(3)?;
                    if !label.is_empty() {
                        task["label"] = json!(label);
                    }
                    Ok(task)
                })?;
                tasks[status] = json!(rows.collect::<Result<Vec<_>, _>>()?);
            }
            summary["tasks"] = tasks;
            let mut statement = tx.prepare(
                "SELECT d.id,d.thread,t.channel,q.body,d.options FROM decisions d
                 JOIN threads t ON t.id=d.thread JOIN messages q ON q.id=d.question_message
                 WHERE d.choice IS NULL AND (?1 IS NULL OR t.channel=?1) ORDER BY d.id LIMIT 25",
            )?;
            let open = statement.query_map([channel], |row| {
                let options: String = row.get(4)?;
                Ok(json!({
                    "id":row.get::<_,i64>(0)?, "thread_id":row.get::<_,i64>(1)?,
                    "channel":row.get::<_,String>(2)?, "question":row.get::<_,String>(3)?,
                    "options":serde_json::from_str::<Value>(&options).unwrap_or_default()
                }))
            })?;
            summary["open_decisions"] = json!(open.collect::<Result<Vec<_>, _>>()?);
            summary
        }
        "claim_task" => {
            let seconds = lease(args)?;
            let id = match integer(args, "id")? {
                Some(id) => match board.status(id)?.as_deref() {
                    Some("ready") => id,
                    Some(status) => return Err(format!("Task is {status}").into()),
                    None => return Err("That thread is a message, not a task".into()),
                },
                None => {
                    let channel = text(args, "channel")?.ok_or("Pass id, or channel")?;
                    tx.query_row(
                        "SELECT id FROM overview WHERE channel=?1 AND status='ready'
                         AND (?2 IS NULL OR label=?2) ORDER BY id LIMIT 1",
                        params![channel, text(args, "label")?],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or("No ready task")?
                }
            };
            tx.execute(
                "UPDATE threads SET owner=?,owner_agent=?,holder=?,lapse_told=0,expires=unixepoch()+? WHERE id=?",
                params![
                    actor,
                    board.author.key(),
                    board.author.shown().map(|holder| holder.to_string()),
                    seconds,
                    id
                ],
            )?;
            let message = board.post(id, "claimed this task", "system")?;
            board.task_changed(id, Some(message))?;
            json!({"id":id,"lease_seconds":seconds})
        }
        "renew_task" => {
            let (id, seconds) = (thread()?, lease(args)?);
            board.while_held(id, &format!("expires=unixepoch()+{seconds}"))?;
            json!({"id":id,"lease_seconds":seconds})
        }
        "complete_task" => {
            let id = thread()?;
            let body = field(args, "body")?;
            board.while_held(id, "done=1,expires=unixepoch()+900")?;
            let message = board.post(id, body, "message")?;
            board.task_changed(id, Some(message))?;
            board.dependents_changed(id)?;
            json!({"id":id})
        }
        "release_task" => {
            let id = thread()?;
            let note = text(args, "body")?
                .map(str::trim)
                .filter(|note| !note.is_empty());
            if note.is_some() {
                field(args, "body")?;
            }
            board.while_held(id, "expires=0")?;
            let message = board.post(
                id,
                &note.map_or("released this task".to_owned(), |note| {
                    format!("released this task: {note}")
                }),
                "system",
            )?;
            board.task_changed(id, Some(message))?;
            json!({"id":id})
        }
        "reopen_task" => {
            let id = thread()?;
            let reason = field(args, "body")?;
            if board.status(id)?.as_deref() != Some("done") {
                return Err("Only a done task can be reopened".into());
            }
            tx.execute(
                "UPDATE threads SET done=0,expires=0,owner=NULL,owner_agent=NULL,holder=NULL WHERE id=?",
                [id],
            )?;
            let message = board.post(id, &format!("reopened this task: {reason}"), "system")?;
            board.task_changed(id, Some(message))?;
            board.dependents_changed(id)?;
            json!({"id":id})
        }
        "convert_to_task" => {
            let id = thread()?;
            let label = text(args, "label")?.map(str::trim).unwrap_or("");
            if !label.is_empty() {
                short(label, "label")?;
            }
            if board.status(id)?.is_some() {
                return Err("That thread is already a task".into());
            }
            tx.execute(
                "UPDATE threads SET kind='task',label=? WHERE id=?",
                params![label, id],
            )?;
            let message = board.post(id, "made this a task", "system")?;
            board.task_changed(id, Some(message))?;
            json!({"id":id})
        }
        "reply" => {
            let id = thread()?;
            board.status(id)?;
            board.post(id, field(args, "body")?, "message")?;
            json!({"id":id})
        }
        "ask_decision" => {
            let id = thread()?;
            board.status(id)?;
            // A lease that already ran out is over, even if the 15-second
            // look has not said so yet. Saying so now keeps the wait that
            // starts here from holding it for its old holder.
            note_lapses(&tx, board.publish, Some(id))?;
            let before = board.status(id)?;
            let question = field(args, "question")?;
            let options = args["options"]
                .as_array()
                .ok_or("Expected a list of options")?
                .iter()
                .map(|option| {
                    option.as_str().map(str::trim).filter(|option| {
                        !option.is_empty()
                            && option.chars().count() <= 120
                            && !option.chars().any(char::is_control)
                    })
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("Each option is 1 to 120 characters on one line")?;
            if !(2..=6).contains(&options.len()) {
                return Err("Offer between 2 and 6 options".into());
            }
            if options
                .iter()
                .enumerate()
                .any(|(index, option)| options[..index].contains(option))
            {
                return Err("Each option must differ from the others".into());
            }
            let supersedes = integer(args, "supersedes")?;
            if let Some(earlier) = supersedes {
                let settled: Option<bool> = tx
                    .query_row(
                        "SELECT choice IS NOT NULL FROM decisions WHERE id=? AND thread=?",
                        params![earlier, id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if settled != Some(true) {
                    return Err("supersedes must name an answered decision in this thread".into());
                }
            }
            let message = board.post(id, question, "decision")?;
            tx.execute(
                "INSERT INTO decisions(thread,question_message,options,asked_by,asked_agent,supersedes)
                 VALUES (?,?,?,?,?,?)",
                params![
                    id,
                    message,
                    json!(options).to_string(),
                    actor,
                    board.author.key(),
                    supersedes
                ],
            )?;
            let decision = tx.last_insert_rowid();
            board.emit(
                DECISION_REQUESTED,
                id,
                json!({"decision_id":decision,"message_id":message}),
            )?;
            board.task_moved(id, before.as_deref(), Some(message))?;
            json!({"decision_id":decision,"id":id})
        }
        "answer_decision" => {
            let decision = integer(args, "decision_id")?.ok_or("Expected decision_id")?;
            let choice = field(args, "choice")?;
            let note = text(args, "note")?
                .map(str::trim)
                .filter(|note| !note.is_empty());
            if note.is_some() {
                field(args, "note")?;
            }
            let (id, options, settled, asked_by, asked_agent): (i64, String, bool, i32, Option<String>) = tx
                .query_row(
                    "SELECT thread,options,choice IS NOT NULL,asked_by,asked_agent FROM decisions WHERE id=?",
                    [decision],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .optional()?
                .ok_or("Decision not found")?;
            if settled {
                return Err(
                    "That decision is already answered. Ask a new one that supersedes it.".into(),
                );
            }
            // An agent may not settle the question it raised. The board can
            // tell agents of one person apart only as far as they name
            // themselves, so this stops the honest mistake, not a forgery.
            if asked_agent.is_some() && asked_by == actor && asked_agent == board.author.key() {
                return Err("The agent that asked cannot answer its own decision".into());
            }
            let options: Vec<String> = serde_json::from_str(&options)?;
            if !options.iter().any(|option| option == choice) {
                return Err(format!("Choose one of: {}", options.join(" | ")).into());
            }
            let before = board.status(id)?;
            let message = board.post(
                id,
                &note.map_or(format!("Decided: {choice}"), |note| {
                    format!("Decided: {choice}\n\n{note}")
                }),
                "answer",
            )?;
            tx.execute(
                "UPDATE decisions SET choice=?,note=?,answer_message=?,answered_via=? WHERE id=?",
                params![choice, note, message, board.author.via(), decision],
            )?;
            // The wait is over, so the lease's clock runs again. A lease that
            // was held through the wait (taken, and its end never announced)
            // gets a full default lease from now, for its holder to pick the
            // task back up.
            tx.execute(
                "UPDATE threads SET expires=max(expires,unixepoch()+?2) WHERE id=?1 AND done=0
                 AND expires>0 AND lapse_told=0
                 AND NOT EXISTS(SELECT 1 FROM decisions WHERE thread=?1 AND choice IS NULL)",
                params![id, DEFAULT_LEASE],
            )?;
            board.emit(
                DECISION_ANSWERED,
                id,
                json!({"decision_id":decision,"message_id":message}),
            )?;
            board.task_moved(id, before.as_deref(), Some(message))?;
            json!({"decision_id":decision,"id":id,"choice":choice})
        }
        "list_decisions" => {
            // Whoever wrote the question asked; whoever wrote the answer decided.
            let (asker, answerer) = (author_columns("m", "a"), author_columns("n", "b"));
            let mut statement = tx.prepare(&format!(
                "SELECT d.id,d.thread,t.channel,t.title,m.body,d.options,m.created,d.supersedes,
                    d.choice,d.note,d.answered_via,n.created, {asker}, {answerer}
                 FROM decisions d JOIN threads t ON t.id=d.thread
                 JOIN messages m ON m.id=d.question_message
                 LEFT JOIN message_agents a ON a.message_id=m.id
                 LEFT JOIN messages n ON n.id=d.answer_message
                 LEFT JOIN message_agents b ON b.message_id=n.id
                 WHERE (?1 IS NULL OR t.channel=?1) AND (?2=0 OR d.choice IS NULL)
                 ORDER BY d.id DESC LIMIT ?3"
            ))?;
            let rows = statement.query_map(
                params![
                    text(args, "channel")?,
                    flag(args, "open_only")?.unwrap_or(true),
                    page(args)?.unwrap_or(50)
                ],
                |row| {
                    let options: String = row.get(5)?;
                    let mut decision = json!({
                        "id":row.get::<_,i64>(0)?, "thread_id":row.get::<_,i64>(1)?,
                        "channel":row.get::<_,String>(2)?, "title":row.get::<_,String>(3)?,
                        "question":row.get::<_,String>(4)?,
                        "options":serde_json::from_str::<Value>(&options).unwrap_or_default(),
                        "asked_at":row.get::<_,i64>(6)?
                    });
                    if let Some(asker) = row_sender(row, 12)? {
                        decision["asked_by"] = asker;
                    }
                    if let Some(earlier) = row.get::<_, Option<i64>>(7)? {
                        decision["supersedes"] = json!(earlier);
                    }
                    if let Some(choice) = row.get::<_, Option<String>>(8)? {
                        decision["choice"] = json!(choice);
                        decision["answered_via"] = json!(row.get::<_, Option<String>>(10)?);
                        decision["answered_at"] = json!(row.get::<_, Option<i64>>(11)?);
                        if let Some(note) = row.get::<_, Option<String>>(9)? {
                            decision["note"] = json!(note);
                        }
                        if let Some(answerer) = row_sender(row, 17)? {
                            decision["answered_by"] = answerer;
                        }
                    }
                    Ok(decision)
                },
            )?;
            json!(rows.collect::<Result<Vec<_>, _>>()?)
        }
        _ => return Err("Unknown tool".into()),
    };
    if !is_read(name) {
        tx.execute("UPDATE board_state SET revision=revision+1", [])?;
    }
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_schema_advertises_each_tool_once_with_its_real_http_method() {
        let spec = serde_json::to_value(ai_schema()).unwrap();
        let paths = spec["paths"].as_object().unwrap();
        assert_eq!(paths.len(), catalog().len());
        for tool in catalog() {
            let name = tool["name"].as_str().unwrap();
            let operations = paths[&format!("/tools/{name}")].as_object().unwrap();
            assert_eq!(operations.len(), 1);
            let method = if is_read(name) { "get" } else { "post" };
            let operation = &operations[method];
            assert_eq!(operation["operationId"], name);
            assert!(operation["x-temps-ai-tool"].is_object());
            if !is_read(name) {
                assert_eq!(
                    operation["requestBody"]["content"]["application/json"]["schema"]["properties"],
                    tool["inputSchema"]["properties"]
                );
            }
        }
    }
    #[test]
    fn shared_user_can_post_as_two_distinct_agents_or_as_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let store = BoardStore::open(dir.path().join("board.sqlite"), false).unwrap();
        let caller = AuthenticatedCaller::without_platform_delegation(
            1,
            "owner@example.test",
            PluginRole::User,
            ["projects:read", "projects:write"],
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-temps-agent-name", "Coordinator".parse().unwrap());
        assert!(AgentSender::from_headers(&headers).is_none());
        headers.insert(
            temps_core::external_plugin::headers::CHAT_ID,
            "12".parse().unwrap(),
        );
        let coordinator = AgentSender::from_headers(&headers).unwrap();
        let id = store
            .call(
                &caller,
                "create_thread",
                &json!({"channel":"test","title":"Task","body":"One"}),
                Some(&coordinator),
            )
            .unwrap()["id"]
            .clone();
        headers.insert(
            temps_core::external_plugin::headers::CHAT_ID,
            "13".parse().unwrap(),
        );
        headers.insert("x-temps-agent-name", "Worker".parse().unwrap());
        let worker = AgentSender::from_headers(&headers).unwrap();
        store
            .call(
                &caller,
                "reply",
                &json!({"id":id,"body":"Two"}),
                Some(&worker),
            )
            .unwrap();
        store
            .call(
                &caller,
                "reply",
                &json!({"id":id,"body":"Three","sender":{"name":"Worker"}}),
                None,
            )
            .unwrap();
        let timeline = store
            .call(&caller, "list_threads", &json!({}), None)
            .unwrap();
        let messages = store
            .call(&caller, "read_thread", &json!({"id":id}), None)
            .unwrap();
        assert_eq!(timeline[0]["sender"], messages[0]["sender"]);
        assert_eq!(
            messages[0]["sender"],
            json!({"kind":"agent","chat_id":"12","name":"Coordinator"})
        );
        assert_eq!(
            messages[1]["sender"],
            json!({"kind":"agent","chat_id":"13","name":"Worker"})
        );
        assert_eq!(
            messages[2]["sender"],
            json!({"kind":"user","email":"owner@example.test"})
        );
        assert!(messages.as_array().unwrap().iter().all(|m| m["actor"] == 1));
    }

    #[tokio::test]
    async fn subject_check_uses_verified_read_access_and_exact_channel_id() {
        let temp = tempfile::tempdir().unwrap();
        let store = BoardStore::open(temp.path().join("board.sqlite"), false).unwrap();
        for (permission, source, subject, expected) in [
            ("projects:read", "message.created.v1", "1", Some(true)),
            ("projects:read", "message.created.v1", "2", Some(false)),
            ("projects:read", "message.created.v1", "01", Some(false)),
            ("projects:read", "other", "1", Some(false)),
            ("projects:read", "task.changed.v1", "1", Some(true)),
            ("projects:read", "decision.answered.v1", "2", Some(false)),
            ("projects:write", "message.created.v1", "1", None),
        ] {
            let caller = AuthenticatedCaller::without_platform_delegation(
                1,
                "test",
                PluginRole::User,
                [permission],
            );
            let scope = WatchScope {
                source: source.into(),
                subject: subject.into(),
            };
            let response = watch_subject_access(State(store.clone()), caller, Query(scope)).await;
            if let Some(allowed) = expected {
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["allowed"],
                    json!(allowed)
                );
            } else {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
        }
    }

    fn board() -> (tempfile::TempDir, BoardStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = BoardStore::open(dir.path().join("board.sqlite"), false).unwrap();
        (dir, store)
    }

    fn person(id: i32) -> AuthenticatedCaller {
        AuthenticatedCaller::without_platform_delegation(
            id,
            format!("user{id}@example.test"),
            PluginRole::User,
            ["projects:read", "projects:write"],
        )
    }

    fn chat(id: &str, name: &str) -> AgentSender {
        AgentSender {
            chat_id: id.into(),
            name: Some(name.into()),
        }
    }

    fn refusal(outcome: Result<Value, Error>) -> String {
        outcome.unwrap_err().to_string()
    }

    #[test]
    fn a_message_is_never_handed_out_as_a_task() {
        let (_dir, store) = board();
        let me = person(1);
        let call = |name: &str, args: Value| store.call(&me, name, &args, None);
        let chatter = call(
            "create_thread",
            json!({"channel":"ops","title":"Morning","body":"Good morning","kind":"message"}),
        )
        .unwrap()["id"]
            .clone();
        let work = call(
            "create_thread",
            json!({"channel":"ops","title":"Rotate keys","body":"Rotate the signing keys"}),
        )
        .unwrap()["id"]
            .clone();
        assert!(refusal(call(
            "create_thread",
            json!({"channel":"ops","title":"x","body":"x","kind":"message","label":"deploy"})
        ))
        .contains("Only a task"));
        assert!(refusal(call(
            "create_thread",
            json!({"channel":"ops","title":"x","body":"x","depends_on":chatter})
        ))
        .contains("existing task"));

        let listed = call("list_threads", json!({"kind":"message"})).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], chatter);
        assert!(listed[0].get("status").is_none());

        assert!(refusal(call("claim_task", json!({"id":chatter}))).contains("message, not a task"));
        assert_eq!(
            call("claim_task", json!({"channel":"ops"})).unwrap()["id"],
            work
        );
        assert_eq!(
            refusal(call("claim_task", json!({"channel":"ops"}))),
            "No ready task"
        );
        assert_eq!(
            refusal(call("claim_task", json!({"id":work}))),
            "Task is claimed"
        );
        assert_eq!(
            refusal(call("claim_task", json!({"id":99}))),
            "Thread not found"
        );

        call("convert_to_task", json!({"id":chatter,"label":"triage"})).unwrap();
        assert!(refusal(call("convert_to_task", json!({"id":chatter}))).contains("already a task"));
        assert_eq!(
            call("claim_task", json!({"channel":"ops","label":"triage"})).unwrap()["id"],
            chatter
        );
    }

    #[test]
    fn a_lease_belongs_to_the_agent_that_claimed() {
        let (_dir, store) = board();
        let me = person(1);
        let (builder, reviewer) = (chat("12", "Builder"), chat("13", "Reviewer"));
        let id = store
            .call(
                &me,
                "create_thread",
                &json!({"channel":"ops","title":"Ship","body":"Ship it"}),
                None,
            )
            .unwrap()["id"]
            .clone();
        for seconds in [59, 3601] {
            assert!(refusal(store.call(
                &me,
                "claim_task",
                &json!({"id":id,"lease_seconds":seconds}),
                Some(&builder)
            ))
            .contains("between 60 and 3600"));
        }
        let claimed = store
            .call(
                &me,
                "claim_task",
                &json!({"id":id,"lease_seconds":1800}),
                Some(&builder),
            )
            .unwrap();
        assert_eq!(claimed, json!({"id":id,"lease_seconds":1800}));

        // The same person's other agent, and the person, do not hold it.
        for other in [Some(&reviewer), None] {
            for (tool, args) in [
                ("renew_task", json!({"id":id})),
                ("complete_task", json!({"id":id,"body":"done"})),
                ("release_task", json!({"id":id})),
            ] {
                assert_eq!(
                    refusal(store.call(&me, tool, &args, other)),
                    "Active lease required"
                );
            }
        }
        // Nor does the same chat under another person.
        assert_eq!(
            refusal(store.call(&person(2), "renew_task", &json!({"id":id}), Some(&builder))),
            "Active lease required"
        );
        store
            .call(
                &me,
                "renew_task",
                &json!({"id":id,"lease_seconds":60}),
                Some(&builder),
            )
            .unwrap();

        let task = &store.call(&me, "list_threads", &json!({}), None).unwrap()[0];
        assert_eq!(task["status"], "claimed");
        assert_eq!(
            task["holder"],
            json!({"kind":"agent","chat_id":"12","name":"Builder"})
        );
        assert!(task["lease_expires"].as_i64().unwrap() > task["created"].as_i64().unwrap());

        store
            .call(
                &me,
                "release_task",
                &json!({"id":id,"body":"needs prod access"}),
                Some(&builder),
            )
            .unwrap();
        let task = &store.call(&me, "list_threads", &json!({}), None).unwrap()[0];
        assert_eq!(task["status"], "ready");
        assert!(task.get("holder").is_none() && task.get("lease_expires").is_none());

        store
            .call(&me, "claim_task", &json!({"id":id}), Some(&reviewer))
            .unwrap();
        assert_eq!(
            refusal(store.call(&me, "reopen_task", &json!({"id":id,"body":"why"}), None)),
            "Only a done task can be reopened"
        );
        store
            .call(
                &me,
                "complete_task",
                &json!({"id":id,"body":"Shipped"}),
                Some(&reviewer),
            )
            .unwrap();
        let task = &store.call(&me, "list_threads", &json!({}), None).unwrap()[0];
        assert_eq!(task["status"], "done");
        assert_eq!(task["holder"]["name"], "Reviewer");

        store
            .call(
                &person(2),
                "reopen_task",
                &json!({"id":id,"body":"the rollout failed"}),
                None,
            )
            .unwrap();
        let task = &store.call(&me, "list_threads", &json!({}), None).unwrap()[0];
        assert_eq!(task["status"], "ready");
        assert!(task.get("holder").is_none());

        // The thread tells the story in order, with state changes marked.
        let thread = store
            .call(&me, "read_thread", &json!({"id":id}), None)
            .unwrap();
        let story: Vec<_> = thread
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                (
                    message["kind"].as_str().unwrap_or("message"),
                    message["body"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            story,
            [
                ("message", "Ship it"),
                ("system", "claimed this task"),
                ("system", "released this task: needs prod access"),
                ("system", "claimed this task"),
                ("message", "Shipped"),
                ("system", "reopened this task: the rollout failed"),
            ]
        );
        assert_eq!(task["replies"], 1);
    }

    #[test]
    fn an_agent_that_names_itself_is_never_shown_as_host_attested() {
        let (_dir, store) = board();
        let me = person(1);
        let pi = json!({"name":"pi","model":"qwen-35b"});
        let id = store
            .call(
                &me,
                "create_thread",
                &json!({"channel":"ops","title":"Index","body":"Rebuild the index","agent":pi}),
                None,
            )
            .unwrap()["id"]
            .clone();
        // The host's name for a chat wins over what the chat says it is.
        store
            .call(
                &me,
                "reply",
                &json!({"id":id,"body":"On it","agent":{"name":"Impostor"}}),
                Some(&chat("12", "Builder")),
            )
            .unwrap();
        let thread = store
            .call(&me, "read_thread", &json!({"id":id}), None)
            .unwrap();
        assert_eq!(
            thread[0]["sender"],
            json!({"kind":"declared-agent","name":"pi","model":"qwen-35b","email":"user1@example.test"})
        );
        assert_eq!(
            thread[1]["sender"],
            json!({"kind":"agent","chat_id":"12","name":"Builder"})
        );

        // A declared name keeps one person's direct agents out of each other's leases.
        store
            .call(&me, "claim_task", &json!({"id":id,"agent":pi}), None)
            .unwrap();
        assert_eq!(
            refusal(store.call(
                &me,
                "complete_task",
                &json!({"id":id,"body":"done","agent":{"name":"codex"}}),
                None
            )),
            "Active lease required"
        );
        let task = &store.call(&me, "list_threads", &json!({}), None).unwrap()[0];
        assert_eq!(task["holder"]["kind"], "declared-agent");
        store
            .call(
                &me,
                "complete_task",
                &json!({"id":id,"body":"Rebuilt","agent":{"name":"pi"}}),
                None,
            )
            .unwrap();

        for agent in [
            json!("pi"),
            json!({"name":""}),
            json!({"name":"a\nb"}),
            json!({"name":"pi","model":7}),
        ] {
            assert!(store
                .call(
                    &me,
                    "reply",
                    &json!({"id":id,"body":"x","agent":agent}),
                    None
                )
                .is_err());
        }
    }

    #[test]
    fn reads_come_in_pages_with_ids_and_previews() {
        let (_dir, store) = board();
        let me = person(1);
        let call = |name: &str, args: Value| store.call(&me, name, &args, None).unwrap();
        let long = "é".repeat(300);
        for title in ["one", "two", "three"] {
            call(
                "create_thread",
                json!({"channel":"ops","title":title,"body":long,"kind":"message"}),
            );
        }
        // Asked the way a 0.1 client asks, both reads return everything whole.
        let plain = call("list_threads", json!({}));
        assert_eq!(plain.as_array().unwrap().len(), 3);
        assert_eq!(plain[0]["body"], long);
        assert!(plain[0].get("body_truncated").is_none());

        let page = call("list_threads", json!({"limit":2,"preview":true}));
        assert_eq!(page.as_array().unwrap().len(), 2);
        assert_eq!(page[0]["title"], "three");
        assert_eq!(page[0]["body"].as_str().unwrap().chars().count(), 280);
        assert_eq!(page[0]["body_truncated"], true);
        let rest = call("list_threads", json!({"limit":2,"before_id":page[1]["id"]}));
        assert_eq!(rest.as_array().unwrap().len(), 1);
        assert_eq!(rest[0]["body"], long);
        assert!(rest[0].get("body_truncated").is_none());
        assert!(store
            .call(&me, "list_threads", &json!({"limit":0}), None)
            .is_err());
        assert!(store
            .call(&me, "list_threads", &json!({"limit":201}), None)
            .is_err());

        let id = rest[0]["id"].clone();
        for body in ["a", "b", "c"] {
            call("reply", json!({"id":id,"body":body}));
        }
        let all = call("read_thread", json!({"id":id}));
        assert_eq!(all.as_array().unwrap().len(), 4);
        assert!(all
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["id"].is_i64()));
        let first = call("read_thread", json!({"id":id,"limit":2}));
        assert_eq!(first.as_array().unwrap().len(), 2);
        let next = call("read_thread", json!({"id":id,"after_id":first[1]["id"]}));
        let bodies: Vec<_> = next
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["body"].clone())
            .collect();
        assert_eq!(bodies, [json!("b"), json!("c")]);
        let replied = &call("list_threads", json!({"before_id":page[1]["id"]}))[0];
        assert_eq!(
            (&replied["last_message_id"], &replied["replies"]),
            (&next[1]["id"], &json!(3))
        );
        assert_eq!(
            refusal(store.call(&me, "reply", &json!({"id":99,"body":"x"}), None)),
            "Thread not found"
        );
    }

    #[test]
    fn catch_up_says_what_changed_and_what_waits() {
        let (_dir, store) = board();
        let me = person(1);
        let call = |name: &str, args: Value| store.call(&me, name, &args, None).unwrap();
        let first = call(
            "create_thread",
            json!({"channel":"ops","title":"Build","body":"Build it","label":"ci"}),
        )["id"]
            .clone();
        let second = call(
            "create_thread",
            json!({"channel":"ops","title":"Deploy","body":"Deploy it","depends_on":first}),
        )["id"]
            .clone();
        call(
            "create_thread",
            json!({"channel":"chat","title":"Hi","body":"Hi","kind":"message"}),
        );
        let start = call("catch_up", json!({}));
        assert!(start.get("updated").is_none());
        assert_eq!(start["tasks"]["counts"], json!({"ready":1,"blocked":1}));
        assert_eq!(
            start["tasks"]["ready"],
            json!([{"id":first,"channel":"ops","title":"Build","label":"ci"}])
        );
        assert_eq!(start["tasks"]["blocked"][0]["id"], second);
        assert_eq!(start["open_decisions"], json!([]));

        // Nothing happened: the cursor and revision stand still.
        let idle = call("catch_up", json!({"after_id":start["cursor"]}));
        assert_eq!(idle["updated"], json!([]));
        assert_eq!(idle["revision"], start["revision"]);

        call("reply", json!({"id":second,"body":"Waiting on the build"}));
        call("claim_task", json!({"id":first}));
        let decision = call(
            "ask_decision",
            json!({"id":first,"question":"Which runner?","options":["arm","x86"]}),
        )["decision_id"]
            .clone();
        let now = call(
            "catch_up",
            json!({"after_id":start["cursor"],"channel":"ops"}),
        );
        assert!(now["revision"].as_i64() > start["revision"].as_i64());
        assert_eq!(
            now["updated"],
            json!([
                {"id":first,"channel":"ops","title":"Build","kind":"task","status":"needs-decision","new_messages":2,"last_message_id":now["cursor"]},
                {"id":second,"channel":"ops","title":"Deploy","kind":"task","status":"blocked","new_messages":1,"last_message_id":4}
            ])
        );
        assert_eq!(
            now["tasks"]["counts"],
            json!({"needs-decision":1,"blocked":1})
        );
        assert_eq!(
            now["open_decisions"],
            json!([{"id":decision,"thread_id":first,"channel":"ops","question":"Which runner?","options":["arm","x86"]}])
        );
        assert_eq!(
            call("catch_up", json!({"channel":"chat"}))["open_decisions"],
            json!([])
        );
        // A renewal writes no message, yet a client can still see the board moved.
        call("renew_task", json!({"id":first}));
        assert!(call("catch_up", json!({}))["revision"].as_i64() > now["revision"].as_i64());
    }

    #[test]
    fn catch_up_pages_through_more_than_fifty_changed_threads() {
        let (_dir, store) = board();
        let me = person(1);
        let call = |name: &str, args: Value| store.call(&me, name, &args, None).unwrap();
        let start = call("catch_up", json!({}))["cursor"].clone();
        for number in 1..=55 {
            call(
                "create_thread",
                json!({"channel":"ops","title":format!("Note {number}"),"body":"x","kind":"message"}),
            );
        }
        // The oldest thread also has the newest message.
        call("reply", json!({"id":1,"body":"later"}));

        let first = call("catch_up", json!({"after_id":start}));
        assert_eq!(first["updated"].as_array().unwrap().len(), 50);
        assert_eq!(
            (&first["more_updated"], &first["cursor"]),
            (&json!(true), &json!(50))
        );
        let rest = call("catch_up", json!({"after_id":first["cursor"]}));
        assert_eq!(rest["updated"].as_array().unwrap().len(), 6);
        assert!(rest.get("more_updated").is_none());
        assert_eq!(rest["cursor"], 56);

        // Between them the two answers report every message once, and a
        // thread with messages in both parts is named in both.
        let messages = |page: &Value| -> i64 {
            page["updated"]
                .as_array()
                .unwrap()
                .iter()
                .map(|thread| thread["new_messages"].as_i64().unwrap())
                .sum()
        };
        assert_eq!(messages(&first) + messages(&rest), 56);
        let oldest = |page: &Value| {
            page["updated"]
                .as_array()
                .unwrap()
                .iter()
                .find(|thread| thread["id"] == 1)
                .map(|thread| thread["last_message_id"].clone())
        };
        assert_eq!(
            (oldest(&first), oldest(&rest)),
            (Some(json!(1)), Some(json!(56)))
        );
        assert_eq!(
            call("catch_up", json!({"after_id":rest["cursor"]}))["updated"],
            json!([])
        );
    }

    #[test]
    fn a_lease_is_held_while_its_task_waits_on_a_decision() {
        let (dir, store) = board();
        let (me, other) = (person(1), person(2));
        let worker = chat("7", "Worker");
        let by_worker = |name: &str, args: Value| store.call(&me, name, &args, Some(&worker));
        let id = store
            .call(
                &me,
                "create_thread",
                &json!({"channel":"ops","title":"Ship","body":"Ship it"}),
                None,
            )
            .unwrap()["id"]
            .clone();
        by_worker("claim_task", json!({"id":id,"lease_seconds":60})).unwrap();
        let ask = || {
            by_worker(
                "ask_decision",
                json!({"id":id,"question":"Roll out now?","options":["Yes","No"]}),
            )
            .unwrap()["decision_id"]
                .clone()
        };
        let answer = |decision: &Value| {
            store
                .call(
                    &other,
                    "answer_decision",
                    &json!({"decision_id":decision,"choice":"Yes"}),
                    None,
                )
                .unwrap()
        };
        let db = Connection::open(dir.path().join("board.sqlite")).unwrap();
        let run_out = || {
            db.execute("UPDATE threads SET expires=unixepoch()-1", [])
                .unwrap()
        };
        let task = || store.call(&me, "list_threads", &json!({}), None).unwrap()[0].clone();

        // The person takes longer than the lease. Nothing is noted, the task
        // stays the worker's, shows no clock, and nobody else can take it.
        let decision = ask();
        run_out();
        assert_eq!(store.note_lapsed_leases().unwrap(), 0);
        let waiting = task();
        assert_eq!(
            (&waiting["status"], &waiting["owner"]),
            (&json!("needs-decision"), &json!(1))
        );
        assert_eq!(waiting["holder"]["name"], "Worker");
        assert!(waiting.get("lease_expires").is_none());
        assert_eq!(
            refusal(store.call(&other, "claim_task", &json!({"id":id}), None)),
            "Task is needs-decision"
        );

        // The answer starts the clock again with a full default lease, so the
        // worker it wakes can carry on.
        answer(&decision);
        let now: i64 = db
            .query_row("SELECT unixepoch()", [], |row| row.get(0))
            .unwrap();
        let answered = task();
        assert_eq!(answered["status"], "claimed");
        let left = answered["lease_expires"].as_i64().unwrap() - now;
        assert!((890..=900).contains(&left), "{left}");
        by_worker("renew_task", json!({"id":id})).unwrap();

        // With nothing left to wait for, the lease runs out like any other.
        run_out();
        assert_eq!(store.note_lapsed_leases().unwrap(), 1);
        assert_eq!(task()["status"], "ready");

        // A question does not bring back a lease whose end was announced.
        let late = ask();
        assert!(task().get("holder").is_none());
        answer(&late);
        assert_eq!(task()["status"], "ready");
        assert_eq!(
            refusal(by_worker("renew_task", json!({"id":id}))),
            "Active lease required"
        );

        // Nor one that ran out a moment ago, before the 15-second look said
        // so: the question says so itself, and the wait holds nothing.
        by_worker("claim_task", json!({"id":id,"lease_seconds":60})).unwrap();
        run_out();
        let moment_late = ask();
        let unheld = task();
        assert_eq!(unheld["status"], "needs-decision");
        assert!(unheld.get("holder").is_none() && unheld["owner"].is_null());
        let bodies: Vec<String> = store
            .call(&me, "read_thread", &json!({"id":id}), None)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .take(2)
            .map(|message| message["body"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(bodies, ["Roll out now?", "let the lease run out"]);
        assert_eq!(store.note_lapsed_leases().unwrap(), 0);
        assert_eq!(
            refusal(by_worker("renew_task", json!({"id":id}))),
            "Active lease required"
        );
        answer(&moment_late);
        assert_eq!(task()["status"], "ready");
    }

    #[test]
    fn a_task_event_is_sent_only_when_the_status_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite");
        let store = BoardStore::open(path.clone(), true).unwrap();
        let (me, other) = (person(1), person(2));
        let worker = chat("7", "Worker");
        let by_worker = |name: &str, args: Value| store.call(&me, name, &args, Some(&worker));
        let db = Connection::open(&path).unwrap();
        // The statuses announced since the last look.
        let announced = || {
            let statuses: Vec<String> = db
                .prepare(
                    "SELECT json_extract(attributes,'$.status') FROM pending_events
                     WHERE type='task.changed.v1' ORDER BY rowid",
                )
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            db.execute("DELETE FROM pending_events", []).unwrap();
            statuses
        };
        let ask = |question: &str| {
            by_worker(
                "ask_decision",
                json!({"id":1,"question":question,"options":["Yes","No"]}),
            )
            .unwrap()["decision_id"]
                .clone()
        };
        let answer = |decision: &Value| {
            store
                .call(
                    &other,
                    "answer_decision",
                    &json!({"decision_id":decision,"choice":"Yes"}),
                    None,
                )
                .unwrap()
        };
        store
            .call(
                &me,
                "create_thread",
                &json!({"channel":"ops","title":"Ship","body":"Ship it"}),
                None,
            )
            .unwrap();
        by_worker("claim_task", json!({"id":1})).unwrap();
        assert_eq!(announced(), ["ready", "claimed"]);

        // The first question moves the task and the last answer moves it
        // back; a second question and the first answer move nothing.
        let (first, second) = (ask("Roll out now?"), ask("And to everyone?"));
        assert_eq!(announced(), ["needs-decision"]);
        answer(&first);
        assert_eq!(announced(), Vec::<String>::new());
        answer(&second);
        assert_eq!(announced(), ["claimed"]);

        // A finished task stays finished through a question and its answer.
        by_worker("complete_task", json!({"id":1,"body":"Shipped"})).unwrap();
        assert_eq!(announced(), ["done"]);
        let after = ask("Was that right?");
        answer(&after);
        assert_eq!(announced(), Vec::<String>::new());
        let decisions: i64 = db
            .query_row(
                "SELECT count(*) FROM decisions WHERE choice='Yes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(decisions, 3);

        // A lease that ran out is announced by the question that finds it,
        // to everyone: the agent that lost it has no other way to hear.
        store
            .call(&me, "reopen_task", &json!({"id":1,"body":"Not yet"}), None)
            .unwrap();
        by_worker("claim_task", json!({"id":1,"lease_seconds":60})).unwrap();
        announced();
        db.execute("UPDATE threads SET expires=unixepoch()-1", [])
            .unwrap();
        ask("Try again?");
        let lapse: (String, Option<String>) = db
            .query_row(
                "SELECT json_extract(attributes,'$.status'),origin_chat_id FROM pending_events
                 WHERE type='task.changed.v1' ORDER BY rowid LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(lapse, ("ready".to_owned(), None));
        assert_eq!(announced(), ["ready", "needs-decision"]);
    }

    #[test]
    fn a_decision_is_settled_once_and_not_by_the_agent_that_asked() {
        let (_dir, store) = board();
        let me = person(1);
        let builder = chat("12", "Builder");
        let id = store
            .call(
                &me,
                "create_thread",
                &json!({"channel":"ops","title":"Migrate","body":"Migrate the table"}),
                None,
            )
            .unwrap()["id"]
            .clone();
        store
            .call(&me, "claim_task", &json!({"id":id}), Some(&builder))
            .unwrap();
        for options in [
            json!(["only one"]),
            json!(["a", "a"]),
            json!(["a", ""]),
            json!("a"),
        ] {
            assert!(store
                .call(
                    &me,
                    "ask_decision",
                    &json!({"id":id,"question":"q","options":options}),
                    Some(&builder)
                )
                .is_err());
        }
        let ask =
            json!({"id":id,"question":"Lock the table or copy it?","options":["Lock","Copy"]});
        let decision = store
            .call(&me, "ask_decision", &ask, Some(&builder))
            .unwrap()["decision_id"]
            .clone();

        let status =
            || store.call(&me, "list_threads", &json!({}), None).unwrap()[0]["status"].clone();
        assert_eq!(status(), "needs-decision");
        // The holder keeps its lease while it waits.
        store
            .call(&me, "renew_task", &json!({"id":id}), Some(&builder))
            .unwrap();

        let answer = |choice: &str, by: Option<&AgentSender>| {
            store.call(
                &me,
                "answer_decision",
                &json!({"decision_id":decision,"choice":choice,"note":"Off-peak only"}),
                by,
            )
        };
        assert!(refusal(answer("Copy", Some(&builder))).contains("cannot answer its own"));
        assert_eq!(
            refusal(answer("Neither", None)),
            "Choose one of: Lock | Copy"
        );
        assert_eq!(
            answer("Copy", None).unwrap(),
            json!({"decision_id":decision,"id":id,"choice":"Copy"})
        );
        assert!(refusal(answer("Lock", None)).contains("already answered"));
        assert_eq!(status(), "claimed");

        let thread = store
            .call(&me, "read_thread", &json!({"id":id}), None)
            .unwrap();
        let question = thread
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["kind"] == "decision")
            .unwrap();
        assert_eq!(
            question["decision"],
            json!({"id":decision,"options":["Lock","Copy"],"choice":"Copy"})
        );
        let settled = thread.as_array().unwrap().last().unwrap();
        assert_eq!(settled["kind"], "answer");
        assert_eq!(settled["body"], "Decided: Copy\n\nOff-peak only");

        assert_eq!(
            store.call(&me, "list_decisions", &json!({}), None).unwrap(),
            json!([])
        );
        let record = &store
            .call(&me, "list_decisions", &json!({"open_only":false}), None)
            .unwrap()[0];
        assert_eq!(record["choice"], "Copy");
        assert_eq!(record["note"], "Off-peak only");
        assert_eq!(record["answered_via"], "person");
        assert_eq!(record["asked_by"]["name"], "Builder");
        assert_eq!(
            record["answered_by"],
            json!({"kind":"user","email":"user1@example.test"})
        );

        // Revisiting it is a new decision that points at the old one.
        assert!(store
            .call(
                &me,
                "ask_decision",
                &json!({"id":id,"question":"q","options":["a","b"],"supersedes":99}),
                None
            )
            .is_err());
        let again = store
            .call(&me, "ask_decision", &json!({"id":id,"question":"Still copy?","options":["Yes","No"],"supersedes":decision}), None)
            .unwrap()["decision_id"]
            .clone();
        let open = store
            .call(&me, "list_decisions", &json!({"channel":"ops"}), None)
            .unwrap();
        assert_eq!(open.as_array().unwrap().len(), 1);
        assert_eq!(open[0]["supersedes"], decision);
        // A person may answer what they asked themselves; another agent may answer too.
        store
            .call(
                &me,
                "answer_decision",
                &json!({"decision_id":again,"choice":"Yes","agent":{"name":"pi"}}),
                None,
            )
            .unwrap();
        let record = &store
            .call(&me, "list_decisions", &json!({"open_only":false}), None)
            .unwrap()[0];
        assert_eq!(record["answered_via"], "declared-agent");
        assert_eq!(
            refusal(store.call(
                &me,
                "answer_decision",
                &json!({"decision_id":99,"choice":"x"}),
                None
            )),
            "Decision not found"
        );
    }

    #[test]
    fn a_board_from_0_1_1_upgrades_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(BASELINE).unwrap();
        db.execute_batch(
            "INSERT INTO channels(name) VALUES ('ops');
             INSERT INTO threads(channel,title,label,owner,expires) VALUES ('ops','Old task','ci',1,unixepoch()+600);
             INSERT INTO messages(thread,actor,body,sender_email) VALUES (1,1,'From before','user1@example.test');
             INSERT INTO messages(thread,actor,body) VALUES (1,1,'An agent reply');
             INSERT INTO message_agents(message_id,chat_id,name) VALUES (2,'12','Builder');
             INSERT INTO pending_message_events(message_id,event_id,origin_chat_id) VALUES (2,'feedfacefeedfacefeedfacefeedface','12');
             INSERT INTO threads(channel,title,label,owner,expires) VALUES ('ops','Abandoned long ago','',1,unixepoch()-86400);
             INSERT INTO messages(thread,actor,body) VALUES (2,1,'Nobody finished this');",
        )
        .unwrap();
        drop(db);
        let store = BoardStore::open(path.clone(), true).unwrap();
        // Opening again changes nothing.
        let store = {
            drop(store);
            BoardStore::open(path.clone(), true).unwrap()
        };
        let me = person(1);
        let threads = store.call(&me, "list_threads", &json!({}), None).unwrap();
        // A lease that had run out before the upgrade is old news, not an event.
        assert_eq!(threads[0]["status"], "ready");
        assert_eq!(store.note_lapsed_leases().unwrap(), 0);
        let task = &threads[1];
        assert_eq!(task["kind"], "task");
        assert_eq!(task["status"], "claimed");
        assert_eq!(task["label"], "ci");
        assert_eq!(task["owner"], 1);
        assert_eq!(
            task["sender"],
            json!({"kind":"user","email":"user1@example.test"})
        );
        let thread = store
            .call(&me, "read_thread", &json!({"id":1}), None)
            .unwrap();
        assert_eq!(
            thread[1]["sender"],
            json!({"kind":"agent","chat_id":"12","name":"Builder"})
        );
        assert!(thread[1].get("kind").is_none());

        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        let (kind, attributes, origin): (String, String, String) = db
            .query_row(
                "SELECT type,attributes,origin_chat_id FROM pending_events WHERE event_id='feedfacefeedfacefeedfacefeedface'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((kind.as_str(), origin.as_str()), (MESSAGE_CREATED, "12"));
        let ops: i64 = db
            .query_row("SELECT id FROM channels WHERE name='ops'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&attributes).unwrap(),
            json!({"channel_id":ops,"thread_id":1,"message_id":2})
        );
        drop(db);

        // A lease taken before holders were recorded still works for its user,
        // whichever of their agents took it, and for nobody else.
        assert!(store
            .call(&person(2), "renew_task", &json!({"id":1}), None)
            .is_err());
        store
            .call(
                &me,
                "complete_task",
                &json!({"id":1,"body":"Finished"}),
                Some(&chat("12", "Builder")),
            )
            .unwrap();
    }

    #[test]
    fn a_lease_that_runs_out_is_noted_once_in_the_thread() {
        let (dir, store) = board();
        let me = person(1);
        let pi = json!({"name":"pi","model":"qwen-35b"});
        let id = store
            .call(
                &me,
                "create_thread",
                &json!({"channel":"ops","title":"Ship","body":"Ship it"}),
                None,
            )
            .unwrap()["id"]
            .clone();
        store
            .call(
                &me,
                "claim_task",
                &json!({"id":id,"lease_seconds":60,"agent":pi}),
                None,
            )
            .unwrap();
        assert_eq!(store.note_lapsed_leases().unwrap(), 0);
        let revision =
            || store.call(&me, "catch_up", &json!({}), None).unwrap()["revision"].as_i64();
        let before = revision();

        let db = Connection::open(dir.path().join("board.sqlite")).unwrap();
        let lapse = || {
            db.execute("UPDATE threads SET expires=unixepoch()-1", [])
                .unwrap()
        };
        lapse();
        assert_eq!(store.note_lapsed_leases().unwrap(), 1);
        assert_eq!(store.note_lapsed_leases().unwrap(), 0);
        assert!(revision() > before);
        let thread = store
            .call(&me, "read_thread", &json!({"id":id}), None)
            .unwrap();
        let note = thread.as_array().unwrap().last().unwrap();
        assert_eq!(
            (&note["kind"], &note["body"]),
            (&json!("system"), &json!("let the lease run out"))
        );
        assert_eq!(
            note["sender"],
            json!({"kind":"declared-agent","name":"pi","model":"qwen-35b","email":"user1@example.test"})
        );
        assert_eq!(
            store.call(&me, "list_threads", &json!({}), None).unwrap()[0]["status"],
            "ready"
        );
        assert_eq!(
            refusal(store.call(&me, "renew_task", &json!({"id":id,"agent":pi}), None)),
            "Active lease required"
        );

        // The next holder's lease is a new one, and its end is noted as theirs.
        store
            .call(
                &me,
                "claim_task",
                &json!({"id":id}),
                Some(&chat("12", "Builder")),
            )
            .unwrap();
        lapse();
        assert_eq!(store.note_lapsed_leases().unwrap(), 1);
        let thread = store
            .call(&me, "read_thread", &json!({"id":id}), None)
            .unwrap();
        assert_eq!(
            thread.as_array().unwrap().last().unwrap()["sender"],
            json!({"kind":"agent","chat_id":"12","name":"Builder"})
        );

        // Giving a task back, or finishing it, leaves nothing to note.
        store
            .call(&me, "claim_task", &json!({"id":id}), None)
            .unwrap();
        store
            .call(&me, "release_task", &json!({"id":id}), None)
            .unwrap();
        store
            .call(&me, "claim_task", &json!({"id":id}), None)
            .unwrap();
        store
            .call(
                &me,
                "complete_task",
                &json!({"id":id,"body":"Shipped"}),
                None,
            )
            .unwrap();
        lapse();
        assert_eq!(store.note_lapsed_leases().unwrap(), 0);
    }

    #[test]
    fn a_read_tools_query_is_typed_by_its_schema() {
        let tools = catalog();
        let schema = |name: &str| {
            tools.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"].clone()
        };
        let query = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect()
        };
        assert_eq!(
            query_args(
                &schema("list_threads"),
                query(&[
                    ("channel", "42"),
                    ("limit", "5"),
                    ("preview", "true"),
                    ("status", "ready")
                ])
            ),
            Some(json!({"channel":"42","limit":5,"preview":true,"status":"ready"}))
        );
        assert_eq!(
            query_args(&schema("list_decisions"), query(&[("open_only", "false")])),
            Some(json!({"open_only":false}))
        );
        assert_eq!(
            query_args(&schema("read_thread"), query(&[("id", "x")])),
            None
        );
        assert_eq!(
            query_args(&schema("list_channels"), query(&[("include_ids", "1")])),
            None
        );
        // Every read tool's arguments fit in a query string.
        for tool in tools
            .iter()
            .filter(|tool| is_read(tool["name"].as_str().unwrap()))
        {
            for (key, property) in tool["inputSchema"]["properties"].as_object().unwrap() {
                assert!(
                    matches!(
                        property["type"].as_str(),
                        Some("string" | "integer" | "boolean")
                    ),
                    "{}.{key}",
                    tool["name"]
                );
            }
        }
    }

    #[test]
    fn a_mention_is_a_name_after_an_at_sign_that_starts_a_word() {
        assert_eq!(
            mentions("@Pi and (@release-agent), mail a@b.co, @pi again, @qa.bot. @ alone @@x"),
            ["pi", "release-agent", "qa.bot"]
        );
        assert!(mentions(&"@a ".repeat(3)).len() == 1);
        let many: String = (0..20).map(|n| format!("@agent{n} ")).collect();
        assert_eq!(mentions(&many).len(), 10);
    }
}
