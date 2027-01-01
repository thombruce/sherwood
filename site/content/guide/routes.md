---
title: Dynamic routes
order: 2
---
# Dynamic routes

A route registered in code serves anything content can't: forms, counters, API endpoints. It takes precedence over content at the same path (that content is skipped with a warning). Registering a path twice, or `/style.css` (the engine's), fails at load.

A route is an ordinary Axum `MethodRouter`. A handler that renders a page takes the site's content with the `SiteContent` extractor:

```rust
use axum::{response::Html, routing::get};
use sherwood::{SiteContent, page};

async fn hello(content: SiteContent) -> Html<String> {
    Html(page("Hello", &maud::html! { h1 { "Hello" } }, &content))
}

Site::new(&CONTENT).route("/hello", get(hello))
```

`page` wraps a body in the same frame as every other page: head, stylesheet, and nav. Add `axum` and `maud` to your dependencies to write routes.

To list a route in the nav, give it a label. Entries follow content's `nav`/`order` entries, in the order you call `nav`:

```rust
Site::new(&CONTENT).route("/hello", get(hello)).nav("/hello", "Hello")
```

To place one before or between content's entries, `nav_at` takes an `order` to sort by among them: `.nav_at("/hello", "Hello", 2)`. The path must be a registered route with no other nav entry, or the site fails to load. Over SSH the entry appears only if the route has a terminal version (see [Over SSH](#over-ssh)).

For state built in your `main` (a database pool, a client, config), make the site with `Site::with_state`. It's the router's state, so handlers take it with Axum's `State`, and screens, actions and the SSH lookup get it too, with no cloning into closures:

```rust
let pool = connect().await?;
Site::with_state(&CONTENT, pool)
    .route("/guests", get(guests))

async fn guests(State(pool): State<SqlitePool>, content: SiteContent) -> Html<String> {
    // query with `pool`, render with page(…, &content)
}
```

The state is cloned for each request, so keep it cheap to clone: a pool, or your own struct of `Arc`s deriving `Clone`. With a struct, Axum's `FromRef` lets a handler take just the part it needs (`State<SqlitePool>` out of an `App`), as in any Axum app. `Site::new` is a site with `()` for state.

A site with registered routes needs a server; it can't be [exported](/guide/deploying) as static files.

## Form errors

When a form is refused, say why at the field, so a screen reader hears it with the field: `sherwood::form` has the pieces. A `Refusal` names the field (its input's `id`) and the message; `refusal.error()` is the message as an alert with an id; `Marks::of(problem, field)` is a field's attributes, set only if the refusal is about it:

```rust
use maud::{Markup, html};
use sherwood::form::{Marks, Refusal};

fn fields(title: &str, problem: Option<Refusal>) -> Markup {
    let marks = Marks::of(problem, "title");
    html! {
        @if let Some(problem) = problem { (problem.error()) }
        label for="title" { "Title" }
        input id="title" name="title" value=(title)
            autofocus[marks.focus] aria-invalid=[marks.invalid]
            aria-describedby=[marks.described];
    }
}
```

They're markup pieces rather than whole fields, so they suit any input: a select, a date, a number. A field that should take the cursor when nothing's refused adds that itself, `autofocus[marks.focus || problem.is_none()]`; a field whose id is built at runtime (`subtask-17`) takes `Marks::when(refused, &id)`, with `form::error(&id, message)` for its message. Drizzle styles a field with `aria-invalid` (a red border, when it isn't focused).

## Message pages

For a page that says one thing ("That event is gone.", "This can't be reached right now."), `sherwood::message` renders a heading (also the title), the text as an alert, and a link back, with a status:

```rust
use axum::http::StatusCode;
use sherwood::message;

message(&content, StatusCode::NOT_FOUND, "Events", "That event is gone.", ("/events", "Back to events"))
```

## Commands

Your binary can do things besides serving: run with a command (`mysite migrate`, `mysite add-user ada`), it does that and stops. Register one with `Site::command`: its name, what follows it (`"NAME"`, or `""`), a line on what it does, and an async function of a `CommandContext` (your state, the words after the name, and `secret` to read a password). What it returns is printed; an error is returned from `serve`, so `main` exits with it:

```rust
Site::with_state(&CONTENT, pool)
    .command("count", "", "how many entries the book has", |ctx| async move {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entries").fetch_one(&ctx.state).await?;
        Ok::<_, sqlx::Error>(format!("{n} entries"))
    })
```

`mysite help` lists them; with accounts, `add-user` and `set-password` are already there. Run without a command, the binary serves, so `main` is still `site.serve().await`. Test one with `sherwood::testing::command(&site, "count", &[], "")` (the last is its secret's input).

## Migrations

With sqlx, Sherwood can run your migrations: turn on its `sqlx` feature (`sherwood = { version = "0.13", features = ["sqlx"] }`; your own sqlx must be the same breaking version, 0.9, as your pool is passed in) and give it `sqlx::migrate!()`, which embeds your `migrations/`, and your pool:

```rust
Site::with_state(&CONTENT, pool.clone()).migrations(sqlx::migrate!(), pool)
```

They run before the site serves (once its content and environment check out, before it opens its ports) and before any of your commands (so `add-user` on a fresh database finds its tables; not `help`, nor a mistyped name, which touch no database), and as the `migrate` command. With a networked database such as Postgres, that's a deploy's release step: `release_command = 'mysite migrate'` in `fly.toml`, so a bad migration stops the deploy before traffic moves. A SQLite site migrates on start instead: Fly's release machine has no volume, so the step would migrate a throwaway file. A failure stops the site or the command, saying why.

On Postgres, sqlx takes an advisory lock, so machines starting together migrate one at a time (each waits, without a time limit, for the one migrating). On SQLite there's no such lock: a second process waits up to the pool's busy timeout (5 seconds by default) for the first, and fails with "database is locked" if a migration takes longer. Without the feature, Sherwood has no sqlx at all: use any database (Diesel, SeaORM, rusqlite) and register your own `migrate` with `Site::command`.

## Per-visitor nav

Content pages are rendered once, at startup, but a nav can still say who's visiting. `Site::frame` registers an async function that returns extra nav markup for each request (or `None`), shown after the content's links on every page: content pages, your handlers' `page()`, and the 404:

```rust
use sherwood::FrameRequest;

Site::with_state(&CONTENT, pool)
    .frame(|req: FrameRequest<SqlitePool>| async move {
        let auth = req.extension::<AuthSession>()?; // axum-login's, set by its layer
        let user = auth.user().await;
        Some(maud::html! {
            @if let Some(user) = user {
                "Signed in as " strong { (user.username) }
            } @else {
                a href="/login" { "Log in" }
            }
        })
    })
```

The function gets the site's state (`req.state`), the path (`req.path`), and any request extension a layer set (`req.extension::<T>()`). Handlers get it through `SiteContent`, so `page(…, &content)` shows it with no extra code. Static exports have no request, so no frame.

- It runs each time `SiteContent` is extracted, on every page and on posts that only redirect, so keep it cheap. axum-login's `user()` is: its database lookup happens once, in its layer.
- It sees the extensions set by layers outside where it runs. In a handler that's all of them; in a `Site::layer` middleware outside your auth layer there's no visitor yet.
- One that waits over 2 seconds, or panics, is logged and left out, so a slow lookup or a bug can't take every page down. Blocking code can't be interrupted: use async I/O.

Over SSH, a visitor recognised by their key (`Site::ssh_identity`) sees their name in the footer, without a frame.

## Over SSH

A route serves the web only, unless you give it a terminal version. `Site::screen` registers an async function that returns the page as [ratatui](https://ratatui.rs) `Text`, using `sherwood::ratatui` so versions match:

```rust
use sherwood::ratatui::text::Text;

Site::new(&CONTENT)
    .route("/hello", hello)
    .screen("/hello", |_ctx| async { Ok::<_, String>(Text::from("Hello")) })
    .nav("/hello", "Hello")
```

Over SSH, the route's nav entry then gets a key. Its screen loads when opened, and `r` reloads it. The function can capture your own state (a database pool) like a route, and receives a `ScreenContext` with the site's `content`. If it returns an error, or takes longer than 10 seconds, the error is logged and the visitor sees a short message instead. The time limit can only interrupt the function at an `.await`, so keep blocking work (a synchronous database driver, a long computation) in `tokio::task::spawn_blocking`. Over SSH, a screen opens by its nav entry's key: give it one with `Site::nav`, or it can't be reached (the site warns at startup). Forms stay on the web: a screen is read-only. The path must be a registered route given one screen, or the site fails to load.

### Signed in over SSH

A visitor's SSH key can say who they are. `Site::ssh_identity` takes an async function from the key they proved they hold (`sherwood::SshKey`) to the name your site knows them by, or `None`; screens receive it as `ScreenContext::user`:

```rust
Site::with_state(&CONTENT, pool)
    .ssh_identity(owner) // async fn owner(pool, key): look up key.openssh()
    .screen("/book", |ctx| book(ctx.state, ctx.user))
```

Store keys as `SshKey::parse` gives them (`key.openssh()`: the algorithm and key, without the comment), which is also how the lookup receives them, so a pasted `.pub` line matches. Sherwood stores nothing itself.

Visitors without a linked key still get in, anonymously, and are never asked for a password. Only the key counts: the login name (`ssh ada@…`) is the client's choice and is ignored. A lookup that fails or takes over 2 seconds is logged, and the visitor carries on anonymously. Without `ssh_identity`, SSH stays anonymous for everyone.

Two things change for visitors once you add it:

- **Scripted access.** Anonymous visitors get in through keyboard-interactive authentication with no prompts. Clients that turn that off, like `ssh -o BatchMode=yes`, are refused unless their key is linked.
- **What you learn.** A client proves each key it tries, and your lookup sees every one, linked or not. Treat them as you would any personal data: don't store or log keys that aren't linked. Up to 31 keys are tried per connection, which covers a well-stocked SSH agent.

### Acting from the terminal

A screen can offer actions: a key in its footer that opens a one-line prompt. When the visitor presses Enter, your function gets what they typed:

```rust
use sherwood::{Action, Outcome};

Site::with_state(&CONTENT, pool)
    .ssh_identity(owner) // signed-in actions need one
    .screen("/book", |ctx| book(ctx.state, ctx.user))
    .action("/book", Action::new('s', "sign", "Message").signed_in(), |ctx, input| async move {
        if input.trim().is_empty() {
            return Ok::<_, sqlx::Error>(Outcome::Rejected("Add a message.".into()));
        }
        save(&ctx.state, ctx.user, &input).await?;
        Ok(Outcome::Done)
    })
```

`Outcome::Done` closes the prompt and reloads the screen. `Outcome::Rejected` shows its message above the prompt and keeps what was typed. While typing, every key is text (even `q`): Enter sends, Esc cancels, Backspace and Ctrl-U edit (there's no moving the cursor), and Ctrl-C or Ctrl-D quits. Input arrives as one line of at most 1000 characters, without control characters or the bidi and separator characters that change how text is laid out, but validate it as you would a web form. `.signed_in()` offers the action only to visitors recognised by their SSH key (`ctx.user` is then always set); it needs `Site::ssh_identity`, or the site fails to load. Errors and timeouts (10 seconds) are logged and the visitor is asked to try again. The action's key can't be one the screen uses (q, r, h, b, space) or another action's, or the site fails to load.

## Rate limits

Every request already counts toward the site-wide limit (see [deploying](/guide/deploying)). A route that takes attempts, like a login or sign-up form, can have a tighter one, in posts a minute per client:

```rust
Site::new(&CONTENT)
    .route("/login", login)
    .rate_limit("/login", 5)
```

It applies to the route's form posts and other unsafe methods; reading the page stays under the site-wide limit. So take attempts by POST: a route that checks a code or token on GET (say, `?token=` in a link) gets no tighter limit. A client over it gets `429 Too Many Requests` with a `Retry-After`. Like the site-wide limit, it counts public addresses only, so behind a proxy it needs `$TRUSTED_PROXY_HEADER`. The path must be a registered route given one limit of at least 1, or the site fails to load.

## Cross-origin posts

Every registered route refuses a browser's form post (or other unsafe method) from another site's page with `403 Forbidden`, so a page elsewhere can't submit your forms with a visitor's cookies (cross-site request forgery). Browsers label each request with `Sec-Fetch-Site`, or on older ones `Origin`, and a page can't forge either. A request with neither isn't from a browser (a webhook, `curl`), so it carries no visitor's cookies and passes. Subdomains count as other sites. Reads are never refused.

Some routes take posts from other sites on purpose, and opt out: an API called from other origins (with CORS), a sign-in provider posting back to your callback (Sign in with Apple, or any provider using `response_mode=form_post`), a payment provider's or 3-D Secure return page.

```rust
Site::new(&CONTENT)
    .route("/api/subscribe", post(subscribe))
    .allow_cross_origin("/api/subscribe")
```

The check comes before a route's rate limit, so a forged post doesn't spend the visitor's quota. It sits on registered routes, so middleware of your own (`Site::layer`) that answers a post itself, before routing, isn't covered: check there, or handle the post in a route. The path must be a registered route, or the site fails to load.

## htmx

`Site::htmx()` makes forms and links feel like an app's without changing them: htmx (served by the engine at `/htmx.js`) fetches each link and form and swaps in the new page's body, so nothing reloads. Pages work the same without JavaScript.

```rust
Site::new(&CONTENT).htmx()
```

The engine takes care of the parts that go wrong otherwise:

- Pages and routes carry `Vary: HX-Request, HX-Boosted`, so a cache never mixes htmx's requests with a browser's.
- htmx keeps no snapshots of pages (signed-in ones included), so Back reloads the page.
- Error responses are swapped like any other, so a form re-rendered with its errors, a failed login or a 404 shows up: render them as pages, as you would without htmx.
- Only what htmx can swap in is boosted. Downloads, files under `/assets/`, links and forms to other sites or opening in another tab (`target`, or a button's `formaction`/`formtarget`) are left to the browser, and so is a link whose response isn't HTML (a route serving JSON).
- Focus moves to `<main>` after each swap, as a page load would move it, unless the new page focuses something itself (`autofocus`).

### Fragments

Boost swaps whole pages. Where an action changes only part of one (ticking off a todo, adding to a list), let htmx swap just that part: give the form `hx-post` and `hx-target`, and have the handler answer with the changed piece, rendered by the same maud function the full page uses. Take the `sherwood::Htmx` extractor and check `fragment()`, which is true when htmx asked for part of a page (not a boosted link or form, which gets the whole page):

```rust
async fn toggle(hx: Htmx, State(db): State<Db>, Path(id): Path<i64>) -> Response {
    match (todo::toggle(&db, id).await, hx.fragment()) {
        (Ok(item), true) => Html(item_html(&item).into_string()).into_response(),
        (Ok(_), false) => Redirect::to("/").into_response(),
        // A failure answers htmx with a fragment too, or the item would be
        // replaced by an empty response.
        (Err(_), true) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Html(error_html().into_string())).into_response()
        }
        (Err(_), false) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
```

The same form keeps `method` and `action`, so without JavaScript it posts and redirects as before. Answer a failure with a fragment too (an error message for the target): htmx swaps it into the target like any other response. The engine's own 404 shows as the whole page instead, and its 429 replaces the target's contents with its message. axum's own rejections in your handlers (a `Form` or `Path` that doesn't parse: a plain-text 400 or 422) and the empty 405 for a wrong method aren't adjusted, so they land in the target as they are.

An answer that belongs somewhere other than the target says where, with `sherwood::Retarget` (`HX-Retarget` and `HX-Reswap`): a failure into a status line beside a list, say, so the list survives, or the whole list where one item was the target but has gone.

```rust
(
    StatusCode::INTERNAL_SERVER_ERROR,
    Retarget::new("#status", "innerHTML"),
    Html("Can't save that right now."),
)
    .into_response()
```

Only for fragment answers: a page answering a boosted request would be swapped into the target too. It also sends `HX-Reselect: unset`, so an `hx-select` the form inherits doesn't filter the answer down to nothing.

### Differences from page loads

Two things behave differently from page loads. A script runs once per full load, so set up what a page needs (a sortable list, say) with `htmx.onLoad(…)`, which runs for the first load and every swap; a `<script type="module">` won't run again after a swap. And only the `<title>` is taken from a swapped page's `<head>`, so a tab left open keeps the old stylesheet and script until it's reloaded, after a deploy too.

## Middleware

`Site::layer` applies a tower layer (sessions, auth, compression) to every HTTP route, content pages and the 404 included. Later calls wrap earlier ones. It's HTTP only: the SSH frontend and `export` don't pass through it. Layers run after routing, so one that rewrites the URI (like `NormalizePath`) won't change which route matches.

Requests are already logged. A handler or layer can read the client's address with the `sherwood::ClientIp` extractor (see [deploying](/guide/deploying) for proxies). Compression, for example:

```rust
Site::new(&CONTENT).layer(tower_http::compression::CompressionLayer::new())
```
