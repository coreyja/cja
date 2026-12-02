use cja::server::routes::TypedPath;

#[derive(TypedPath)]
#[typed_path("/users/{id}/teams/{team_id}")]
struct UsersMember {
    id: u32,
}

#[derive(TypedPath)]
#[typed_path("/users/{id}")]
struct UsersTeam {
    id: u32,
    team_id: u32,
}

fn main() {
    let _ = UsersMember { id: 1 };
    let _ = UsersTeam { id: 1, team_id: 2 };
}
