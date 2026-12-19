use std::{env, fs::OpenOptions, io::Write as _};

fn main() {
    cja_build::emit_build_info();
    if let Ok(path) = env::var("CJA_GITSHA_MARKER") {
        writeln!(
            OpenOptions::new().create(true).append(true).open(path).unwrap(),
            "run"
        )
        .unwrap();
    }
}
