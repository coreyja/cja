//! Typed routes: one declaration registers a route and builds links to it.
//!
//! A route struct names its path and its parameters once. Registration goes
//! through [`RouterExt::typed_get`] (and the other `typed_*` methods), which
//! reads the path off the handler's first argument, and links are built from
//! the same struct with [`ToString::to_string`] — so renaming a route,
//! removing it, or changing its parameters breaks the build at every link
//! site instead of shipping a 404.
//!
//! # Declaring and registering
//!
//! ```
//! use axum::{Router, body::Body};
//! use cja::server::routes::{RouterExt, TypedPath};
//! use serde::Deserialize;
//! use tower::ServiceExt as _;
//!
//! #[derive(TypedPath, Deserialize)]
//! #[typed_path("/posts/{id}")]
//! struct PostShow {
//!     id: u64,
//! }
//!
//! async fn show(p: PostShow) -> String {
//!     p.id.to_string()
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router: Router = Router::new().typed_get(show);
//!     let response = router
//!         .oneshot(
//!             http::Request::get(PostShow { id: 42 }.to_string())
//!                 .body(Body::empty())
//!                 .unwrap(),
//!         )
//!         .await
//!         .unwrap();
//!     assert_eq!(response.status(), 200);
//!     let body = axum::body::to_bytes(response.into_body(), usize::MAX)
//!         .await
//!         .unwrap();
//!     assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "42");
//! }
//! ```
//!
//! The typed path struct must be the handler's **first** argument; other
//! extractors (`State`, `Session`, …) follow it. Parameter values are
//! percent-encoded when building links, so a slug containing `/`, a space,
//! or non-ASCII characters round-trips through the route.
//!
//! # Query parameters
//!
//! Query strings are optional and typed — call [`TypedPath::with_query_params`]
//! with any `Serialize` struct:
//!
//! ```rust,ignore
//! #[derive(TypedPath)]
//! #[typed_path("/posts")]
//! struct PostIndex;
//!
//! #[derive(serde::Serialize)]
//! struct Pagination {
//!     page: u32,
//! }
//!
//! let url = PostIndex.with_query_params(Pagination { page: 3 }).to_uri();
//! ```
//!
//! # Mixing with plain routes
//!
//! Typed and plain string `.route()` calls sit on the same router, so an app
//! can migrate one route at a time:
//!
//! ```rust,ignore
//! Router::new()
//!     .typed_get(post_show)
//!     .route("/plain", get(plain_handler))
//! ```
//!
//! # Host routers
//!
//! Routes bind to per-host routers the same way — see [`super::App::host`]
//! (DEV-2001).
//!
//! # Notes
//!
//! - Named and tuple structs need `serde::Deserialize` (the handler side
//!   extracts through `axum::extract::Path`); unit structs do not.
//! - An empty parameter value builds a trailing slash that matches no
//!   capture segment — the route 404s rather than erroring.
//! - Apps need no `axum-extra` dependency of their own; cja owns the version.
//!   An app adding a *different major* of `axum-extra` directly would get
//!   distinct trait types — don't.

#[doc(hidden)]
pub mod reexports {
    // The glob brings `TypedPath` into BOTH namespaces: axum-extra's trait in
    // the type namespace, and axum-macros' derive in the macro namespace. The
    // explicit import below shadows only the macro-namespace binding (with our
    // cja-owned derive), so `reexports::TypedPath` is the trait in the type
    // namespace and OUR derive in the macro namespace. Two plain `pub use`
    // statements cannot do this — they are E0252 in the macro namespace.
    pub use axum_extra::routing::*;
    pub use cja_macros::TypedPath;
}

pub use reexports::{RouterExt, TypedPath, WithQueryParams};

#[doc(hidden)]
pub mod __private {
    pub use axum::extract::{FromRequestParts, Path};
    pub use http;
    pub use percent_encoding::utf8_percent_encode;

    use percent_encoding::{AsciiSet, CONTROLS};

    // Copied from axum-extra 0.10.3 (itself from rust-url's parser.rs):
    // controls + space " < > ` # ? { } / %; percent-encoding also always
    // escapes non-ASCII bytes, so those round-trip too.
    const FRAGMENT: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`');
    const PATH: &AsciiSet = &FRAGMENT.add(b'#').add(b'?').add(b'{').add(b'}');
    pub const PATH_SEGMENT: &AsciiSet = &PATH.add(b'/').add(b'%');
}
