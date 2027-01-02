//! The board's PostgreSQL database: its connections, its schema, and the
//! copy of a board an earlier version kept in SQLite.

use rusqlite::TransactionBehavior;
use serde_json::Value;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_postgres::{Client, Config, NoTls, Transaction};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The variable Temps sets on a service a PostgreSQL service is linked to.
pub const URL_VARIABLE: &str = "POSTGRES_URL";
/// The PostgreSQL schema the board keeps its tables in, apart from whatever
/// else the linked database holds.
pub const SCHEMA: &str = "agent_board";

/// Each version's schema change, in order.
const MIGRATIONS: [&str; 1] = [include_str!("postgres/001.sql")];
/// Held while the schema is created or changed, so two containers of one
/// deployment do not both do it.
const MIGRATION_LOCK: i64 = 0x6167_656e_7462_6f61;
/// Writes take turns, so few connections serve many callers.
const CONNECTIONS: usize = 5;

/// What to do about a board that has no database.
pub fn url(value: Option<String>) -> Result<String, Error> {
    value.filter(|url| !url.trim().is_empty()).ok_or_else(|| {
        format!(
            "{URL_VARIABLE} is not set: Agent Board keeps its data in PostgreSQL. Link a PostgreSQL \
             service to this service, under its Storage in the console or with `temps services link \
             --id <service-id> --project <this service's slug>`, then deploy it again. A new install \
             gets one with `temps plugin add --database postgres`."
        )
        .into()
    })
}

/// Connections to one board, opened as they are needed and kept for reuse.
#[derive(Clone)]
pub struct Database {
    config: Config,
    schema: String,
    idle: Arc<Mutex<Vec<Client>>>,
    permits: Arc<Semaphore>,
}

/// A connection that goes back to the idle ones when it is dropped, unless
/// it broke.
pub struct Connection {
    client: Option<Client>,
    idle: Arc<Mutex<Vec<Client>>>,
    _permit: OwnedSemaphorePermit,
}

impl Deref for Connection {
    type Target = Client;
    fn deref(&self) -> &Client {
        self.client.as_ref().expect("present until dropped")
    }
}

impl DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut Client {
        self.client.as_mut().expect("present until dropped")
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(client) = self.client.take().filter(|client| !client.is_closed()) {
            self.idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(client);
        }
    }
}

impl Database {
    /// Connects, brings the schema up to date and, for a board that is new
    /// here, copies the one an earlier version kept at `sqlite`.
    pub async fn open(url: &str, schema: &str, sqlite: Option<PathBuf>) -> Result<Self, Error> {
        let database = Self::at(url, schema)?;
        database.migrate(sqlite, true).await.map_err(explained)?;
        Ok(database)
    }

    /// Does all that `open` does and then takes it back, so what would stop
    /// the board is known while the version before it still runs. That version
    /// is still written to as well: what it holds is copied only by `open`.
    pub async fn rehearse(url: &str, schema: &str, sqlite: Option<PathBuf>) -> Result<(), Error> {
        Self::at(url, schema)?
            .migrate(sqlite, false)
            .await
            .map_err(explained)
    }

    fn at(url: &str, schema: &str) -> Result<Self, Error> {
        let mut config: Config = url
            .parse()
            .map_err(|error| format!("{URL_VARIABLE} is not a PostgreSQL address: {error}"))?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(Duration::from_secs(10));
        }
        config.application_name("agent-board");
        config.keepalives_idle(Duration::from_secs(30));
        Ok(Self {
            config,
            schema: schema.to_owned(),
            idle: Arc::default(),
            permits: Arc::new(Semaphore::new(CONNECTIONS)),
        })
    }

    pub async fn connection(&self) -> Result<Connection, Error> {
        let permit = self.permits.clone().acquire_owned().await?;
        let idle = || {
            self.idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop()
        };
        let mut client = None;
        while let Some(found) = idle() {
            // One that broke while nobody used it is let go of here.
            if !found.is_closed() {
                client = Some(found);
                break;
            }
        }
        let client = match client {
            Some(client) => client,
            None => self.connect().await?,
        };
        Ok(Connection {
            client: Some(client),
            idle: self.idle.clone(),
            _permit: permit,
        })
    }

    async fn connect(&self) -> Result<Client, Error> {
        let (client, connection) =
            self.config.connect(NoTls).await.map_err(|error| {
                format!("The board's database cannot be reached: {}", told(&error))
            })?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("Board database connection ended: {}", told(&error));
            }
        });
        // A write holds the board until it ends, so none may hang: not on a
        // slow statement, nor when its container goes away in the middle.
        client
            .batch_execute(&format!(
                "SET search_path TO {}; SET statement_timeout='30s'; SET lock_timeout='15s';
                 SET idle_in_transaction_session_timeout='30s';",
                self.schema
            ))
            .await?;
        Ok(client)
    }

    /// A transaction that changes the board. It waits for its turn, and then
    /// sees everything the writes before it did.
    pub async fn write(connection: &mut Connection) -> Result<Transaction<'_>, Error> {
        let tx = connection.transaction().await?;
        tx.execute("SELECT 1 FROM board_state FOR UPDATE", &[])
            .await?;
        Ok(tx)
    }

    /// A transaction that reads the board as it is at one moment.
    pub async fn read(connection: &mut Connection) -> Result<Transaction<'_>, Error> {
        Ok(connection
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?)
    }

    async fn migrate(&self, sqlite: Option<PathBuf>, keep: bool) -> Result<(), Error> {
        let mut connection = self.connection().await?;
        let tx = connection.transaction().await?;
        // Another container may be copying a board: it is waited for. Nothing
        // is sent while this one reads the file to copy, so that may take
        // longer too.
        tx.batch_execute(
            "SET LOCAL lock_timeout='120s'; SET LOCAL statement_timeout='120s';
             SET LOCAL idle_in_transaction_session_timeout='120s'",
        )
        .await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
            .await?;
        tx.batch_execute(&format!(
            "CREATE SCHEMA IF NOT EXISTS {};
             CREATE TABLE IF NOT EXISTS schema_version (version integer NOT NULL);",
            self.schema
        ))
        .await?;
        let version: i32 = tx
            .query_one("SELECT coalesce(max(version),0) FROM schema_version", &[])
            .await?
            .get(0);
        let known = MIGRATIONS.len() as i32;
        if version > known {
            return Err("This board was written by a newer Agent Board".into());
        }
        for (index, migration) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            tx.batch_execute(migration).await?;
            tx.execute(
                "INSERT INTO schema_version(version) VALUES ($1)",
                &[&(index as i32 + 1)],
            )
            .await?;
        }
        let mut copied = None;
        if version == 0 {
            let sqlite = sqlite.filter(|path| path.exists());
            match &sqlite {
                Some(path) => {
                    let (threads, messages) = copy(&tx, path).await.map_err(|error| {
                        let error = explained(error);
                        format!(
                            "The board in {} could not be copied to PostgreSQL, so nothing was \
                             changed: {error}. To start an empty board instead, move that file away.",
                            path.display()
                        )
                    })?;
                    copied = Some(format!(
                        "Copied the board in {} to PostgreSQL: {threads} threads, {messages} \
                         messages. The file is left as it was and is not used any more.",
                        path.display()
                    ));
                }
                None => {
                    tx.execute("INSERT INTO channels(name) VALUES ('general')", &[])
                        .await?;
                }
            }
        }
        if !keep {
            tx.rollback().await?;
            return Ok(());
        }
        tx.commit().await?;
        if let Some(copied) = copied {
            eprintln!("{copied}");
        }
        Ok(())
    }
}

/// An error with its cause: the driver's own text is only "db error".
fn told(error: &tokio_postgres::Error) -> String {
    match (error.as_db_error(), std::error::Error::source(error)) {
        (Some(refused), _) => refused.message().to_owned(),
        (None, Some(cause)) => format!("{error}: {cause}"),
        (None, None) => error.to_string(),
    }
}

/// A failure of the database, told apart from a refusal by the board. Any
/// other error is returned as it is.
pub fn explained(error: Error) -> Error {
    match error.downcast_ref::<tokio_postgres::Error>() {
        Some(cause) => format!("The board's database failed: {}", told(cause)).into(),
        None => error,
    }
}

/// The tables of a board and the columns both databases have, each after the
/// ones its rows refer to.
const TABLES: [(&str, &[&str]); 7] = [
    ("channels", &["id", "name"]),
    (
        "threads",
        &[
            "id",
            "channel",
            "title",
            "label",
            "dependency",
            "owner",
            "expires",
            "done",
            "kind",
            "owner_agent",
            "holder",
            "lapse_told",
        ],
    ),
    (
        "messages",
        &[
            "id",
            "thread",
            "actor",
            "sender_email",
            "body",
            "created",
            "kind",
            "declared_agent",
            "declared_model",
        ],
    ),
    ("message_agents", &["message_id", "chat_id", "name"]),
    (
        "decisions",
        &[
            "id",
            "thread",
            "question_message",
            "options",
            "asked_by",
            "asked_agent",
            "supersedes",
            "choice",
            "note",
            "answer_message",
            "answered_via",
        ],
    ),
    (
        "pending_events",
        &[
            "seq",
            "event_id",
            "type",
            "attributes",
            "occurred_at_ms",
            "origin_chat_id",
        ],
    ),
    ("board_state", &["id", "revision"]),
];

/// How many rows are sent at a time.
const BATCH: usize = 500;

/// Copies a SQLite board into the empty tables of `tx`, keeping every ID, and
/// returns how many threads and messages it had.
async fn copy(tx: &Transaction<'_>, path: &Path) -> Result<(usize, usize), Error> {
    let path = path.to_path_buf();
    let tables = tokio::task::spawn_blocking(move || sqlite_rows(&path)).await??;
    tx.execute("DELETE FROM board_state", &[]).await?;
    for ((table, columns), rows) in TABLES.iter().zip(&tables) {
        let names = columns.join(",");
        // Types are read from the table, so SQLite's 0 and 1 become booleans.
        let insert = format!(
            "INSERT INTO {table}({names}) SELECT {names}
             FROM json_populate_recordset(NULL::{table},$1::text::json)"
        );
        for batch in rows.chunks(BATCH) {
            tx.execute(&insert, &[&Value::from(batch).to_string()])
                .await?;
        }
        if let Some(key) = columns.first().filter(|key| matches!(**key, "id" | "seq")) {
            // board_state counts nothing: it has the one row.
            if *table != "board_state" {
                tx.execute(
                    &format!(
                        "SELECT setval(pg_get_serial_sequence('{table}','{key}'),max({key}))
                         FROM {table} HAVING max({key}) IS NOT NULL"
                    ),
                    &[],
                )
                .await?;
            }
        }
    }
    Ok((tables[1].len(), tables[2].len()))
}

/// Every row of a SQLite board, a list for each of `TABLES`. The board is
/// brought to its last SQLite schema first, in a transaction that is then
/// dropped: the file stays as it was found.
fn sqlite_rows(path: &Path) -> Result<Vec<Vec<Value>>, Error> {
    let mut db = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    upgrade_sqlite(&tx)?;
    TABLES
        .iter()
        .map(|(table, columns)| {
            let pairs: Vec<String> = columns
                .iter()
                .map(|column| match (*table, *column) {
                    // Nullable there, and not here.
                    ("threads", "done") => "'done',coalesce(done,0)".to_owned(),
                    _ => format!("'{column}',{column}"),
                })
                .collect();
            let mut statement = tx.prepare(&format!(
                "SELECT json_object({}) FROM {table} ORDER BY {}",
                pairs.join(","),
                columns[0]
            ))?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.iter()
                .map(|row| {
                    let mut row: Value = serde_json::from_str(row)?;
                    for value in row
                        .as_object_mut()
                        .into_iter()
                        .flat_map(|row| row.values_mut())
                    {
                        // PostgreSQL's text cannot hold this one character.
                        if let Some(text) = value.as_str().filter(|text| text.contains('\0')) {
                            *value = Value::from(text.replace('\0', "\u{fffd}"));
                        }
                    }
                    Ok(row)
                })
                .collect()
        })
        .collect()
}

/// The last schema the board had in SQLite, as 0.2 brought an older one to it.
fn upgrade_sqlite(tx: &rusqlite::Transaction<'_>) -> Result<(), Error> {
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > 2 {
        return Err("it was written by a newer Agent Board".into());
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
        tx.execute_batch(include_str!("sqlite_001.sql"))?;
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
        tx.execute_batch(include_str!("sqlite_002.sql"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardStore;
    use crate::testing::{rows, url as test_url, wait, Schema, TestBoard};
    use serde_json::json;
    use temps_plugin_sdk::prelude::{AuthenticatedCaller, PluginRole};

    fn person(id: i32) -> AuthenticatedCaller {
        AuthenticatedCaller::without_platform_delegation(
            id,
            format!("user{id}@example.test"),
            PluginRole::User,
            ["projects:read", "projects:write"],
        )
    }

    fn refusal<T>(opened: Result<T, Error>) -> String {
        opened.err().expect("refused").to_string()
    }

    /// A board as 0.2 kept it, with something in every table.
    fn board_0_2(path: &Path) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        db.execute_batch(include_str!("sqlite_001.sql")).unwrap();
        db.execute_batch(include_str!("sqlite_002.sql")).unwrap();
        db.execute_batch(
            r#"PRAGMA user_version=2;
            INSERT INTO channels(id,name) VALUES (7,'ops');
            INSERT INTO threads(id,channel,title,label,done) VALUES (3,'ops','Build','ci',1);
            INSERT INTO threads(id,channel,title,label,dependency) VALUES (9,'ops','Deploy','',3);
            INSERT INTO messages(id,thread,actor,sender_email,body) VALUES (20,3,1,'user1@example.test','It''s "done" ✓');
            INSERT INTO messages(id,thread,actor,body,kind) VALUES (31,9,1,'Which region?','decision');
            INSERT INTO messages(id,thread,actor,body) VALUES (32,9,1,'before'||char(0)||'after');
            INSERT INTO message_agents(message_id,chat_id,name) VALUES (31,'12','Builder');
            INSERT INTO decisions(id,thread,question_message,options,asked_by) VALUES (5,9,31,'["eu","us"]',1);
            INSERT INTO pending_events(type,attributes) VALUES ('message.created.v1','{"channel_id":7,"thread_id":9,"message_id":31}');
            UPDATE board_state SET revision=44;"#,
        )
        .unwrap();
        db
    }

    #[test]
    fn a_board_without_a_database_says_how_to_give_it_one() {
        for missing in [None, Some(String::new()), Some("  ".to_owned())] {
            let told = refusal(url(missing));
            assert!(told.starts_with("POSTGRES_URL is not set"), "{told}");
            assert!(told.contains("temps services link --id <service-id>"));
        }
        assert_eq!(url(Some("postgres://db".into())).unwrap(), "postgres://db");

        let told = refusal(wait(Database::open("not an address", "x", None)));
        assert!(
            told.starts_with("POSTGRES_URL is not a PostgreSQL address"),
            "{told}"
        );
        // Nothing listens there: the cause is said, and not the address,
        // which has the password in it.
        let told = refusal(wait(Database::open(
            "postgres://someone:hunter2@127.0.0.1:1/board",
            "x",
            None,
        )));
        assert!(
            told.starts_with("The board's database cannot be reached: "),
            "{told}"
        );
        assert!(!told.contains("hunter2"), "{told}");
    }

    #[test]
    fn a_0_2_board_is_copied_whole_and_its_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite");
        let old = board_0_2(&path);
        // More than is sent at a time.
        old.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 100 UNION ALL SELECT i+1 FROM n WHERE i<1299)
             INSERT INTO messages(id,thread,actor,body) SELECT i,3,1,'note '||i FROM n",
        )
        .unwrap();
        let held = |db: &rusqlite::Connection| -> (i64, i64) {
            db.query_row(
                "SELECT count(*),(SELECT user_version FROM pragma_user_version) FROM messages",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        let before = held(&old);
        // Still open, as it is in the container of the version before.
        let board = TestBoard::from_sqlite(&path).unwrap();
        assert_eq!(held(&old), before);

        let me = person(1);
        let threads = board.call(&me, "list_threads", &json!({}), None).unwrap();
        let shown: Vec<_> = threads
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (&t["id"], &t["title"], &t["status"]))
            .collect();
        assert_eq!(
            shown,
            [
                (&json!(9), &json!("Deploy"), &json!("needs-decision")),
                (&json!(3), &json!("Build"), &json!("done")),
            ]
        );
        let bodies: Vec<String> = board
            .rows("SELECT body FROM messages WHERE id<100 ORDER BY id")
            .iter()
            .map(|row| row.get(0))
            .collect();
        // PostgreSQL has no NUL in its text.
        assert_eq!(
            bodies,
            ["It's \"done\" ✓", "Which region?", "before\u{fffd}after"]
        );
        assert_eq!(
            board.rows("SELECT count(*) FROM messages")[0].get::<_, i64>(0),
            before.0
        );
        assert_eq!(
            board.rows("SELECT id FROM channels WHERE name='ops'")[0].get::<_, i64>(0),
            7
        );
        assert_eq!(
            board.rows("SELECT revision FROM board_state")[0].get::<_, i64>(0),
            44
        );
        assert_eq!(
            board.rows("SELECT count(*) FROM pending_events WHERE length(event_id)=32")[0]
                .get::<_, i64>(0),
            1
        );

        // IDs go on after the ones that were copied, so a link or a cursor
        // somebody kept still means what it did.
        board
            .call(
                &me,
                "answer_decision",
                &json!({"decision_id":5,"choice":"eu"}),
                None,
            )
            .unwrap();
        let new = board
            .call(
                &me,
                "create_thread",
                &json!({"channel":"new","title":"After","body":"After"}),
                None,
            )
            .unwrap();
        assert_eq!(new["id"], 10);
        let ids = &board.rows("SELECT max(id),(SELECT max(id) FROM channels) FROM messages")[0];
        assert_eq!((ids.get(0), ids.get(1)), (1301_i64, 8_i64));
    }

    #[test]
    fn a_board_that_cannot_be_copied_changes_nothing_and_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let newer = dir.path().join("newer.sqlite");
        board_0_2(&newer)
            .execute_batch("PRAGMA user_version=3")
            .unwrap();
        let broken = dir.path().join("broken.sqlite");
        std::fs::write(&broken, "this was never a database, and it is long enough").unwrap();
        let schema = Schema::new();
        for (file, why) in [
            (&newer, "written by a newer Agent Board"),
            (&broken, "not a database"),
        ] {
            let told = refusal(wait(BoardStore::open(
                &test_url(),
                &schema.0,
                Some(file.clone()),
                true,
            )));
            assert!(told.contains(why), "{told}");
            assert!(told.contains(&file.display().to_string()), "{told}");
            assert!(told.contains("move that file away"), "{told}");
        }
        // No half of a board stays behind: the next start is a first one.
        let store = wait(BoardStore::open(&test_url(), &schema.0, None, true)).unwrap();
        let channels = rows(&store.database, "SELECT name FROM channels");
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].get::<_, &str>(0), "general");
    }

    /// The version before runs until the new one has shown that it can start,
    /// and may run on if that deployment is given up.
    #[test]
    fn a_rehearsal_keeps_nothing_so_what_is_written_after_it_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite");
        let old = board_0_2(&path);
        let schema = Schema::new();
        let rehearse = |file: &Path| {
            wait(Database::rehearse(
                &test_url(),
                &schema.0,
                Some(file.to_path_buf()),
            ))
        };
        rehearse(&path).unwrap();
        old.execute_batch("INSERT INTO messages(id,thread,actor,body) VALUES (33,9,1,'later')")
            .unwrap();

        let broken = dir.path().join("broken.sqlite");
        std::fs::write(&broken, "this was never a database, and it is long enough").unwrap();
        let told = refusal(rehearse(&broken));
        assert!(told.contains("not a database"), "{told}");

        let store = wait(BoardStore::open(
            &test_url(),
            &schema.0,
            Some(path.clone()),
            true,
        ))
        .unwrap();
        let last = &rows(&store.database, "SELECT max(id) FROM messages")[0];
        assert_eq!(last.get::<_, i64>(0), 33);
        // Each later start rehearses too, and finds the board as it is.
        rehearse(&path).unwrap();
        assert_eq!(rows(&store.database, "SELECT 1 FROM messages").len(), 4);
    }

    #[test]
    fn a_file_is_copied_only_into_a_board_that_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite");
        let board = TestBoard::new();
        drop(board_0_2(&path));
        let again = board.again(Some(path));
        assert!(rows(&again.database, "SELECT id FROM messages").is_empty());
    }

    #[test]
    fn containers_that_start_together_make_one_board() {
        let schema = Schema::new();
        let url = test_url();
        let opened = wait(async {
            let open = || BoardStore::open(&url, &schema.0, None, true);
            tokio::join!(open(), open(), open(), open())
        });
        let store = opened.0.unwrap();
        opened.1.unwrap();
        opened.2.unwrap();
        opened.3.unwrap();
        assert_eq!(rows(&store.database, "SELECT 1 FROM channels").len(), 1);
        assert_eq!(
            rows(&store.database, "SELECT 1 FROM schema_version").len(),
            1
        );
    }

    #[test]
    fn a_board_of_a_newer_version_is_not_opened() {
        let board = TestBoard::new();
        board.execute("INSERT INTO schema_version(version) VALUES (99)");
        let told = refusal(wait(BoardStore::open(
            &test_url(),
            &board.schema.0,
            None,
            true,
        )));
        assert_eq!(told, "This board was written by a newer Agent Board");
    }

    /// A `catch_up` cursor is the last message its reader saw. A message with
    /// a lower ID that appeared after it would never be read.
    #[test]
    fn a_write_waits_for_the_one_before_it_to_be_visible() {
        let board = TestBoard::new();
        let other = board.again(None);
        let me = person(1);
        let args = json!({"channel":"ops","title":"Second","body":"Second"});
        wait(async {
            let mut connection = board.store.database.connection().await.unwrap();
            let first = Database::write(&mut connection).await.unwrap();
            let second = other.call(&me, "create_thread", &args, None);
            tokio::pin!(second);
            assert!(
                tokio::time::timeout(Duration::from_millis(300), &mut second)
                    .await
                    .is_err(),
                "it did not wait its turn"
            );
            first.commit().await.unwrap();
            second.await.unwrap();
        });
    }

    #[test]
    fn a_task_is_claimed_once_however_many_ask_for_it() {
        let board = TestBoard::new();
        let other = board.again(None);
        let call = json!({"channel":"ops","title":"Ship","body":"Ship it"});
        let id = board
            .call(&person(1), "create_thread", &call, None)
            .unwrap()["id"]
            .clone();
        let claims = wait(async {
            let mut claims = tokio::task::JoinSet::new();
            for user in 1..=12 {
                let store = if user % 2 == 0 { &board.store } else { &other }.clone();
                let args = json!({"id":id});
                claims.spawn(
                    async move { store.call(&person(user), "claim_task", &args, None).await },
                );
            }
            claims.join_all().await
        });
        let (won, lost): (Vec<_>, Vec<_>) = claims.into_iter().partition(Result::is_ok);
        assert_eq!(won.len(), 1);
        for refused in lost {
            assert_eq!(refused.unwrap_err().to_string(), "Task is claimed");
        }
    }

    #[test]
    fn a_connection_the_server_closed_is_replaced() {
        let board = TestBoard::new();
        let id: i32 = board.rows("SELECT pg_backend_pid()")[0].get(0);
        let other = board.again(None);
        rows(
            &other.database,
            &format!("SELECT pg_terminate_backend({id},5000)"),
        );
        // The end of the connection is read by a task of its own.
        std::thread::sleep(Duration::from_millis(200));
        let next: i32 = board.rows("SELECT pg_backend_pid()")[0].get(0);
        assert_ne!(next, id);
    }

    #[test]
    fn a_body_postgresql_cannot_keep_is_refused_by_name() {
        let board = TestBoard::new();
        let refused = board
            .call(
                &person(1),
                "create_thread",
                &json!({"channel":"ops","title":"Dump","body":"a\u{0}b"}),
                None,
            )
            .unwrap_err()
            .to_string();
        assert!(refused.contains("body"), "{refused}");
        assert!(!refused.contains("database"), "{refused}");
    }
}
