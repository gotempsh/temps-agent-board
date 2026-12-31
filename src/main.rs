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
        let store = board::BoardStore::open(ctx.data_dir().join("board.sqlite"), true)
            .expect("initialize board");
        watches::start(store.clone(), ctx.temps().clone());
        board::watch_leases(store.clone());
        board::router_with(store, axum::routing::post(board::mcp))
    }

    fn openapi_schema(&self) -> Option<utoipa::openapi::OpenApi> {
        Some(board::ai_schema())
    }
}

mod board;
mod watches;
temps_plugin_sdk::main!(Board);
