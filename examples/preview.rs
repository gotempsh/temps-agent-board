use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::{from_fn, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Extension, Router,
};
use temps_plugin_sdk::prelude::{AuthenticatedCaller, PluginRole};

#[path = "../src/board.rs"]
mod board;
// The preview has no version before it to rehearse for.
#[allow(dead_code)]
#[path = "../src/db.rs"]
mod db;
#[cfg(test)]
#[path = "../src/testing.rs"]
mod testing;

const ADDRESS: &str = "127.0.0.1:18763";

async fn loopback_only(request: Request, next: Next) -> Response {
    let headers = request.headers();
    if headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        != Some(ADDRESS)
        || headers
            .get(header::ORIGIN)
            .is_some_and(|value| value != "http://127.0.0.1:18763")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

#[tokio::main]
async fn main() -> Result<(), board::Error> {
    // `cargo run --example preview [schema]`: a board of its own for each name.
    let url = db::url(std::env::var(db::URL_VARIABLE).ok())?;
    let schema = std::env::args().nth(1);
    let caller = AuthenticatedCaller::without_platform_delegation(
        1,
        "preview@localhost",
        PluginRole::User,
        ["projects:read", "projects:write"],
    );
    let store =
        board::BoardStore::open(&url, schema.as_deref().unwrap_or(db::SCHEMA), None, false).await?;
    board::watch_leases(store.clone());
    let app = Router::new()
        .route(
            "/",
            get(|| async { Redirect::temporary("/api/x/agent-board/ui/") }),
        )
        .nest(
            "/api/x/agent-board",
            board::router_with(
                store,
                post(
                    |state, Extension(caller): Extension<AuthenticatedCaller>, request| {
                        board::mcp(state, caller, axum::http::HeaderMap::new(), request)
                    },
                ),
            ),
        )
        .layer(Extension(caller))
        .layer(from_fn(loopback_only));
    axum::serve(tokio::net::TcpListener::bind(ADDRESS).await?, app).await?;
    Ok(())
}
