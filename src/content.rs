//! Site content, discovered from a `content/` tree the site embeds at compile
//! time (`include_dir!`) and passes to `load`.
//!
//! Document-driven: the directory structure *is* the site.
//! - `content/index.md` → `/`, `content/about.md` → `/about`.
//! - Every subdirectory is a listing: `content/blog/` → `/blog`, listing its
//!   docs and subdirectories; `content/blog/hello.md` → `/blog/hello`.
//! - A subdirectory's `index.md` is optional and supplies the listing's
//!   title, nav entry, and intro text. The root has no listing — its
//!   `index.md` is the home page.
//! - `_`/`.`-prefixed files and directories (drafts, partials, dotfiles) and
//!   non-Markdown files are ignored.
//!
//! Frontmatter is optional. Built-in keys: `title` (falls back to the first
//! `# heading`, then the filename), `nav` + `order` (nav entry), `date`
//! (shown, and sorts a listing newest-first when every entry has one). All
//! keys are kept in `Doc::meta`.
//!
//! A directory's `index.md` may also declare a schema for the docs beneath it
//! — `required` (comma-separated keys), `sort` (`key`/`-key`), `strict`
//! (reject other keys) — and default templates (`default_layout` for docs,
//! `default_index_layout` for listings), each inherited per key from the
//! nearest ancestor that sets it, so the root `index.md` sets site-wide rules.
//! See `Schema`. A page's own `layout` key picks its template, for that page
//! only. Template names are checked against the `Registry`.
//!
//! Both frontends render the same `Content` — HTTP to HTML, SSH to text. Malformed frontmatter, bad names, and route
//! clashes fail loudly at startup: the files are authored content, so an error
//! is a bug to surface, not swallow.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::assets::Assets;
use crate::layouts::Layouts;
use include_dir::Dir;
use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

pub struct Doc {
    pub path: String,
    pub title: String,
    pub meta: BTreeMap<String, String>,
    pub body: String,
    // The listing this doc sits in; None for docs at the content root.
    pub parent: Option<usize>,
    // Template name: its own `layout`, else the nearest `default_layout`.
    // None renders with the built-in doc template.
    pub layout: Option<String>,
}

impl Doc {
    pub fn date(&self) -> Option<&str> {
        self.meta.get("date").map(String::as_str)
    }
}

// A directory's index page: its intro (the `index.md` body, if any) and entries.
pub struct Listing {
    pub path: String,
    pub title: String,
    pub intro: String,
    pub entries: Vec<Entry>,
    // The enclosing listing; None for directories at the content root.
    pub parent: Option<usize>,
    // Template name: its index.md `layout`, else the nearest
    // `default_index_layout`. None renders with the built-in listing template.
    pub layout: Option<String>,
}

// Something a link can open, as an index into `Content::docs`/`listings` — so
// the SSH frontend can open it directly; HTTP uses the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Doc(usize),
    Listing(usize),
}

pub struct Entry {
    pub title: String,
    pub path: String,
    pub date: Option<String>,
    pub target: Target,
}

pub struct NavLink {
    pub label: String,
    pub path: String,
    // What it opens over SSH; None for a registered route, which has no
    // terminal screen yet (ROADMAP.md step 5).
    pub target: Option<Target>,
}

// All content, loaded once at startup and shared by both frontends.
pub struct Content {
    pub docs: Vec<Doc>,
    pub listings: Vec<Listing>,
    // Docs and listings with a `nav` key, and routes given one by
    // `Site::nav`, sorted by `order`.
    pub nav: Vec<NavLink>,
    // The doc at `/`, if any.
    pub home: Option<usize>,
    // The layouts its pages render with (set by `Site::load`).
    pub(crate) layouts: Layouts,
    // The site's own static files (set by `Site::load`).
    pub(crate) assets: Assets,
    // Whether pages load htmx (`Site::htmx`, set by `Site::load`).
    pub(crate) htmx: bool,
}

// Names defined in code that content can clash with or refer to.
#[derive(Default)]
pub struct Registry {
    // Paths of routes registered in code. They take precedence: content at
    // one of them is skipped with a warning.
    pub routes: Vec<&'static str>,
    // Nav entries for registered routes: (path, label, order), in the
    // site's order; no order follows content's entries. Each path must be in
    // `routes`.
    pub nav: Vec<(&'static str, &'static str, Option<i32>)>,
    // Template names a doc's `layout`/`default_layout` may select.
    pub doc_layouts: Vec<&'static str>,
    // Template names a listing's `layout`/`default_index_layout` may select.
    pub index_layouts: Vec<&'static str>,
}

impl Content {
    // The first paragraph of what an entry opens (a doc's body, a listing's
    // intro) as plain text, for summaries in listings.
    #[must_use]
    pub fn summary(&self, target: Target) -> Option<String> {
        let body = match target {
            Target::Doc(idx) => &self.docs.get(idx)?.body,
            Target::Listing(idx) => &self.listings.get(idx)?.intro,
        };
        first_paragraph(body)
    }

    /// The URL of one of the site's assets (`Site::assets`), by its path
    /// there: `/assets/<path>?v=<fingerprint>`, served cached for good. A
    /// path that isn't an asset gets no fingerprint, and 404s.
    #[must_use]
    pub fn asset_href(&self, path: &str) -> String {
        self.assets.href(path)
    }

    // The site's name: the `site` key in the root `index.md` frontmatter.
    #[must_use]
    pub fn site_name(&self) -> Option<&str> {
        self.docs
            .get(self.home?)?
            .meta
            .get("site")
            .map(String::as_str)
    }

    // The frontmatter of the doc an entry opens; None for a listing.
    #[must_use]
    pub fn doc_meta(&self, target: Target) -> Option<&BTreeMap<String, String>> {
        match target {
            Target::Doc(idx) => self.docs.get(idx).map(|d| &d.meta),
            Target::Listing(_) => None,
        }
    }
}

/// Walk a content tree into `Content`.
///
/// # Errors
/// Malformed frontmatter, bad names, route clashes, unknown layout names, a
/// path registered more than once.
pub fn load(root: &Dir, registry: Registry) -> Result<Content, String> {
    // axum panics on a duplicate route; fail here instead, before the router
    // is built. ponytail: exact strings only, so `/a/{id}` vs `/a/{x}` still
    // reaches axum's panic; parse path patterns if that ever bites.
    let mut registered = HashSet::new();
    if let Some(path) = registry.routes.iter().find(|p| !registered.insert(**p)) {
        return Err(format!("route {path} is registered more than once"));
    }
    let mut loader = Loader {
        registry,
        ..Loader::default()
    };
    loader.walk(root, "", None, &Schema::default())?;
    let mut in_nav = HashSet::new();
    // Placed entries sort among content's; the rest follow them all, in
    // the site's order (unnumbered, so nothing ties).
    let mut after = Vec::new();
    for &(path, label, order) in &loader.registry.nav {
        if !registered.contains(path) {
            return Err(format!(
                "nav entry {label}: {path} is not a registered route"
            ));
        }
        if !in_nav.insert(path) {
            return Err(format!("route {path} is given more than one nav entry"));
        }
        let link = NavLink {
            label: label.to_owned(),
            path: path.to_owned(),
            target: None,
        };
        match order {
            Some(order) => loader.nav.push((order, link)),
            None => after.push(link),
        }
    }
    let Loader {
        docs,
        listings,
        mut nav,
        ..
    } = loader;
    nav.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.path.cmp(&y.path)));
    let home = docs.iter().position(|d| d.path == "/");
    Ok(Content {
        docs,
        listings,
        nav: nav.into_iter().map(|(_, link)| link).chain(after).collect(),
        home,
        layouts: Layouts::default(),
        assets: Assets::default(),
        htmx: false,
    })
}

// A listing entry paired with its doc's frontmatter, for sorting by any key.
type Sortable = (Entry, BTreeMap<String, String>);

// One parsed Markdown file.
struct Parsed<'a> {
    // Route segment (file stem); "index" for a directory's index.md.
    name: &'a str,
    // Path within content/, for error messages.
    source: String,
    meta: BTreeMap<String, String>,
    body: String,
}

#[derive(Default)]
struct Loader {
    docs: Vec<Doc>,
    listings: Vec<Listing>,
    nav: Vec<(i32, NavLink)>,
    paths: HashSet<String>,
    registry: Registry,
}

impl Loader {
    // Walk one directory. `url` is its route prefix ("" at the root),
    // `listing` its listing index (None at the root, which has no listing),
    // and `inherited` the schema in force from its ancestors. Returns the
    // entries for that listing.
    fn walk(
        &mut self,
        dir: &Dir,
        url: &str,
        listing: Option<usize>,
        inherited: &Schema,
    ) -> Result<Vec<Entry>, String> {
        // Parse every file first: the directory's index.md carries the schema
        // its siblings are checked against, so it must be read before them.
        let mut index = None;
        let mut files = Vec::new();
        for file in dir.files() {
            let Some(name) = segment(file.path(), true)? else {
                continue;
            };
            let source = file.path().display().to_string();
            let raw = file
                .contents_utf8()
                .ok_or_else(|| format!("{source}: not valid UTF-8"))?;
            let (meta, body) = parse(raw).map_err(|e| format!("{source}: {e}"))?;
            let parsed = Parsed {
                name,
                source,
                meta,
                body,
            };
            if name == "index" {
                index = Some(parsed);
            } else {
                files.push(parsed);
            }
        }

        let schema = self.apply_index(index, dir, url, listing, inherited)?;

        let mut entries = Vec::new();
        for file in files {
            let path = format!("{url}/{}", file.name);
            if self.shadowed(&path, &file.source) {
                continue;
            }
            schema
                .check(&file.meta)
                .map_err(|e| format!("{}: {e}", file.source))?;
            if let Some(entry) = self.add_doc(path, file, listing, &schema)? {
                entries.push(entry);
            }
        }

        for sub in dir.dirs() {
            let Some(name) = segment(sub.path(), false)? else {
                continue;
            };
            let path = format!("{url}/{name}");
            let source = sub.path().display().to_string();
            // A shadowed directory is skipped whole, so nothing beneath it
            // is left without its listing.
            if self.shadowed(&path, &source) {
                continue;
            }
            self.claim(&path, &source)?;
            let idx = self.listings.len();
            self.listings.push(Listing {
                path: path.clone(),
                title: name.to_owned(),
                intro: String::new(),
                entries: Vec::new(),
                parent: listing,
                layout: None,
            });
            let sub_entries = self.walk(sub, &path, Some(idx), &schema)?;
            let l = self
                .listings
                .get_mut(idx)
                .ok_or("listing index out of range")?;
            l.entries = sub_entries;
            entries.push((
                Entry {
                    title: l.title.clone(),
                    path,
                    date: None,
                    target: Target::Listing(idx),
                },
                BTreeMap::new(),
            ));
        }

        schema.sort(&mut entries);
        Ok(entries.into_iter().map(|(entry, _)| entry).collect())
    }

    // Apply a directory's index.md (if any) and return the schema in force
    // for the directory. In a subdirectory it describes the listing (title,
    // nav, intro, layout); at the root it is the home page. Every listing
    // resolves its layout, so one without index.md still inherits
    // `default_index_layout`.
    fn apply_index(
        &mut self,
        index: Option<Parsed>,
        dir: &Dir,
        url: &str,
        listing: Option<usize>,
        inherited: &Schema,
    ) -> Result<Schema, String> {
        let Some(mut index) = index else {
            if let Some(idx) = listing {
                let source = dir.path().display().to_string();
                self.set_listing_layout(idx, None, inherited, &source)?;
            }
            return Ok(inherited.clone());
        };
        let source = index.source.clone();
        let at = |e| format!("{source}: {e}");
        let schema = Schema::take(&mut index.meta).map_err(at)?.over(inherited);
        let Some(idx) = listing else {
            // The root index.md is the home page: a doc (the root has no
            // listing), so it follows the doc layout rule.
            self.add_doc("/".to_owned(), index, None, &schema)?;
            return Ok(schema);
        };
        self.add_nav(&index.meta, url, Target::Listing(idx))
            .map_err(at)?;
        self.set_listing_layout(idx, index.meta.get("layout"), &schema, &source)?;
        let l = self
            .listings
            .get_mut(idx)
            .ok_or("listing index out of range")?;
        // Untitled index.md keeps the directory name, not "index".
        l.title = title(&index.meta, &index.body, &l.title);
        l.intro = index.body;
        Ok(schema)
    }

    fn set_listing_layout(
        &mut self,
        idx: usize,
        own: Option<&String>,
        schema: &Schema,
        source: &str,
    ) -> Result<(), String> {
        let layout = resolve_layout(
            own,
            schema.default_index_layout.as_ref(),
            &self.registry.index_layouts,
        )
        .map_err(|e| format!("{source}: {e}"))?;
        let l = self
            .listings
            .get_mut(idx)
            .ok_or("listing index out of range")?;
        l.layout = layout;
        Ok(())
    }

    // Register a doc (route, nav, the doc itself) and return its listing
    // entry, paired with its frontmatter for sorting — or None if a
    // registered route shadows it.
    fn add_doc(
        &mut self,
        path: String,
        file: Parsed,
        listing: Option<usize>,
        schema: &Schema,
    ) -> Result<Option<Sortable>, String> {
        let Parsed {
            name,
            source,
            meta,
            body,
        } = file;
        if self.shadowed(&path, &source) {
            return Ok(None);
        }
        self.claim(&path, &source)?;
        let at = |e| format!("{source}: {e}");
        let target = Target::Doc(self.docs.len());
        self.add_nav(&meta, &path, target).map_err(at)?;
        let layout = resolve_layout(
            meta.get("layout"),
            schema.default_layout.as_ref(),
            &self.registry.doc_layouts,
        )
        .map_err(at)?;
        let title = title(&meta, &body, name);
        let entry = Entry {
            title: title.clone(),
            path: path.clone(),
            date: meta.get("date").cloned(),
            target,
        };
        self.docs.push(Doc {
            path,
            title,
            meta: meta.clone(),
            body,
            parent: listing,
            layout,
        });
        Ok(Some((entry, meta)))
    }

    // True if a route registered in code owns `path`. Registered routes win
    // so a content mistake can't stop the site booting; the content is left
    // out of routes, nav, and listings, and a warning names it.
    fn shadowed(&self, path: &str, source: &str) -> bool {
        let hit = self.registry.routes.contains(&path);
        if hit {
            tracing::warn!("{source}: skipped, {path} is a registered route");
        }
        hit
    }

    // Reserve a route, failing if two files claim it (e.g. `blog.md` beside `blog/`).
    fn claim(&mut self, path: &str, source: &str) -> Result<(), String> {
        if self.paths.insert(path.to_owned()) {
            Ok(())
        } else {
            Err(format!("{source}: route {path} is already taken"))
        }
    }

    fn add_nav(
        &mut self,
        meta: &BTreeMap<String, String>,
        path: &str,
        target: Target,
    ) -> Result<(), String> {
        let Some(label) = meta.get("nav") else {
            return Ok(());
        };
        let order = meta
            .get("order")
            .map(|o| o.parse().map_err(|_| format!("order not an integer: {o}")))
            .transpose()?
            .unwrap_or(0);
        self.nav.push((
            order,
            NavLink {
                label: label.clone(),
                path: path.to_owned(),
                target: Some(target),
            },
        ));
        Ok(())
    }
}

// Frontmatter keys every doc may use, strict schema or not.
const BUILT_IN_KEYS: [&str; 5] = ["title", "nav", "order", "date", "layout"];
// Keys that configure a directory's schema; only valid in its index.md.
const SCHEMA_KEYS: [&str; 5] = [
    "required",
    "sort",
    "strict",
    "default_layout",
    "default_index_layout",
];

// A directory's schema, set in its index.md. Each key is None when unset, so
// it inherits from the nearest ancestor that sets it (see `over`); an explicit
// empty `required:`/`sort:` or `strict: false` clears an inherited rule. Set in
// the root index.md, a key applies site-wide.
#[derive(Clone, Default)]
struct Schema {
    // Frontmatter keys every doc must have.
    required: Option<Vec<String>>,
    // Key to sort the listing by, `-`-prefixed for descending; empty = filename.
    sort: Option<String>,
    // Reject keys outside `required` and the built-ins (catches typos).
    strict: Option<bool>,
    // Template for docs beneath; empty = the built-in doc template.
    default_layout: Option<String>,
    // Template for listings beneath; empty = the built-in listing template.
    default_index_layout: Option<String>,
}

impl Schema {
    // Remove the schema keys from an index.md's frontmatter, so they aren't
    // exposed in `meta`.
    fn take(meta: &mut BTreeMap<String, String>) -> Result<Self, String> {
        let strict = meta
            .remove("strict")
            .map(|v| match v.as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(format!("strict must be true or false: {v}")),
            })
            .transpose()?;
        Ok(Self {
            required: meta.remove("required").map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .map(str::to_owned)
                    .collect()
            }),
            sort: meta.remove("sort"),
            strict,
            default_layout: meta.remove("default_layout"),
            default_index_layout: meta.remove("default_index_layout"),
        })
    }

    // This schema, with any unset key taken from `parent`.
    fn over(self, parent: &Self) -> Self {
        Self {
            required: self.required.or_else(|| parent.required.clone()),
            sort: self.sort.or_else(|| parent.sort.clone()),
            strict: self.strict.or(parent.strict),
            default_layout: self
                .default_layout
                .or_else(|| parent.default_layout.clone()),
            default_index_layout: self
                .default_index_layout
                .or_else(|| parent.default_index_layout.clone()),
        }
    }

    // Check a doc's frontmatter against the schema.
    fn check(&self, meta: &BTreeMap<String, String>) -> Result<(), String> {
        if let Some(key) = meta.keys().find(|k| SCHEMA_KEYS.contains(&k.as_str())) {
            return Err(format!("`{key}` is only valid in a directory's index.md"));
        }
        let required = self.required.as_deref().unwrap_or_default();
        if let Some(key) = required.iter().find(|k| !meta.contains_key(*k)) {
            return Err(format!("missing required frontmatter key: {key}"));
        }
        if self.strict == Some(true)
            && let Some(key) = meta
                .keys()
                .find(|k| !BUILT_IN_KEYS.contains(&k.as_str()) && !required.contains(k))
        {
            return Err(format!("unknown frontmatter key (strict schema): {key}"));
        }
        Ok(())
    }

    // Sort listing entries by the schema's `sort` key: entries missing the key
    // last, ties by path. Unset anywhere → newest-first when every entry is
    // dated, else by filename (paths share the directory prefix).
    fn sort(&self, entries: &mut [Sortable]) {
        let spec = self.sort.as_deref().unwrap_or_else(|| {
            if entries.iter().all(|(e, _)| e.date.is_some()) {
                "-date"
            } else {
                ""
            }
        });
        let (key, descending) = spec.strip_prefix('-').map_or((spec, false), |k| (k, true));
        entries.sort_by(|(a, am), (b, bm)| {
            // `title` sorts on the resolved title (heading/filename fallback,
            // and subdirectory titles), not just frontmatter.
            let value = |e: &'_ Entry, m: &'_ BTreeMap<String, String>| {
                if key == "title" {
                    Some(e.title.clone())
                } else {
                    m.get(key).cloned()
                }
            };
            let by_key = match (value(a, am), value(b, bm)) {
                (Some(x), Some(y)) => {
                    let o = compare_values(&x, &y);
                    if descending { o.reverse() } else { o }
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            by_key.then_with(|| a.path.cmp(&b.path))
        });
    }
}

// Numbers compare numerically (so 10 sorts after 9) and before any text;
// text compares as a string, which is also correct for ISO-8601 dates. Must be
// a total order: `sort_by` may panic on an inconsistent comparison, and mixing
// numeric and string comparison without ranking one first isn't transitive.
fn compare_values(a: &str, b: &str) -> Ordering {
    match (a.parse::<i64>(), b.parse::<i64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => a.cmp(b),
    }
}

// A page's template: its own `layout`, else the inherited default; empty
// means the built-in template (None). A name not in `known` — unknown, or a
// template of the other kind — is an error.
fn resolve_layout(
    own: Option<&String>,
    default: Option<&String>,
    known: &[&str],
) -> Result<Option<String>, String> {
    match own.or(default).filter(|name| !name.is_empty()) {
        Some(name) if !known.contains(&name.as_str()) => Err(format!("unknown layout: {name}")),
        name => Ok(name.cloned()),
    }
}

// The route segment for a file (its stem) or directory (its name), or None if
// it isn't content: non-Markdown files, and `_`/`.`-prefixed entries.
fn segment(path: &Path, is_file: bool) -> Result<Option<&str>, String> {
    if is_file && path.extension().and_then(|e| e.to_str()) != Some("md") {
        return Ok(None);
    }
    let name = if is_file {
        path.file_stem()
    } else {
        path.file_name()
    }
    .and_then(|s| s.to_str())
    .ok_or_else(|| format!("{}: name is not valid UTF-8", path.display()))?;
    if name.starts_with(['_', '.']) {
        return Ok(None);
    }
    if !is_valid_slug(name) {
        return Err(format!(
            "{}: '{name}' must be lowercase [a-z0-9-]",
            path.display()
        ));
    }
    Ok(Some(name))
}

// A slug must be URL- and route-safe: non-empty, lowercase ascii letters,
// digits, and hyphens only. Guards against axum route-pattern panics and
// percent-encoding mismatches from odd filenames.
fn is_valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// `title` frontmatter, else the body's first H1 heading, else `fallback`.
// The heading is found by the Markdown parser, so a `# comment` in a code
// fence isn't mistaken for it.
fn title(meta: &BTreeMap<String, String>, body: &str, fallback: &str) -> String {
    meta.get("title")
        .cloned()
        .or_else(|| first_h1(body))
        .unwrap_or_else(|| fallback.to_owned())
}

fn first_h1(body: &str) -> Option<String> {
    let mut events = Parser::new(body);
    events.find(|e| {
        matches!(
            e,
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            })
        )
    })?;
    let text: String = events
        .take_while(|e| !matches!(e, Event::End(TagEnd::Heading(_))))
        .filter_map(|e| match e {
            Event::Text(t) | Event::Code(t) => Some(t.into_string()),
            _ => None,
        })
        .collect();
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}

// The first paragraph after any leading H1, as plain text (markup dropped,
// line breaks as spaces); None if there's no paragraph.
fn first_paragraph(body: &str) -> Option<String> {
    let body = strip_leading_h1(body);
    // The pages' parser, so a task list's box is a marker (dropped below),
    // not a literal "[ ]" in the summary.
    let mut events = crate::markdown::parser(&body);
    events.find(|e| matches!(e, Event::Start(Tag::Paragraph)))?;
    let text: String = events
        .take_while(|e| !matches!(e, Event::End(TagEnd::Paragraph)))
        .filter_map(|e| match e {
            Event::Text(t) | Event::Code(t) => Some(t.into_string()),
            Event::SoftBreak | Event::HardBreak => Some(" ".to_owned()),
            _ => None,
        })
        .collect();
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}

// The body without its leading H1, for templates that render the title
// themselves (so it isn't repeated). Unchanged if the body doesn't open with
// an H1. The range of a heading's Start event spans just the heading, so only
// it is cut: text before it that emits no events (link reference definitions)
// is kept, or links using those definitions would break.
#[must_use]
pub fn strip_leading_h1(body: &str) -> String {
    match Parser::new(body).into_offset_iter().next() {
        Some((
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }),
            range,
        )) => {
            let before = body.get(..range.start).unwrap_or_default();
            let after = body.get(range.end..).unwrap_or_default();
            format!("{before}{after}")
        }
        _ => body.to_owned(),
    }
}

// Split optional `---` frontmatter (flat `key: value` lines) from the
// Markdown body. No opening delimiter → no frontmatter, all body. CRLF is
// normalized; the closing `---` may be the last line, with no newline after.
// ponytail: flat key/value only; switch to a YAML parser when lists/nesting
// (e.g. tags) are needed.
fn parse(raw: &str) -> Result<(BTreeMap<String, String>, String), String> {
    let raw = raw.replace("\r\n", "\n");
    let mut meta = BTreeMap::new();
    let Some(after) = raw.strip_prefix("---\n") else {
        return Ok((meta, raw));
    };
    let mut lines = after.split_inclusive('\n');
    for line in lines.by_ref() {
        let line = line.trim();
        if line == "---" {
            return Ok((meta, lines.collect()));
        }
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| format!("frontmatter line is not `key: value`: {line}"))?;
        meta.insert(key.trim().to_owned(), value.trim().to_owned());
    }
    Err("missing closing frontmatter delimiter (---)".to_owned())
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::{
        Registry, Schema, Target, compare_values, first_paragraph, is_valid_slug, load, parse,
        strip_leading_h1,
    };
    use include_dir::{Dir, DirEntry, File};
    use std::collections::BTreeMap;

    #[test]
    fn slug_validation_accepts_safe_rejects_unsafe() {
        assert!(is_valid_slug("on-simplicity"));
        assert!(is_valid_slug("post-42"));
        assert!(!is_valid_slug(""), "empty rejected");
        assert!(!is_valid_slug("Caps"), "uppercase rejected");
        assert!(!is_valid_slug("has space"), "space rejected");
        assert!(!is_valid_slug("route{param}"), "axum metachars rejected");
    }

    #[test]
    fn parses_frontmatter_and_body() -> Result<(), String> {
        let (meta, body) = parse("---\ntitle: Hello\ndate: 2025-01-02\nx: y\n---\n# Hi\n")?;
        assert_eq!(meta.get("title").map(String::as_str), Some("Hello"));
        assert_eq!(
            meta.get("x").map(String::as_str),
            Some("y"),
            "unknown keys kept"
        );
        assert_eq!(body, "# Hi\n");
        Ok(())
    }

    #[test]
    fn frontmatter_is_optional() -> Result<(), String> {
        let (meta, body) = parse("# Inkpot\n\nHello.\n")?;
        assert!(meta.is_empty());
        assert_eq!(body, "# Inkpot\n\nHello.\n");
        assert!(parse("---\ntitle: X\n").is_err(), "unclosed frontmatter");
        Ok(())
    }

    #[test]
    fn frontmatter_edge_cases() -> Result<(), String> {
        let (meta, body) = parse("---\ntitle: Blog\n---")?;
        assert_eq!(
            meta.get("title").map(String::as_str),
            Some("Blog"),
            "no final newline"
        );
        assert_eq!(body, "");
        let (meta, body) = parse("---\n---\nBody\n")?;
        assert!(meta.is_empty(), "empty frontmatter");
        assert_eq!(body, "Body\n");
        let (meta, body) = parse("---\r\ntitle: Win\r\n---\r\nBody\r\n")?;
        assert_eq!(meta.get("title").map(String::as_str), Some("Win"), "CRLF");
        assert_eq!(body, "Body\n");
        Ok(())
    }

    #[test]
    fn title_ignores_code_fences() {
        let meta = std::collections::BTreeMap::new();
        let body = "```sh\n# install deps\n```\n\n# Real *Title*\n";
        assert_eq!(super::title(&meta, body, "file"), "Real Title");
        assert_eq!(super::title(&meta, "No heading.", "file"), "file");
    }

    static TREE: Dir = Dir::new(
        "",
        &[
            DirEntry::File(File::new(
                "index.md",
                b"---\ntitle: Home\nnav: Home\n---\nHi\n",
            )),
            DirEntry::File(File::new("about.md", b"# About me\n")),
            DirEntry::File(File::new("_draft.md", b"ignored")),
            DirEntry::File(File::new("notes.txt", b"ignored")),
            DirEntry::Dir(Dir::new(
                "blog",
                &[
                    DirEntry::File(File::new(
                        "blog/index.md",
                        b"---\ntitle: Blog\nnav: Blog\norder: 2\n---\n",
                    )),
                    DirEntry::File(File::new("blog/old.md", b"---\ndate: 2024-01-01\n---\n")),
                    DirEntry::File(File::new("blog/new.md", b"---\ndate: 2025-01-01\n---\n")),
                ],
            )),
            DirEntry::Dir(Dir::new(
                "code",
                &[
                    // Untitled, and no final newline after the closing ---.
                    DirEntry::File(File::new("code/index.md", b"---\norder: 9\n---")),
                    DirEntry::File(File::new("code/zeta.md", b"z")),
                    DirEntry::File(File::new("code/inkpot.md", b"# Inkpot\n")),
                ],
            )),
        ],
    );

    #[test]
    fn routes_and_listings_derive_from_the_tree() -> Result<(), String> {
        let c = load(&TREE, Registry::default())?;
        let mut paths: Vec<&str> = c.docs.iter().map(|d| d.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                "/",
                "/about",
                "/blog/new",
                "/blog/old",
                "/code/inkpot",
                "/code/zeta"
            ],
            "drafts, non-Markdown, and listing index.md files are not docs"
        );
        assert_eq!(
            c.home.and_then(|i| c.docs.get(i)).map(|d| d.title.as_str()),
            Some("Home")
        );

        let blog = c
            .listings
            .iter()
            .find(|l| l.path == "/blog")
            .ok_or("no /blog")?;
        assert_eq!(blog.title, "Blog", "listing titled by its index.md");
        let order: Vec<&str> = blog.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            order,
            ["/blog/new", "/blog/old"],
            "dated entries newest-first"
        );

        let code = c
            .listings
            .iter()
            .find(|l| l.path == "/code")
            .ok_or("no /code")?;
        assert_eq!(
            code.title, "code",
            "untitled index.md: titled by directory name"
        );
        let titles: Vec<&str> = code.entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Inkpot", "zeta"],
            "undated by filename; heading/filename titles"
        );

        let nav: Vec<(&str, &str)> = c
            .nav
            .iter()
            .map(|n| (n.label.as_str(), n.path.as_str()))
            .collect();
        assert_eq!(
            nav,
            [("Home", "/"), ("Blog", "/blog")],
            "nav sorted by order"
        );
        assert!(matches!(
            c.nav.get(1).and_then(|n| n.target),
            Some(Target::Listing(_))
        ));
        Ok(())
    }

    fn meta(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn schema_checks_required_strict_and_reserved_keys() -> Result<(), String> {
        let schema = Schema::take(&mut meta(&[
            ("required", "title, date"),
            ("strict", "true"),
        ]))?;
        assert!(
            schema
                .check(&meta(&[("title", "T"), ("date", "D"), ("nav", "N")]))
                .is_ok()
        );
        assert!(
            schema.check(&meta(&[("title", "T")])).is_err(),
            "missing date"
        );
        assert!(
            schema
                .check(&meta(&[("title", "T"), ("date", "D"), ("dtae", "x")]))
                .is_err(),
            "strict rejects typos"
        );
        assert!(
            Schema::default().check(&meta(&[("sort", "x")])).is_err(),
            "schema keys only in index.md"
        );
        assert!(Schema::take(&mut meta(&[("strict", "yes")])).is_err());
        Ok(())
    }

    #[test]
    fn schema_inherits_per_key_and_clears_explicitly() -> Result<(), String> {
        let parent = Schema::take(&mut meta(&[("required", "date"), ("strict", "true")]))?;
        let child = Schema::take(&mut meta(&[("sort", "title")]))?.over(&parent);
        assert_eq!(child.required, Some(vec!["date".to_owned()]), "inherited");
        assert_eq!(child.sort.as_deref(), Some("title"), "overridden");
        let cleared =
            Schema::take(&mut meta(&[("required", ""), ("strict", "false")]))?.over(&parent);
        assert!(
            cleared.check(&meta(&[("anything", "x")])).is_ok(),
            "rules cleared"
        );
        Ok(())
    }

    #[test]
    fn numbers_compare_numerically() {
        assert!(compare_values("9", "10").is_lt());
        assert!(compare_values("2025-01-02", "2025-01-10").is_lt());
        // Mixed values stay transitive: 2 < 10 < 1a (numbers before text).
        assert!(compare_values("10", "1a").is_lt());
        assert!(compare_values("2", "1a").is_lt());
    }

    #[test]
    fn date_is_built_in_under_strict() -> Result<(), String> {
        let schema = Schema::take(&mut meta(&[("strict", "true")]))?;
        assert!(
            schema
                .check(&meta(&[("title", "T"), ("date", "D")]))
                .is_ok()
        );
        Ok(())
    }

    static SCHEMA_TREE: Dir = Dir::new(
        "",
        &[DirEntry::Dir(Dir::new(
            "blog",
            &[
                DirEntry::File(File::new(
                    "blog/index.md",
                    b"---\nrequired: title, date\nsort: -date\nstrict: true\n---\n",
                )),
                DirEntry::File(File::new(
                    "blog/a.md",
                    b"---\ntitle: A\ndate: 2024-01-01\n---\n",
                )),
                DirEntry::File(File::new(
                    "blog/b.md",
                    b"---\ntitle: B\ndate: 2025-01-01\n---\n",
                )),
                DirEntry::Dir(Dir::new(
                    "blog/2026",
                    &[
                        DirEntry::File(File::new("blog/2026/index.md", b"---\nsort: title\n---\n")),
                        DirEntry::File(File::new(
                            "blog/2026/y.md",
                            b"---\ntitle: Zed\ndate: 2026-02-01\n---\n",
                        )),
                        DirEntry::File(File::new(
                            "blog/2026/z.md",
                            b"---\ntitle: Alpha\ndate: 2026-01-01\n---\n",
                        )),
                    ],
                )),
                DirEntry::Dir(Dir::new(
                    "blog/drafts",
                    &[
                        DirEntry::File(File::new(
                            "blog/drafts/index.md",
                            b"---\nrequired:\nstrict: false\nsort: title\n---\n",
                        )),
                        DirEntry::File(File::new(
                            "blog/drafts/idea.md",
                            b"---\nmood: vague\n---\n",
                        )),
                        // Titled only by its heading; sorts by it, not as missing.
                        DirEntry::File(File::new("blog/drafts/zz.md", b"# Aardvark\n")),
                    ],
                )),
            ],
        ))],
    );

    #[test]
    fn schema_applies_through_the_tree() -> Result<(), String> {
        let c = load(&SCHEMA_TREE, Registry::default())?;
        let entries = |path: &str| -> Result<Vec<String>, String> {
            let l = c
                .listings
                .iter()
                .find(|l| l.path == path)
                .ok_or_else(|| path.to_owned())?;
            Ok(l.entries.iter().map(|e| e.path.clone()).collect())
        };
        assert_eq!(
            entries("/blog")?,
            ["/blog/b", "/blog/a", "/blog/2026", "/blog/drafts"],
            "-date; undated subdirectories last"
        );
        assert_eq!(
            entries("/blog/2026")?,
            ["/blog/2026/z", "/blog/2026/y"],
            "sort overridden to title (Alpha, Zed)"
        );
        // drafts/idea.md has no title/date and an unknown key: loads only
        // because drafts/index.md clears the inherited rules.
        assert_eq!(
            entries("/blog/drafts")?,
            ["/blog/drafts/zz", "/blog/drafts/idea"],
            "sort: title uses resolved titles (Aardvark, idea)"
        );
        Ok(())
    }

    #[test]
    fn root_index_schema_applies_site_wide() {
        static MISSING: Dir = Dir::new(
            "",
            &[
                DirEntry::File(File::new("index.md", b"---\nrequired: date\n---\n")),
                DirEntry::Dir(Dir::new(
                    "notes",
                    &[DirEntry::File(File::new("notes/x.md", b"undated"))],
                )),
            ],
        );
        let err = load(&MISSING, Registry::default())
            .err()
            .unwrap_or_default();
        assert!(
            err.contains("notes/x.md") && err.contains("date"),
            "site-wide rule: {err}"
        );
    }

    #[test]
    fn registered_routes_shadow_content() -> Result<(), String> {
        static SHADOW: Dir = Dir::new(
            "",
            &[
                DirEntry::File(File::new("count.md", b"---\nnav: Count\n---\n")),
                DirEntry::File(File::new("about.md", b"---\nnav: About\n---\n")),
                DirEntry::Dir(Dir::new(
                    "echo",
                    &[
                        DirEntry::File(File::new("echo/index.md", b"---\nnav: Echo\n---\n")),
                        DirEntry::File(File::new("echo/inner.md", b"x")),
                    ],
                )),
                DirEntry::Dir(Dir::new(
                    "notes",
                    &[DirEntry::File(File::new("notes/count.md", b"x"))],
                )),
            ],
        );
        let c = load(
            &SHADOW,
            Registry {
                routes: vec!["/count", "/echo"],
                ..Registry::default()
            },
        )?;
        let docs: Vec<&str> = c.docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            docs,
            ["/about", "/notes/count"],
            "shadowed doc and directory skipped; only exact paths shadow"
        );
        assert!(c.listings.iter().all(|l| l.path != "/echo"));
        let nav: Vec<&str> = c.nav.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(nav, ["About"], "shadowed content not in nav");
        Ok(())
    }

    fn layouts() -> Registry {
        Registry {
            doc_layouts: vec!["home", "page", "post"],
            index_layouts: vec!["list"],
            ..Registry::default()
        }
    }

    static LAYOUT_TREE: Dir = Dir::new(
        "",
        &[
            DirEntry::File(File::new(
                "index.md",
                b"---\nlayout: home\ndefault_layout: page\ndefault_index_layout: list\n---\n",
            )),
            DirEntry::File(File::new("about.md", b"x")),
            DirEntry::Dir(Dir::new(
                "blog",
                &[
                    DirEntry::File(File::new(
                        "blog/index.md",
                        b"---\ndefault_layout: post\n---\n",
                    )),
                    DirEntry::File(File::new("blog/a.md", b"x")),
                    DirEntry::File(File::new("blog/b.md", b"---\nlayout:\n---\n")),
                    DirEntry::File(File::new("blog/c.md", b"---\nlayout: page\n---\n")),
                ],
            )),
            DirEntry::Dir(Dir::new(
                "notes",
                &[DirEntry::File(File::new("notes/n.md", b"x"))],
            )),
        ],
    );

    #[test]
    fn layouts_resolve_own_then_nearest_default() -> Result<(), String> {
        let c = load(&LAYOUT_TREE, layouts())?;
        let doc = |path: &str| {
            c.docs
                .iter()
                .find(|d| d.path == path)
                .and_then(|d| d.layout.clone())
        };
        let listing = |path: &str| {
            c.listings
                .iter()
                .find(|l| l.path == path)
                .and_then(|l| l.layout.clone())
        };
        assert_eq!(
            doc("/").as_deref(),
            Some("home"),
            "home's own layout, for it only"
        );
        assert_eq!(
            doc("/about").as_deref(),
            Some("page"),
            "root default_layout"
        );
        assert_eq!(
            doc("/blog/a").as_deref(),
            Some("post"),
            "nearest default_layout"
        );
        assert_eq!(doc("/blog/b"), None, "empty layout: built-in");
        assert_eq!(doc("/blog/c").as_deref(), Some("page"), "own layout wins");
        assert_eq!(
            doc("/notes/n").as_deref(),
            Some("page"),
            "inherited from root"
        );
        assert_eq!(
            listing("/blog").as_deref(),
            Some("list"),
            "default_index_layout"
        );
        assert_eq!(
            listing("/notes").as_deref(),
            Some("list"),
            "even without index.md"
        );
        Ok(())
    }

    #[test]
    fn unknown_or_wrong_kind_layout_fails() {
        static UNKNOWN: Dir = Dir::new(
            "",
            &[DirEntry::File(File::new(
                "a.md",
                b"---\nlayout: nope\n---\n",
            ))],
        );
        static WRONG_KIND: Dir = Dir::new(
            "",
            &[DirEntry::Dir(Dir::new(
                "blog",
                &[DirEntry::File(File::new(
                    "blog/index.md",
                    b"---\nlayout: post\n---\n",
                ))],
            ))],
        );
        static MISPLACED: Dir = Dir::new(
            "",
            &[DirEntry::File(File::new(
                "a.md",
                b"---\ndefault_layout: post\n---\n",
            ))],
        );
        assert!(load(&UNKNOWN, layouts()).is_err(), "unknown name");
        assert!(
            load(&WRONG_KIND, layouts()).is_err(),
            "doc template on a listing"
        );
        assert!(
            load(&MISPLACED, layouts()).is_err(),
            "default_* only in index.md"
        );
    }

    #[test]
    fn strips_only_a_leading_h1() {
        assert_eq!(strip_leading_h1("# Title\n\nBody.\n").trim(), "Body.");
        assert_eq!(
            strip_leading_h1("Intro.\n\n# Later\n"),
            "Intro.\n\n# Later\n"
        );
        assert_eq!(strip_leading_h1("## Sub\n"), "## Sub\n");
        // Link reference definitions above the H1 emit no events; keep them.
        let kept = strip_leading_h1("[src]: https://x.com\n\n# Title\n\nSee [src].\n");
        assert!(!kept.contains("# Title"), "{kept}");
        assert!(kept.contains("[src]: https://x.com"), "{kept}");
    }

    #[test]
    fn first_paragraph_skips_the_title_and_drops_markup() {
        assert_eq!(
            first_paragraph("# Tonic\n\nA git *worktree*\ncompanion: `git`.\n\nMore.\n").as_deref(),
            Some("A git worktree companion: git.")
        );
        assert_eq!(first_paragraph("# Only a title\n"), None);
        // A loose task list's first item is a paragraph; its box isn't text.
        assert_eq!(
            first_paragraph("- [ ] Paint the ceiling\n\n- [x] Milk\n").as_deref(),
            Some("Paint the ceiling")
        );
    }

    #[test]
    fn route_clash_fails() {
        static CLASH: Dir = Dir::new(
            "",
            &[
                DirEntry::File(File::new("blog.md", b"x")),
                DirEntry::Dir(Dir::new("blog", &[])),
            ],
        );
        assert!(load(&CLASH, Registry::default()).is_err());
    }

    #[test]
    // A placed entry (`nav_at`) interleaves with content's; the rest follow
    // content's in the site's order (Todos before Calendar, not by path).
    fn route_nav_interleaves_with_content_nav() -> Result<(), String> {
        static HIGH: Dir = Dir::new(
            "",
            &[DirEntry::File(File::new(
                "index.md",
                b"---\nnav: Home\norder: 2147483646\n---\n",
            ))],
        );
        static TREE: Dir = Dir::new(
            "",
            &[
                DirEntry::File(File::new("index.md", b"---\nnav: Home\norder: 1\n---\n")),
                DirEntry::File(File::new("about.md", b"---\nnav: About\norder: 3\n---\n")),
            ],
        );
        let c = load(
            &TREE,
            Registry {
                routes: vec!["/book", "/todos", "/calendar"],
                nav: vec![
                    ("/todos", "Todos", None),
                    ("/book", "Book", Some(2)),
                    ("/calendar", "Calendar", None),
                ],
                ..Registry::default()
            },
        )?;
        let nav: Vec<(&str, &str, bool)> = c
            .nav
            .iter()
            .map(|n| (n.label.as_str(), n.path.as_str(), n.target.is_some()))
            .collect();
        assert_eq!(
            nav,
            [
                ("Home", "/", true),
                ("Book", "/book", false),
                ("About", "/about", true),
                ("Todos", "/todos", false),
                ("Calendar", "/calendar", false)
            ]
        );
        // A placed entry past content's highest still comes before every
        // unplaced one, whatever their paths; content near the top of the
        // range changes nothing.
        let c = load(
            &HIGH,
            Registry {
                routes: vec!["/z", "/y", "/a"],
                nav: vec![
                    ("/z", "Zed", None),
                    ("/y", "Yak", None),
                    ("/a", "Alpha", Some(i32::MAX)),
                ],
                ..Registry::default()
            },
        )?;
        let labels: Vec<&str> = c.nav.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, ["Home", "Alpha", "Zed", "Yak"]);

        let unregistered = Registry {
            nav: vec![("/nope", "Nope", None)],
            ..Registry::default()
        };
        assert_eq!(
            load(&TREE, unregistered).err().as_deref(),
            Some("nav entry Nope: /nope is not a registered route")
        );

        let twice = Registry {
            routes: vec!["/book"],
            nav: vec![("/book", "Book", Some(2)), ("/book", "Again", None)],
            ..Registry::default()
        };
        assert_eq!(
            load(&TREE, twice).err().as_deref(),
            Some("route /book is given more than one nav entry")
        );
        Ok(())
    }

    #[test]
    fn duplicate_registered_route_fails() {
        let registry = Registry {
            routes: vec!["/style.css", "/count", "/style.css"],
            ..Registry::default()
        };
        let err = load(&Dir::new("", &[]), registry).err();
        assert_eq!(
            err.as_deref(),
            Some("route /style.css is registered more than once")
        );
    }

    #[test]
    fn bad_name_fails() {
        static BAD: Dir = Dir::new("", &[DirEntry::File(File::new("Bad Name.md", b"x"))]);
        assert!(load(&BAD, Registry::default()).is_err());
    }
}
