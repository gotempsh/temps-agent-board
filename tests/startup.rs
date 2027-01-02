//! The compiled plugin, started as Temps starts a deployment of it. Temps
//! replaces the version before once the new one answers health checks, so a
//! board that cannot work has to stop before it answers any.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Stopped with the test, also when it fails.
struct Plugin {
    child: Child,
    port: u16,
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Plugin {
    fn start(data: &Path, database: Option<&str>) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_temps-agent-board"));
        command
            .env_remove("POSTGRES_URL")
            .env("PORT", port.to_string())
            .env("TEMPS_PLUGIN_SECRET", "a-secret-of-this-test")
            .env("TEMPS_PLUGIN_DATA_DIR", data)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(database) = database {
            command.env("POSTGRES_URL", database);
        }
        Self {
            child: command.spawn().unwrap(),
            port,
        }
    }

    fn healthy(&self) -> bool {
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", self.port)) else {
            return false;
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut answer = [0; 12];
        stream
            .write_all(b"GET /health HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .is_ok()
            && stream.read_exact(&mut answer).is_ok()
            && &answer == b"HTTP/1.1 200"
    }

    /// What it said when it stopped. It may not have been healthy before.
    fn refused(mut self) -> String {
        let started = Instant::now();
        let status = loop {
            assert!(!self.healthy(), "it looked healthy");
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "it stayed up");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(1));
        let mut told = String::new();
        let mut log = self.child.stderr.take().unwrap();
        log.read_to_string(&mut told).unwrap();
        told
    }
}

fn test_database() -> String {
    std::env::var("AGENT_BOARD_TEST_DATABASE_URL")
        .expect("set AGENT_BOARD_TEST_DATABASE_URL (see README.md)")
}

#[test]
fn a_board_without_its_database_stops_before_it_looks_healthy() {
    let data = tempfile::tempdir().unwrap();
    let told = Plugin::start(data.path(), None).refused();
    assert!(
        told.contains("Agent Board cannot start: POSTGRES_URL is not set"),
        "{told}"
    );
    let told = Plugin::start(data.path(), Some("postgres://x:y@127.0.0.1:1/board")).refused();
    assert!(
        told.contains("Agent Board cannot start: The board's database cannot be reached"),
        "{told}"
    );
}

#[test]
fn a_board_that_cannot_be_copied_stops_before_it_looks_healthy() {
    // The plugin's schema has one name, so this needs a database without one.
    let database = OwnDatabase::new();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        data.path().join("board.sqlite"),
        "this was never a database, and it is long enough",
    )
    .unwrap();
    let told = Plugin::start(data.path(), Some(&database.url)).refused();
    assert!(told.contains("could not be copied to PostgreSQL"), "{told}");
}

#[test]
fn a_board_that_can_start_is_healthy_and_has_changed_nothing_yet() {
    let database = OwnDatabase::new();
    let data = tempfile::tempdir().unwrap();
    let mut plugin = Plugin::start(data.path(), Some(&database.url));
    let started = Instant::now();
    while !plugin.healthy() {
        assert_eq!(plugin.child.try_wait().unwrap(), None, "it stopped");
        assert!(started.elapsed() < Duration::from_secs(30), "not healthy");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Temps has not connected, so the version before may still be in use.
    let schemas = database.count("SELECT count(*) FROM pg_namespace WHERE nspname='agent_board'");
    assert_eq!(schemas, 0);
}

/// A database of one test, dropped with it.
struct OwnDatabase {
    name: String,
    url: String,
}

fn on(url: &str, run: impl AsyncFnOnce(&tokio_postgres::Client)) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        run(&client).await;
    });
}

impl OwnDatabase {
    fn new() -> Self {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let name = format!(
            "board_startup_{}_{}",
            std::process::id(),
            COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let server = test_database();
        on(&server, async |client| {
            client
                .batch_execute(&format!("CREATE DATABASE {name}"))
                .await
                .unwrap();
        });
        let (address, _) = server.rsplit_once('/').unwrap();
        Self {
            url: format!("{address}/{name}"),
            name,
        }
    }

    fn count(&self, sql: &str) -> i64 {
        let mut found = 0;
        on(&self.url, async |client| {
            found = client.query_one(sql, &[]).await.unwrap().get(0);
        });
        found
    }
}

impl Drop for OwnDatabase {
    fn drop(&mut self) {
        on(&test_database(), async |client| {
            let _ = client
                .batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
                .await;
        });
    }
}
