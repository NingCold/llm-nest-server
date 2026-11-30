//! Public account handoff. Only these compiled assets are served; private directories are never mounted.
use axum::{Router, http::header, response::IntoResponse, routing::get};
use std::sync::Arc;

use crate::AppState;

fn asset(mime: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        ],
        body,
    )
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/",
            get(|| async {
                asset(
                    "text/html; charset=utf-8",
                    include_str!("../account/index.html"),
                )
            }),
        )
        .route(
            "/account.css",
            get(|| async {
                asset(
                    "text/css; charset=utf-8",
                    include_str!("../account/account.css"),
                )
            }),
        )
        .route(
            "/account.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_str!("../account/account.js"),
                )
            }),
        )
        .route(
            "/nest.svg",
            get(|| async { asset("image/svg+xml", include_str!("../account/nest.svg")) }),
        )
}
