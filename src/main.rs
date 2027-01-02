use temps_plugin_sdk::prelude::*;
use temps_plugin_sdk::runtime::{run_plugin, ServiceEnvironment};

/// The file an earlier version kept the board in, in its data directory.
const EARLIER: &str = "board.sqlite";

#[derive(Default)]
struct Board;

impl ExternalPlugin for Board {
    fn manifest(&self) -> PluginManifest {
        let mut manifest = PluginManifest::builder("agent-board", env!("CARGO_PKG_VERSION"))
            .display_name("Agent Board")
            .description("Shared channels, task leases, decisions and threaded updates for people and agents")
            .requires_db(false);
        for event in watches::declarations() {
            manifest = manifest.published_event(event);
        }
        manifest
            .nav(NavEntry {
                label: "Agent Board".into(),
                icon: "layout-list".into(),
                section: NavSection::Platform,
                path: "/agent-board".into(),
                order: 43,
            })
            .build()
    }

    fn router(&self, ctx: PluginContext) -> axum::Router {
        // The board an earlier version kept in the service's volume, if any.
        let earlier = ctx.data_dir().join(EARLIER);
        let opened = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let url = db::url(std::env::var(db::URL_VARIABLE).ok())?;
                board::BoardStore::open(&url, db::SCHEMA, Some(earlier), true).await
            })
        });
        let store = opened.unwrap_or_else(|error| stop(error));
        watches::start(store.clone(), ctx.temps().clone());
        board::watch_leases(store.clone());
        board::router_with(store, axum::routing::post(board::mcp))
    }

    fn openapi_schema(&self) -> Option<utoipa::openapi::OpenApi> {
        Some(board::ai_schema())
    }
}

mod board;
mod db;
#[cfg(test)]
mod testing;
mod watches;

fn stop(error: impl std::fmt::Display) -> ! {
    eprintln!("Agent Board cannot start: {error}");
    std::process::exit(1)
}

/// Stops a deployment that could not serve the board.
///
/// The SDK answers health checks as soon as it listens, and asks for the
/// router only once Temps connects, by when the version before is gone. So
/// what the router needs is tried before the SDK listens: the deployment then
/// fails with the reason in its log, and that version keeps running.
fn check_before_listening() {
    // Without a service's environment the SDK says what is missing, and a
    // plugin Temps runs as its own process is not deployed at all.
    let Ok(environment) = ServiceEnvironment::from_lookup(|name| std::env::var(name).ok()) else {
        return;
    };
    if std::env::args().any(|argument| argument.starts_with("--socket-path")) {
        return;
    }
    let tried = tokio::runtime::Runtime::new()
        .map_err(db::Error::from)
        .and_then(|runtime| {
            let url = db::url(std::env::var(db::URL_VARIABLE).ok())?;
            let earlier = environment.data_dir.join(EARLIER);
            runtime.block_on(db::Database::rehearse(&url, db::SCHEMA, Some(earlier)))
        });
    if let Err(error) = tried {
        stop(error);
    }
}

fn main() {
    check_before_listening();
    run_plugin(Board);
}
