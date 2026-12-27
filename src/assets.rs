use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::LazyLock;

use axum::extract::RawQuery;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use include_dir::Dir;

// The stylesheet's fingerprint: a hash of its content, so a new Drizzle version
// gets a new URL and browsers can cache each one indefinitely. ponytail:
// std's hasher may change across Rust releases; that only costs visitors one
// extra download after a toolchain update.
static FINGERPRINT: LazyLock<String> =
    LazyLock::new(|| fingerprint(drizzle_css::CSS_MIN.as_bytes()));

fn fingerprint(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

// The current fingerprinted URL never changes; anything else revalidates.
const fn cache_control(current: bool) -> &'static str {
    if current {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

static HREF: LazyLock<String> = LazyLock::new(|| format!("/style.css?v={}", *FINGERPRINT));

// What pages link to: `/style.css?v=<fingerprint>`.
pub fn stylesheet_href() -> &'static str {
    &HREF
}

// Serve the drizzle-css stylesheet from an embedded constant (no static
// files). The current fingerprinted URL is immutable; anything else (a bare
// `/style.css`, an old fingerprint) is revalidated, so it can't go stale.
pub async fn stylesheet(RawQuery(query): RawQuery) -> impl IntoResponse {
    let current = query
        .as_deref()
        .and_then(|q| q.strip_prefix("v="))
        .is_some_and(|v| v == *FINGERPRINT);
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, cache_control(current)),
        ],
        drizzle_css::CSS_MIN,
    )
}

// A site's own static files (`Site::assets`), served under `/assets/` and
// fingerprinted like the stylesheet. Built at load, from the embedded tree.
#[derive(Clone, Default)]
pub struct Assets {
    // Relative path ("js/app.js") → the file's bytes and fingerprint.
    files: HashMap<String, (&'static [u8], String)>,
    // `Site::stylesheet`: a path in `files`, linked after Drizzle.
    stylesheet: Option<String>,
}

pub const PREFIX: &str = "/assets/";

impl Assets {
    // Every file under `dir`, and the stylesheet, which must be one of them.
    pub fn load(
        dir: Option<&'static Dir<'static>>,
        stylesheet: Option<&str>,
    ) -> Result<Self, String> {
        let mut files = HashMap::new();
        if let Some(dir) = dir {
            collect(dir, dir, &mut files);
        }
        let stylesheet = stylesheet.map(|path| path.trim_start_matches('/').to_owned());
        if let Some(path) = &stylesheet
            && !files.contains_key(path)
        {
            return Err(format!("stylesheet {path} is not in the site's assets"));
        }
        Ok(Self { files, stylesheet })
    }

    pub fn href(&self, path: &str) -> String {
        let path = path.trim_start_matches('/');
        match self.files.get(path) {
            Some((_, fingerprint)) => format!("{PREFIX}{path}?v={fingerprint}"),
            None => format!("{PREFIX}{path}"),
        }
    }

    pub fn stylesheet_href(&self) -> Option<String> {
        self.stylesheet.as_deref().map(|path| self.href(path))
    }

    // Each file's path and bytes, for `Site::export`.
    pub fn files(&self) -> impl Iterator<Item = (&str, &'static [u8])> {
        self.files
            .iter()
            .map(|(path, (bytes, _))| (path.as_str(), *bytes))
    }

    // Serve one file, cached like the stylesheet. `nosniff`, since an
    // unknown extension is served as bytes and mustn't be guessed into HTML.
    pub fn serve(&self, path: &str, query: Option<&str>) -> Response {
        let Some((bytes, fingerprint)) = self.files.get(path) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let current = query
            .and_then(|q| q.strip_prefix("v="))
            .is_some_and(|v| v == fingerprint);
        (
            [
                (header::CONTENT_TYPE, content_type(path)),
                (header::CACHE_CONTROL, cache_control(current)),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            *bytes,
        )
            .into_response()
    }
}

// Paths are relative to `root`: include_dir keeps them relative to the
// macro's root, so a subtree (`ROOT.get_dir("static")`) would otherwise be
// served under its own name.
fn collect(
    root: &Dir<'static>,
    dir: &'static Dir<'static>,
    files: &mut HashMap<String, (&'static [u8], String)>,
) {
    for file in dir.files() {
        let path = file
            .path()
            .strip_prefix(root.path())
            .unwrap_or_else(|_| file.path());
        let path = path.to_string_lossy().replace('\\', "/");
        files.insert(path, (file.contents(), fingerprint(file.contents())));
    }
    for sub in dir.dirs() {
        collect(root, sub, files);
    }
}

// ponytail: a fixed table of web types; add one when a site serves it.
fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map_or("", |(_, ext)| ext);
    match ext.to_ascii_lowercase().as_str() {
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}
