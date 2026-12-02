use cja::server::routes::TypedPath;

#[derive(TypedPath)]
#[typed_path("/things/{r#type}")]
struct Thing {
    r#type: u32,
}

fn main() {
    let _ = Thing { r#type: 1 };
}
