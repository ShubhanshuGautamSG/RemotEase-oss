//! `rust-embed` needs `ui/dist` to exist at compile time, but the directory
//! is git-ignored and only populated by `npm run build` (Task 12). Materialize
//! a single placeholder page when the build output is absent so the crate
//! compiles from a clean checkout.

use std::fs;
use std::path::Path;

const PLACEHOLDER: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Remotease</title></head><body><h1>Remotease</h1><p>UI build pending — run <code>npm run build</code> in <code>ui/</code>.</p></body></html>\n";

fn main() {
    let dist = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("ui")
        .join("dist");
    println!("cargo:rerun-if-changed={}", dist.display());
    let index = dist.join("index.html");
    if !index.exists() {
        fs::create_dir_all(&dist).expect("create ui/dist");
        fs::write(&index, PLACEHOLDER).expect("write ui/dist/index.html");
    }
}
