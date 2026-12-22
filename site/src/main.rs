//! The Sherwood docs, built with Sherwood.
//!
//!   cargo run -p sherwood-site               # serve on :3000 (and SSH on :2222)
//!   cargo run -p sherwood-site -- <dir>      # export static files to <dir>

use std::path::Path;

use include_dir::{Dir, include_dir};
use sherwood::Site;

static CONTENT: Dir = include_dir!("$CARGO_MANIFEST_DIR/content");

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let site = Site::new(&CONTENT);
    match std::env::args().nth(1) {
        Some(dir) => site.export(Path::new(&dir))?,
        None => site.serve().await?,
    }
    Ok(())
}
