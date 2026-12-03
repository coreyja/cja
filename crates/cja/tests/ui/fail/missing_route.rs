use cja::server::routes::TypedPath;
use serde::Deserialize;

#[derive(TypedPath, Deserialize)]
#[typed_path("/posts/{id}")]
struct PostShow {
    id: u64,
}

fn main() {
    let _ = PostShow { id: 1 };
    // `PostPage` was `PostShow` before the rename; this link site is now stale.
    let _ = PostPage { id: 1 }.to_string();
}
