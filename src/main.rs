use temps_plugin_sdk::prelude::*;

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
        let earlier = ctx.data_dir().join("board.sqlite");
        let opened = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let url = db::url(std::env::var(db::URL_VARIABLE).ok())?;
                board::BoardStore::open(&url, db::SCHEMA, Some(earlier), true).await
            })
        });
        // Without its database the board stops here, so the deployment fails
        // with the reason in its log and the version before it keeps running.
        let store = opened.unwrap_or_else(|error| {
            eprintln!("Agent Board cannot start: {error}");
            std::process::exit(1);
        });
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
temps_plugin_sdk::main!(Board);
