fn main() {
    println!("{}", option_env!("GIT_SHA").unwrap_or("MISSING"));
}
