use cja::server::routes::TypedPath;

#[derive(TypedPath)]
#[typed_path("/posts/{post-id}")]
struct PostShow(u32);

fn main() {
    let _ = PostShow(1);
}
