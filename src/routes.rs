use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::{FromRequestParts, Path, RawQuery, Request},
    http::{HeaderMap, StatusCode, request::Parts},
    middleware::{Next, from_fn, map_response},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};

use axum::middleware::from_fn_with_state;
use tower_http::compression::CompressionLayer;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::Level;

use maud::Markup;

use crate::Site;
use crate::assets;
use crate::client_ip::{self, ClientIp};
use crate::content::{Content, Registry};
use crate::cross_origin;
use crate::frame::FrameSource;
use crate::htmx;
use crate::layouts::Layouts;
use crate::rate_limit;
use crate::view::{self, Frame};

/// The site's loaded content, as an extractor for route handlers.
///
/// Take `content: SiteContent` to render with `page()`: it carries the
/// content (for the nav and title; it dereferences to `Content`) and this
/// request's part of the nav from `Site::frame`, if any. The router's state
/// stays the site's own (`State<S>`), so axum's `FromRef` substates work as
/// usual.
#[derive(Clone)]
pub struct SiteContent {
    content: Arc<Content>,
    frame: Option<Markup>,
}

impl SiteContent {
    /// Content with no frame: for calling a handler directly in a test.
    #[must_use]
    pub const fn new(content: Arc<Content>) -> Self {
        Self {
            content,
            frame: None,
        }
    }

    pub(crate) const fn frame(&self) -> Option<&Markup> {
        self.frame.as_ref()
    }
}

impl std::ops::Deref for SiteContent {
    type Target = Content;

    fn deref(&self) -> &Content {
        &self.content
    }
}

// What the router puts on every request for `SiteContent`: the content, and
// the site's frame hook (state bound) if it has one.
#[derive(Clone)]
struct ContentSource {
    content: Arc<Content>,
    frame: Option<FrameSource>,
}

impl<S: Send + Sync> FromRequestParts<S> for SiteContent {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        let Some(source) = parts.extensions.get::<ContentSource>().cloned() else {
            tracing::warn!("no site content: build the router with Site::router or Site::serve");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        };
        let frame = match &source.frame {
            Some(hook) => {
                let path = parts.uri.path().to_owned();
                hook.run(parts.extensions.clone(), path).await
            }
            None => None,
        }
        // Empty markup is no frame, so it leaves no stray separator.
        .filter(|markup| !markup.0.is_empty());
        Ok(Self {
            content: source.content,
            frame,
        })
    }
}

// A tower layer a site applies to the whole app, type-erased so `Site` can
// hold a list of differently typed layers.
pub type Wrap = Box<dyn Fn(Router) -> Router + Send + Sync>;

const STYLESHEET: &str = "/style.css";
const ASSETS: &str = "/assets/{*path}";

// Everything content is loaded against: paths owned by registered routes
// (which win — content at one of them is skipped with a warning) and the
// layout names content may select. `routes` is the single source for both
// this and `app`, so content can never claim a path the router also registers.
pub fn registry(
    routes: &[&'static str],
    nav: &[(&'static str, &'static str, Option<i32>)],
    layouts: &Layouts,
) -> Registry {
    Registry {
        routes: std::iter::once(STYLESHEET)
            .chain(routes.iter().copied())
            .collect(),
        nav: nav.to_vec(),
        doc_layouts: layouts.doc_names(),
        index_layouts: layouts.index_names(),
    }
}

// Build the router: one route per discovered doc and per directory listing
// (all pre-rendered at startup), the stylesheet, the site's registered
// routes, and a 404 fallback. Adding content needs no edit here — routes
// derive from the content/ tree.
// Site layers wrap every route and the fallback, and the content extension
// (for `SiteContent`) wraps them, so a site's own middleware can render
// pages too; `www_redirect` sits outside that so a redirect skips them, request logging outside that so every
// response (redirects included) is logged at info, and client-IP resolution
// outermost, so the log and every layer can read `ClientIp`. The site-wide
// rate limit sits just inside the log, so refused requests are logged too, and
// before any redirect or site layer does work for them. A route given its own
// limit (`Site::rate_limit`) carries it on its `MethodRouter`, innermost.
pub fn app<S: Clone + Send + Sync + 'static>(site: &Site<S>, content: &Arc<Content>) -> Router {
    let state = site.state.clone();
    let source = ContentSource {
        content: Arc::clone(content),
        frame: site
            .frame
            .clone()
            .map(|hook| FrameSource::new(hook, state.clone())),
    };
    let mut router: Router<S> = Router::new();
    for doc in &content.docs {
        let html = view::doc_page(doc, content, Frame::Marker);
        router = router.route(&doc.path, get(serve_html(html)));
    }
    for listing in &content.listings {
        let html = view::listing_page(listing, content, Frame::Marker);
        router = router.route(&listing.path, get(serve_html(html)));
    }

    router = router.route(STYLESHEET, get(assets::stylesheet));
    if site.htmx {
        router = router.route(htmx::PATH, get(htmx::script));
    }
    if site.assets.is_some() {
        let content = Arc::clone(content);
        let serve = move |Path(path): Path<String>, RawQuery(query): RawQuery| {
            std::future::ready(content.assets.serve(&path, query.as_deref()))
        };
        router = router.route(ASSETS, get(serve));
    }
    for (path, route) in &site.routes {
        let mut method_router = route.clone();
        let limiter = site
            .route_limits
            .iter()
            .find(|(limited, _)| limited == path)
            .and_then(|(_, limiter)| limiter.clone());
        if let Some(limiter) = limiter {
            method_router =
                method_router.layer(from_fn_with_state(limiter, rate_limit::limit_unsafe));
        }
        // Outside the route's limit: a forged post arrives from the victim's
        // address, and mustn't spend their quota (a login's, say).
        if !site.cross_origin_allowed.contains(path) {
            method_router = method_router.layer(from_fn(cross_origin::protect));
        }
        router = router.route(path, method_router);
    }

    let not_found = serve_html(view::not_found(content, Frame::Marker));
    // The site's routes share its own state (`State<S>`).
    let router = router
        .fallback(move |headers: HeaderMap, content: SiteContent| {
            let page = not_found(content);
            async move {
                let res = (StatusCode::NOT_FOUND, page.await).into_response();
                htmx::whole_page(&headers, res)
            }
        })
        .with_state(state);
    // The content rides along as an extension, for the `SiteContent`
    // extractor: outside the site's layers, so their middleware gets it too.
    let router = site.layers.iter().fold(router, |router, wrap| wrap(router));
    // Outside the site's layers, so their responses (a sign-in redirect) vary too.
    let router = if site.htmx {
        router.layer(map_response(htmx::vary))
    } else {
        router
    };
    let router = router.layer(Extension(source)).layer(from_fn(www_redirect));
    let router = match site.rate_limiter.clone() {
        Some(limiter) => router.layer(from_fn_with_state(limiter, rate_limit::limit)),
        None => router,
    };
    // Gzip for a client that accepts it (`Accept-Encoding`, with `Vary`
    // said), every response but a tiny one, an image or a stream: a list
    // page's repeated markup shrinks about tenfold. Outside the site's
    // layers, so theirs are compressed too; inside the request log.
    router
        .layer(CompressionLayer::new())
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(request_span)
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .layer(from_fn_with_state(
            site.trusted_proxy_header.clone(),
            client_ip::resolve,
        ))
}

// The request log's span: method, URI and version as before, plus the client.
fn request_span(req: &Request) -> tracing::Span {
    let client = req.extensions().get::<ClientIp>().map(|ClientIp(ip)| *ip);
    tracing::info_span!(
        "request",
        method = %req.method(),
        uri = %req.uri(),
        version = ?req.version(),
        client = client.map(tracing::field::display),
    )
}

// A handler that serves one page rendered at startup, with this request's
// frame spliced into its nav (`SiteContent` runs the site's frame hook).
fn serve_html(html: String) -> impl Fn(SiteContent) -> std::future::Ready<Html<String>> + Clone {
    let html: Arc<str> = html.into();
    move |content: SiteContent| std::future::ready(Html(view::splice(&html, &content)))
}

// Redirect www.* to the apex host, preserving path, so www doesn't dead-end.
// ponytail: assumes no port in the Host header (true behind Fly's :443 proxy).
async fn www_redirect(req: Request, next: Next) -> Response {
    if let Some(apex) = cross_origin::host(&req).and_then(|host| host.strip_prefix("www.")) {
        let path = req.uri().path_and_query().map_or("/", |pq| pq.as_str());
        return Redirect::permanent(&format!("https://{apex}{path}")).into_response();
    }
    next.run(req).await
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::{DocLayout, Site, SiteContent};
    use axum::body::Body;
    use axum::http::header::HOST;
    use axum::http::{HeaderName, HeaderValue};
    use include_dir::{Dir, include_dir};
    use tower::ServiceExt; // for `oneshot`

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    static FIXTURES: Dir = include_dir!("$CARGO_MANIFEST_DIR/fixtures");

    // fixtures/count.md sits under this registered route, which must win.
    // A site layout rendering every page as "LOUD".
    const SHOUT: DocLayout = DocLayout {
        name: "shout",
        html: |_| maud::html! { "LOUD" },
        text: None,
    };

    // fixtures/shout.md selects `shout`, a layout only the site registers.
    fn test_site() -> Site {
        Site::new(&FIXTURES)
            .route("/count", get(|| async { "registered" }))
            .route(
                "/gone",
                get(|content: SiteContent| async move {
                    crate::message(
                        &content,
                        StatusCode::NOT_FOUND,
                        "Things",
                        "That thing is gone.",
                        ("/things", "Back to things"),
                    )
                }),
            )
            .nav_at("/count", "Count", 99)
            .layout(SHOUT)
    }

    fn test_app() -> Result<Router, crate::Error> {
        let site = test_site();
        Ok(site.router(&site.load()?))
    }

    async fn body_string(res: Response) -> Result<String, Box<dyn std::error::Error>> {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
        Ok(String::from_utf8(bytes.to_vec())?)
    }

    // A message page: its heading (and title), the text as an alert, a
    // link back, with the status given, in the site's page (its nav).
    #[tokio::test]
    async fn a_message_page_says_one_thing() -> TestResult {
        let res = test_app()?
            .oneshot(Request::get("/gone").body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let page = body_string(res).await?;
        assert!(page.contains("<h1>Things</h1>"), "{page}");
        assert!(
            page.contains(r#"<p role="alert">That thing is gone.</p>"#),
            "{page}"
        );
        assert!(
            page.contains(r#"<a href="/things">Back to things</a>"#),
            "{page}"
        );
        assert!(page.contains("<title>Things"), "{page}");
        assert!(page.contains(r#"<a href="/count">Count</a>"#), "{page}");
        Ok(())
    }

    #[tokio::test]
    async fn www_redirects_to_apex_preserving_path() -> TestResult {
        let req = Request::builder()
            .uri("/about")
            .header(HOST, "www.thombruce.com")
            .body(Body::empty())?;
        let res = test_app()?.oneshot(req).await?;

        assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
        let location = res.headers().get("location").and_then(|v| v.to_str().ok());
        assert_eq!(location, Some("https://thombruce.com/about"));
        Ok(())
    }

    #[tokio::test]
    async fn home_route_is_served() -> TestResult {
        let req = Request::builder()
            .uri("/")
            .header(HOST, "thombruce.com")
            .body(Body::empty())?;
        let res = test_app()?.oneshot(req).await?;

        assert_eq!(res.status(), StatusCode::OK);
        Ok(())
    }

    // A client accepting gzip gets it, the response saying it varies by
    // encoding (and still by htmx's headers); one that doesn't, doesn't.
    #[tokio::test]
    async fn responses_are_gzipped_when_accepted() -> TestResult {
        let site = test_site().htmx();
        let app = site.router(&site.load()?);
        let req = Request::get("/about")
            .header("accept-encoding", "gzip")
            .body(Body::empty())?;
        let res = app.clone().oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
        let header = |name| {
            res.headers()
                .get_all(name)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join(", ")
        };
        assert_eq!(header("content-encoding"), "gzip");
        let vary = header("vary").to_ascii_lowercase();
        assert!(
            vary.contains("accept-encoding") && vary.contains("hx-request"),
            "{vary}"
        );
        let gzipped = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
        assert!(gzipped.starts_with(&[0x1f, 0x8b]), "a gzip stream");

        let plain = app
            .oneshot(Request::get("/about").body(Body::empty())?)
            .await?;
        assert!(plain.headers().get("content-encoding").is_none());
        assert!(body_string(plain).await?.contains("<html"));
        Ok(())
    }

    // A site layer answering for itself (a refusal, a sign-in page) is
    // compressed too: the compression is outside the site's layers.
    #[tokio::test]
    async fn a_site_layers_own_answer_is_gzipped() -> TestResult {
        async fn refuse(_: Request, _: axum::middleware::Next) -> Response {
            (StatusCode::FORBIDDEN, "Not for you. ".repeat(20)).into_response()
        }
        let site = test_site().layer(axum::middleware::from_fn(refuse));
        let req = Request::get("/about")
            .header("accept-encoding", "gzip")
            .body(Body::empty())?;
        let res = site.router(&site.load()?).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            res.headers()
                .get("content-encoding")
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        Ok(())
    }

    #[tokio::test]
    async fn stylesheet_served_as_css() -> TestResult {
        let req = Request::builder().uri("/style.css").body(Body::empty())?;
        let res = test_app()?.oneshot(req).await?;

        assert_eq!(res.status(), StatusCode::OK);
        let ct = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok());
        assert_eq!(ct, Some("text/css; charset=utf-8"));
        Ok(())
    }

    #[tokio::test]
    async fn pages_link_a_fingerprinted_stylesheet_cached_immutably() -> TestResult {
        let req = Request::builder().uri("/about").body(Body::empty())?;
        let body = body_string(test_app()?.oneshot(req).await?).await?;
        let href = body
            .split(r#"<link rel="stylesheet" href=""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or("no stylesheet link")?;
        assert!(href.starts_with("/style.css?v="), "{href}");

        let cache_control = |res: &Response| {
            res.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let linked = test_app()?
            .oneshot(Request::builder().uri(href).body(Body::empty())?)
            .await?;
        assert_eq!(
            cache_control(&linked).as_deref(),
            Some("public, max-age=31536000, immutable")
        );
        // A bare or stale URL still serves the CSS, but must be revalidated.
        for uri in ["/style.css", "/style.css?v=stale"] {
            let res = test_app()?
                .oneshot(Request::builder().uri(uri).body(Body::empty())?)
                .await?;
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            assert_eq!(cache_control(&res).as_deref(), Some("no-cache"), "{uri}");
        }
        Ok(())
    }

    static ASSETS: Dir = include_dir!("$CARGO_MANIFEST_DIR/fixtures-assets");

    #[tokio::test]
    async fn site_assets_are_served_fingerprinted() -> TestResult {
        let site = test_site().assets(&ASSETS).stylesheet("app.css");
        let content = site.load()?;
        let app = site.router(&content);

        // The site stylesheet comes after Drizzle's, so it can override it.
        let req = Request::builder().uri("/about").body(Body::empty())?;
        let body = body_string(app.clone().oneshot(req).await?).await?;
        let css = content.asset_href("app.css");
        assert!(css.starts_with("/assets/app.css?v="), "{css}");
        let drizzle = body.find("/style.css?v=").ok_or("no Drizzle link")?;
        let own = body
            .find(&format!(r#"href="{css}""#))
            .ok_or("no site link")?;
        assert!(drizzle < own, "{body}");

        let js = content.asset_href("/js/app.js");
        let res = app
            .clone()
            .oneshot(Request::builder().uri(&js).body(Body::empty())?)
            .await?;
        let header = |res: &Response, name: &str| {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            header(&res, "content-type").as_deref(),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            header(&res, "cache-control").as_deref(),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(
            header(&res, "x-content-type-options").as_deref(),
            Some("nosniff")
        );
        assert_eq!(body_string(res).await?, "console.log(\"hi\");\n");

        // A bare or stale URL still serves, but revalidates; a missing file 404s.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/app.css?v=stale")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(header(&res, "cache-control").as_deref(), Some("no-cache"));
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/assets/nope.js")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(content.asset_href("nope.js"), "/assets/nope.js");
        Ok(())
    }

    #[tokio::test]
    async fn htmx_is_opt_in_and_boosts_every_page() -> TestResult {
        let header = |res: &Response, name: &str| {
            res.headers()
                .get_all(name)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty());

        // Without it: no script, no boost, no htmx Vary (only compression's),
        // no /htmx.js.
        let res = test_app()?.oneshot(get("/about")?).await?;
        assert_eq!(header(&res, "vary"), "accept-encoding");
        let body = body_string(res).await?;
        assert!(!body.contains("htmx"), "{body}");
        let res = test_app()?.oneshot(get("/htmx.js")?).await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let site = test_site().htmx();
        let app = site.router(&site.load()?);
        // Content pages, registered routes and the 404 all vary and boost.
        for uri in ["/about", "/count", "/nope"] {
            let res = app.clone().oneshot(get(uri)?).await?;
            // (Compression adds `accept-encoding` to a body worth compressing;
            // the order of `Vary`'s values means nothing.)
            let vary = header(&res, "vary");
            assert!(vary.contains("HX-Request, HX-Boosted"), "{uri}: {vary}");
        }
        let body = body_string(app.clone().oneshot(get("/about")?).await?).await?;
        assert!(body.contains(r#"<body hx-boost="true">"#), "{body}");
        assert!(
            body.contains(r#"<meta name="htmx-config" content="{&quot;historyCacheSize&quot;:0"#),
            "{body}"
        );
        assert!(
            body.contains("&quot;includeIndicatorStyles&quot;:false"),
            "{body}"
        );
        let src = body
            .split(r#"<script src=""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or("no script")?;
        assert!(src.starts_with("/htmx.js?v="), "{src}");

        let res = app.oneshot(get(src)?).await?;
        assert_eq!(
            header(&res, "content-type"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            header(&res, "cache-control"),
            "public, max-age=31536000, immutable"
        );
        let js = body_string(res).await?;
        assert!(js.starts_with("var htmx="), "not htmx");
        // Sherwood's additions: what not to boost, non-page responses, focus.
        for hook in [
            "htmx:beforeProcessNode",
            "formaction",
            "htmx:beforeSwap",
            "htmx:afterSettle",
        ] {
            assert!(js.contains(hook), "no {hook} handler");
        }
        Ok(())
    }

    #[tokio::test]
    async fn handlers_read_htmx_and_engine_errors_show_as_pages() -> TestResult {
        let site = test_site().route(
            "/hx",
            get(|hx: crate::Htmx| async move { format!("{} {:?}", hx.fragment(), hx.target) }),
        );
        let app = site.router(&site.load()?);
        let request = |uri: &str, headers: &[(&str, &str)]| {
            headers
                .iter()
                .fold(Request::builder().uri(uri), |req, (k, v)| {
                    req.header(*k, *v)
                })
                .body(Body::empty())
        };
        let fragment = [("hx-request", "true"), ("hx-target", "todo-3")];
        let boosted = [("hx-request", "true"), ("hx-boosted", "true")];

        let body = body_string(app.clone().oneshot(request("/hx", &fragment)?).await?).await?;
        assert_eq!(body, r#"true Some("todo-3")"#);
        let body = body_string(app.clone().oneshot(request("/hx", &boosted)?).await?).await?;
        assert_eq!(body, "false None");
        let body = body_string(app.clone().oneshot(request("/hx", &[])?).await?).await?;
        assert_eq!(body, "false None");

        // The 404 answering a fragment request swaps the whole body, not the
        // target; a boosted or plain request needs no telling.
        let retarget = |res: &Response| {
            (
                res.headers().get("hx-retarget").cloned(),
                res.headers().get("hx-reswap").cloned(),
                res.headers().get("hx-reselect").cloned(),
            )
        };
        let res = app.clone().oneshot(request("/nope", &fragment)?).await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            retarget(&res),
            (
                Some(HeaderValue::from_static("body")),
                Some(HeaderValue::from_static("innerHTML show:window:top")),
                Some(HeaderValue::from_static("unset"))
            )
        );
        for headers in [&boosted[..], &[]] {
            let res = app.clone().oneshot(request("/nope", headers)?).await?;
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
            assert_eq!(retarget(&res), (None, None, None));
        }
        Ok(())
    }

    #[tokio::test]
    async fn cross_origin_posts_are_refused_unless_allowed() -> TestResult {
        use axum::extract::connect_info::MockConnectInfo;
        use std::net::SocketAddr;

        let site = test_site()
            .route("/form", axum::routing::post(|| async { "posted" }))
            .route("/api", axum::routing::post(|| async { "api" }))
            .allow_cross_origin("/api")
            .rate_limit("/form", 2);
        // A public client, so the route's limit applies.
        let app = site
            .router(&site.load()?)
            .layer(MockConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4000))));
        let send = |method: &str, uri: &str, site: Option<&str>| {
            let req = Request::builder().method(method).uri(uri);
            match site {
                Some(site) => req.header("sec-fetch-site", site),
                None => req,
            }
            .body(Body::empty())
        };

        // A forged post is refused, and doesn't spend the visitor's quota.
        for _ in 0..3 {
            let res = app
                .clone()
                .oneshot(send("POST", "/form", Some("cross-site"))?)
                .await?;
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        for site in [Some("same-origin"), None] {
            let res = app.clone().oneshot(send("POST", "/form", site)?).await?;
            assert_eq!(res.status(), StatusCode::OK, "{site:?}");
        }
        // Reads aren't refused; an allowed route takes any origin's posts.
        let res = app
            .clone()
            .oneshot(send("GET", "/about", Some("cross-site"))?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(send("POST", "/api", Some("cross-site"))?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        Ok(())
    }

    #[test]
    fn allow_cross_origin_needs_a_registered_route() {
        let site = test_site().allow_cross_origin("/nope");
        assert!(matches!(site.load(), Err(crate::Error::Content(msg)) if msg.contains("/nope")),);
    }

    #[test]
    fn htmx_route_is_reserved() {
        let site = test_site().htmx().route("/htmx.js", get(|| async { "" }));
        assert!(matches!(site.load(), Err(crate::Error::Content(msg)) if msg.contains("/htmx.js")),);
    }

    #[tokio::test]
    async fn listing_links_its_entries() -> TestResult {
        // fixtures/code/inkpot.md has no frontmatter; it's titled by its heading.
        let req = Request::builder().uri("/code").body(Body::empty())?;
        let body = body_string(test_app()?.oneshot(req).await?).await?;
        assert!(
            body.contains(r#"<a href="/code/inkpot">Inkpot</a>"#),
            "{body}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn post_layout_renders_title_once_with_byline() -> TestResult {
        // fixtures/blog/index.md sets `default_layout: post`.
        let req = Request::builder()
            .uri("/blog/hello-world")
            .body(Body::empty())?;
        let body = body_string(test_app()?.oneshot(req).await?).await?;
        assert!(
            body.contains(r#"<article><h1>Hello, World!</h1><p><time datetime="2026-10-04">"#),
            "{body}"
        );
        assert_eq!(body.matches("<h1>").count(), 1, "title not repeated");
        Ok(())
    }

    #[tokio::test]
    async fn site_layouts_add_and_replace() -> TestResult {
        // A site layout named `post` replaces the built-in for the blog.
        let site = test_site().layout(DocLayout {
            name: "post",
            ..SHOUT
        });
        let app = site.router(&site.load()?);
        let shout = app
            .clone()
            .oneshot(Request::builder().uri("/shout").body(Body::empty())?)
            .await?;
        assert!(body_string(shout).await?.contains("<main>LOUD</main>"));
        let post = app
            .oneshot(
                Request::builder()
                    .uri("/blog/hello-world")
                    .body(Body::empty())?,
            )
            .await?;
        assert!(body_string(post).await?.contains("<main>LOUD</main>"));
        Ok(())
    }

    #[tokio::test]
    async fn every_doc_and_listing_is_served() -> TestResult {
        let site = test_site();
        let content = site.load()?;
        let app = site.router(&content);
        let paths = content
            .docs
            .iter()
            .map(|d| &d.path)
            .chain(content.listings.iter().map(|l| &l.path));
        for path in paths {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty())?)
                .await?;
            assert_eq!(res.status(), StatusCode::OK, "{path}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn registered_route_wins_over_content() -> TestResult {
        let req = Request::builder().uri("/count").body(Body::empty())?;
        let body = body_string(test_app()?.oneshot(req).await?).await?;
        assert_eq!(body, "registered");
        Ok(())
    }

    #[tokio::test]
    async fn routes_get_the_site_state_and_content() -> TestResult {
        use axum::extract::{FromRef, State};
        // The site's own state, with a part handlers can take on its own:
        // FromRef works because the router's state is the site's type.
        #[derive(Clone)]
        struct App {
            greeting: Arc<String>,
        }
        impl FromRef<App> for Arc<String> {
            fn from_ref(app: &App) -> Self {
                Self::clone(&app.greeting)
            }
        }
        let app = App {
            greeting: Arc::new(String::from("from main")),
        };
        let site = Site::with_state(&FIXTURES, app).layout(SHOUT).route(
            "/state",
            get(
                |State(greeting): State<Arc<String>>, content: SiteContent| async move {
                    format!("{greeting} on {}", content.site_name().unwrap_or_default())
                },
            ),
        );
        let app = site.router(&site.load()?);
        let req = Request::builder().uri("/state").body(Body::empty())?;
        assert_eq!(
            body_string(app.oneshot(req).await?).await?,
            "from main on Test Site"
        );
        Ok(())
    }

    #[tokio::test]
    async fn site_layer_wraps_content_routes_and_fallback() -> TestResult {
        async fn tag(req: Request, next: Next) -> Response {
            let mut res = next.run(req).await;
            res.headers_mut()
                .insert("x-layer", axum::http::HeaderValue::from_static("yes"));
            res
        }
        let site = test_site().layer(from_fn(tag));
        let app = site.router(&site.load()?);
        for path in ["/about", "/count", "/nope"] {
            let req = Request::builder().uri(path).body(Body::empty())?;
            let res = app.clone().oneshot(req).await?;
            assert_eq!(
                res.headers().get("x-layer").and_then(|v| v.to_str().ok()),
                Some("yes"),
                "{path}"
            );
        }
        // www_redirect is outermost: a redirect never reaches site layers.
        let req = Request::builder()
            .uri("/about")
            .header(HOST, "www.thombruce.com")
            .body(Body::empty())?;
        let res = app.oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
        assert!(res.headers().get("x-layer").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn route_nav_entry_links_in_every_page() -> TestResult {
        let req = Request::builder().uri("/about").body(Body::empty())?;
        let body = body_string(test_app()?.oneshot(req).await?).await?;
        assert!(
            body.contains(r#"<a href="/count">Count</a></nav>"#),
            "{body}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_ip_comes_from_the_peer_unless_a_header_is_trusted() -> TestResult {
        use crate::ClientIp;
        use axum::extract::connect_info::MockConnectInfo;
        use std::net::SocketAddr;

        let peer = MockConnectInfo(SocketAddr::from(([10, 0, 0, 1], 4000)));
        let site = test_site().route(
            "/ip",
            get(|ClientIp(ip): ClientIp| async move { ip.to_string() }),
        );
        let content = site.load()?;
        let forged = || {
            Request::builder()
                .uri("/ip")
                .header("fly-client-ip", "1.2.3.4")
                .body(Body::empty())
        };

        // No trusted header: the peer, whatever the request claims.
        let app = site.router(&content).layer(peer);
        let body = body_string(app.oneshot(forged()?).await?).await?;
        assert_eq!(body, "10.0.0.1");

        // Trusted: the header.
        let mut site = site;
        site.trusted_proxy_header = Some(HeaderName::from_static("fly-client-ip"));
        let app = site.router(&content).layer(peer);
        let body = body_string(app.oneshot(forged()?).await?).await?;
        assert_eq!(body, "1.2.3.4");
        Ok(())
    }

    #[tokio::test]
    async fn clients_over_the_rate_limit_get_429_with_retry_after() -> TestResult {
        use axum::extract::connect_info::MockConnectInfo;
        use std::net::SocketAddr;
        use std::num::NonZeroU32;

        let mut site = test_site();
        site.trusted_proxy_header = Some(HeaderName::from_static("fly-client-ip"));
        site.rate_limiter = Some(rate_limit::limiter(NonZeroU32::new(2).ok_or("zero quota")?));
        let app = site
            .router(&site.load()?)
            .layer(MockConnectInfo(SocketAddr::from(([10, 0, 0, 1], 4000))));
        let from = |ip: &'static str| {
            Request::builder()
                .uri("/about")
                .header("fly-client-ip", ip)
                .body(Body::empty())
        };

        for _ in 0..2 {
            let res = app.clone().oneshot(from("1.1.1.1")?).await?;
            assert_eq!(res.status(), StatusCode::OK);
        }
        let over = app.clone().oneshot(from("1.1.1.1")?).await?;
        assert_eq!(over.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry = over
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or("no Retry-After")?;
        assert!((1..=31).contains(&retry), "about half a minute: {retry}");

        // Another client has its own bucket; one IPv6 /64 shares one.
        let res = app.clone().oneshot(from("2.2.2.2")?).await?;
        assert_eq!(res.status(), StatusCode::OK);
        for ip in ["2001:db8::1", "2001:db8::2"] {
            let res = app.clone().oneshot(from(ip)?).await?;
            assert_eq!(res.status(), StatusCode::OK, "{ip}");
        }
        let res = app.clone().oneshot(from("2001:db8::3")?).await?;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS, "same /64");

        // A private address is a proxy or local machine, never limited: well
        // past the quota, still served.
        for _ in 0..5 {
            let res = app.clone().oneshot(from("10.0.0.5")?).await?;
            assert_eq!(res.status(), StatusCode::OK);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_route_limit_applies_to_its_posts_not_its_reads() -> TestResult {
        use axum::extract::connect_info::MockConnectInfo;
        use std::net::SocketAddr;

        // No site-wide limit; a public client (TEST-NET-3).
        let site = test_site()
            .route(
                "/form",
                get(|| async { "form" }).post(|| async { "posted" }),
            )
            .route("/other", axum::routing::post(|| async { "other" }))
            .rate_limit("/form", 2);
        let app = site
            .router(&site.load()?)
            .layer(MockConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4000))));
        let post = || {
            Request::builder()
                .method("POST")
                .uri("/form")
                .body(Body::empty())
        };

        for _ in 0..2 {
            let res = app.clone().oneshot(post()?).await?;
            assert_eq!(res.status(), StatusCode::OK);
        }
        let over = app.clone().oneshot(post()?).await?;
        assert_eq!(over.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(over.headers().contains_key("retry-after"));
        assert!(!over.headers().contains_key("hx-retarget"));
        // An htmx fragment request's 429 replaces its target's contents.
        let fragment = Request::builder()
            .method("POST")
            .uri("/form")
            .header("hx-request", "true")
            .body(Body::empty())?;
        let over = app.clone().oneshot(fragment).await?;
        assert_eq!(over.status(), StatusCode::TOO_MANY_REQUESTS);
        let header = |name: &str| over.headers().get(name).and_then(|v| v.to_str().ok());
        assert_eq!(header("hx-retarget"), None);
        assert_eq!(header("hx-reswap"), Some("innerHTML"));
        assert_eq!(header("hx-reselect"), Some("unset"));

        // Reading the form isn't limited by it, nor is another route.
        for uri in ["/form", "/form", "/form", "/about"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty())?)
                .await?;
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
        }
        // Nor are another registered route's posts: the limit is per route.
        for _ in 0..3 {
            let other = Request::builder()
                .method("POST")
                .uri("/other")
                .body(Body::empty())?;
            let res = app.clone().oneshot(other).await?;
            assert_eq!(res.status(), StatusCode::OK, "/other");
        }
        Ok(())
    }

    #[tokio::test]
    async fn site_layer_middleware_gets_site_content() -> TestResult {
        // A site's own middleware (an auth gate, say) can render a page:
        // the content reaches it, on routes, content pages and the 404.
        async fn gate(content: SiteContent, req: Request, next: Next) -> Response {
            if req.uri().path() == "/locked" {
                let body = maud::html! { h1 { "Locked" } };
                return Html(crate::page("Locked", &body, &content)).into_response();
            }
            next.run(req).await
        }
        let site = test_site().layer(from_fn(gate));
        let app = site.router(&site.load()?);
        let locked = app
            .clone()
            .oneshot(Request::builder().uri("/locked").body(Body::empty())?)
            .await?;
        assert_eq!(locked.status(), StatusCode::OK);
        assert!(
            body_string(locked)
                .await?
                .contains("<title>Locked · Test Site</title>")
        );
        for (uri, status) in [
            ("/about", StatusCode::OK),
            ("/count", StatusCode::OK),
            ("/nope", StatusCode::NOT_FOUND),
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty())?)
                .await?;
            assert_eq!(res.status(), status, "{uri}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_frame_appears_in_every_page_s_nav() -> TestResult {
        use crate::FrameRequest;
        // A stand-in for "who's signed in": a layer sets a request extension,
        // and the frame hook reads it (as axum-login's AuthSession would be).
        #[derive(Clone)]
        struct Visitor(&'static str);
        async fn sign_in(mut req: Request, next: Next) -> Response {
            req.extensions_mut().insert(Visitor("ada"));
            next.run(req).await
        }
        async fn handler(content: SiteContent) -> Html<String> {
            Html(crate::page("Here", &maud::html! { "handler" }, &content))
        }
        let site = test_site()
            .route("/here", get(handler))
            .layer(from_fn(sign_in))
            .frame(|req: FrameRequest| async move {
                let who = req.extension::<Visitor>()?;
                Some(maud::html! { "Signed in as " (who.0) " on " (req.path) })
            });
        let app = site.router(&site.load()?);
        // A content page, a handler's page() and the 404 all carry it, after
        // the content's nav links, and no marker is left behind.
        for (uri, status) in [
            ("/about", StatusCode::OK),
            ("/here", StatusCode::OK),
            ("/nope", StatusCode::NOT_FOUND),
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty())?)
                .await?;
            assert_eq!(res.status(), status, "{uri}");
            let body = body_string(res).await?;
            let nav = body.split("</nav>").next().unwrap_or_default();
            assert!(
                nav.ends_with(&format!(" · Signed in as ada on {uri}")),
                "{uri}: {nav}"
            );
            assert!(!body.contains("sherwood:frame"), "{uri}: marker left");
        }
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::panic)]
    async fn a_panicking_frame_hook_leaves_the_frame_out() -> TestResult {
        let site = test_site().frame(|_: crate::FrameRequest| async { panic!("hook bug") });
        let app = site.router(&site.load()?);
        let res = app
            .oneshot(Request::builder().uri("/about").body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_string(res).await?;
        let nav = body.split("</nav>").next().unwrap_or_default();
        assert!(nav.ends_with("</a>"), "no frame: {nav}");
        Ok(())
    }

    #[tokio::test]
    async fn without_a_frame_pages_are_as_before() -> TestResult {
        let app = test_app()?;
        let res = app
            .oneshot(Request::builder().uri("/about").body(Body::empty())?)
            .await?;
        let body = body_string(res).await?;
        let nav = body.split("</nav>").next().unwrap_or_default();
        assert!(nav.ends_with("</a>"), "nothing after the links: {nav}");
        assert!(!body.contains("sherwood:frame"));
        Ok(())
    }

    #[tokio::test]
    async fn title_carries_site_name() -> TestResult {
        // fixtures/index.md sets `site: Test Site`.
        let req = Request::builder().uri("/about").body(Body::empty())?;
        let body = body_string(test_app()?.oneshot(req).await?).await?;
        assert!(body.contains("<title>About · Test Site</title>"), "{body}");
        Ok(())
    }

    #[tokio::test]
    async fn unknown_route_is_html_404() -> TestResult {
        let req = Request::builder().uri("/nope").body(Body::empty())?;
        let res = test_app()?.oneshot(req).await?;

        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let ct = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok());
        assert_eq!(ct, Some("text/html; charset=utf-8"));
        Ok(())
    }
}
