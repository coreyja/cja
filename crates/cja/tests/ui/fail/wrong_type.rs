use cja::server::routes::TypedPath;
use serde::Deserialize;

#[derive(TypedPath, Deserialize)]
#[typed_path("/posts/{id}")]
struct PostShow {
    id: u64,
}

fn main() {
    let _ = PostShow { id: "one" }.to_string();
}
