//! Makes sure the (gitignored) Surfer asset folder exists so the embedded
//! asset set is simply empty in a fresh clone, and rebuilds when it changes.

fn main() {
    let dir = std::path::Path::new("assets/surfer");
    if let Err(e) = std::fs::create_dir_all(dir) {
        println!("cargo:warning=cannot create {}: {e}", dir.display());
    }
    println!("cargo:rerun-if-changed=assets/surfer");
    println!("cargo:rerun-if-changed=build.rs");
}
