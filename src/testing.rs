//! Boards for tests: each in a PostgreSQL schema of its own, which is dropped
//! with it, and with calls that block, so a test reads from top to bottom.

use crate::board::{AgentSender, BoardStore, Error};
use crate::db::Database;
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::LazyLock;
use temps_plugin_sdk::prelude::AuthenticatedCaller;
use tokio_postgres::Row;

/// The connections of every test board live here, for as long as the tests do.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
});

/// Runs to the end. On a thread of its own, so an async test may call it too.
pub fn wait<F>(future: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    std::thread::scope(|scope| scope.spawn(|| RUNTIME.block_on(future)).join().unwrap())
}

/// The database the tests use. They fail without one: a test that skips
/// itself says nothing about the board.
pub fn url() -> String {
    std::env::var("AGENT_BOARD_TEST_DATABASE_URL").expect(
        "set AGENT_BOARD_TEST_DATABASE_URL to a PostgreSQL the tests may create schemas in, \
         for example postgres://postgres:board@127.0.0.1:5432/postgres (see README.md)",
    )
}

/// A schema no other test uses.
pub struct Schema(pub String);

impl Schema {
    pub fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros();
        Self(format!(
            "board_test_{started}_{}_{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ))
    }
}

impl Drop for Schema {
    fn drop(&mut self) {
        wait(async {
            let Ok((client, connection)) =
                tokio_postgres::connect(&url(), tokio_postgres::NoTls).await
            else {
                return;
            };
            tokio::spawn(connection);
            let _ = client
                .batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.0))
                .await;
        });
    }
}

pub struct TestBoard {
    pub store: BoardStore,
    pub schema: Schema,
    publish: bool,
}

impl TestBoard {
    pub fn new() -> Self {
        Self::open(None, false).unwrap()
    }

    /// One that queues events for watchers.
    pub fn publishing() -> Self {
        Self::open(None, true).unwrap()
    }

    /// One that starts from the board an earlier version kept in this file.
    pub fn from_sqlite(path: &Path) -> Result<Self, Error> {
        Self::open(Some(path.to_path_buf()), true)
    }

    fn open(sqlite: Option<PathBuf>, publish: bool) -> Result<Self, Error> {
        let schema = Schema::new();
        let store = wait(BoardStore::open(&url(), &schema.0, sqlite, publish))?;
        Ok(Self {
            store,
            schema,
            publish,
        })
    }

    /// The same board, as another container of the plugin opens it.
    pub fn again(&self, sqlite: Option<PathBuf>) -> BoardStore {
        wait(BoardStore::open(
            &url(),
            &self.schema.0,
            sqlite,
            self.publish,
        ))
        .unwrap()
    }

    pub fn call(
        &self,
        caller: &AuthenticatedCaller,
        name: &str,
        args: &Value,
        sender: Option<&AgentSender>,
    ) -> Result<Value, Error> {
        wait(self.store.call(caller, name, args, sender))
    }

    pub fn note_lapsed_leases(&self) -> Result<usize, Error> {
        wait(self.store.note_lapsed_leases())
    }

    /// Changes the tables directly, where the board has no call for it.
    pub fn execute(&self, sql: &str) {
        wait(async {
            let connection = self.store.database.connection().await.unwrap();
            connection.batch_execute(sql).await.unwrap();
        });
    }

    pub fn rows(&self, sql: &str) -> Vec<Row> {
        rows(&self.store.database, sql)
    }

    /// Every lease on the board ends now.
    pub fn run_out(&self) {
        self.execute("UPDATE threads SET expires=unixepoch()-1");
    }
}

pub fn rows(database: &Database, sql: &str) -> Vec<Row> {
    wait(async {
        let connection = database.connection().await.unwrap();
        connection.query(sql, &[]).await.unwrap()
    })
}
