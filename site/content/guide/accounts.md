---
title: Accounts
order: 7
---
# Accounts

Signing in by name and password, behind the `accounts` feature. Your site keeps its own `users` table, migrations and model, and writes their storage in its own SQL. Sherwood does the rest the same way for every site:

- checking passwords: argon2, at most 4 at a time, and as long for an unknown name;
- sessions and their cookie (`__Host-id`, 30 days of inactivity);
- `/login` and `/logout`, with logins limited to 5 a minute per client (and `/signup`, if you open sign-up);
- the guard on routes, and the signed-in account in your handlers;
- the nav's account line;
- the account commands.

Who may sign up, and what an account may see or change, stay your site's.

```toml
[dependencies]
sherwood = { version = "0.12", features = ["accounts"] }
tower-sessions-sqlx-store = { version = "0.16", features = ["postgres"] } # or "sqlite"
```

## Your table and model

Names are unique ignoring case. The hash is `password-auth`'s, which Sherwood makes.

```sql
-- Postgres
CREATE EXTENSION IF NOT EXISTS citext;
CREATE TABLE users (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    username CITEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL
);
-- SQLite: username TEXT NOT NULL UNIQUE COLLATE NOCASE
```

```rust
#[derive(Clone)]
pub struct User { id: i64, username: String, password_hash: String }

impl sherwood::accounts::Account for User {
    fn id(&self) -> i64 { self.id }
    fn name(&self) -> &str { &self.username }
    fn password_hash(&self) -> &str { &self.password_hash }
}
```

## Your store

Implement `Store` on a newtype around your pool: the trait is Sherwood's and the pool is sqlx's, so Rust's orphan rule keeps them from meeting on the pool itself. Each method is one query. `by_name` must ignore case, and `insert` must say `Taken` for a name already used in any case.

```rust
use sherwood::accounts::{Inserted, Store};

#[derive(Clone)]
pub struct Db(pub PgPool);

impl Store for Db {
    type Account = User;
    type Error = sqlx::Error;

    async fn by_id(&self, id: i64) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as!(User, "SELECT id, username::text AS \"username!\", password_hash FROM users WHERE id = $1", id)
            .fetch_optional(&self.0).await
    }
    async fn by_name(&self, name: &str) -> Result<Option<User>, sqlx::Error> { /* … WHERE username = $1::text::citext */ }
    async fn insert(&self, name: &str, hash: &str) -> Result<Inserted<User>, sqlx::Error> {
        match /* INSERT … RETURNING */ {
            Ok(user) => Ok(Inserted::Made(user)),
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => Ok(Inserted::Taken),
            Err(err) => Err(err),
        }
    }
    async fn set_password_hash(&self, name: &str, hash: &str) -> Result<bool, sqlx::Error> { /* UPDATE … rows_affected() > 0 */ }
}
```

`sherwood::testing::accounts_contract(&Db(pool))` checks your store against your real database. Run it in a test.

## Wiring it up

```rust
use sherwood::accounts::{Accounts, SignedIn, signed_in};

let sessions = PostgresStore::new(pool.clone());
sessions.migrate().await?;                         // its own table
Site::with_state(&CONTENT, pool.clone())
    .accounts(Accounts::new(Db(pool.clone()), sessions).home("/todos"))
    .route("/todos", signed_in(get(todos::show)))  // signed in only
    .route("/book", get(book::show))               // anyone
    .serve()
    .await?;

async fn show(SignedIn(user): SignedIn<User>) -> Response { /* user's own */ }
async fn book(user: Option<SignedIn<User>>) -> Response { /* signed in or not */ }
```

Name your own `User` type in `SignedIn<User>`. Any other type finds no one: a 401 on a `signed_in` route, or `None`.

Layers you add with `.layer` *before* `.accounts(…)` run inside it and see the account; layers added after it don't.

## Your own nav

The nav's account line is "Signed in as ada · Log out", or "Log in", with an "SSH keys" link when you link keys (`ssh_keys`) and "Sign up" when sign-up is open (`sign_up()`). To say something else, set your own `frame`, before or after `.accounts(…)`: it replaces the line, so it adds those links itself if you want them. It reads the account like this:

```rust
.frame(|req: FrameRequest<Pool>| async move {
    let who = req.extension::<Option<SignedIn<User>>>()?;
    Some(html! { @if let Some(SignedIn(user)) = who { "Signed in as " (user.username) /* … */ } })
})
```

When someone signed out opens a `signed_in` page, it goes to `/login` and comes back afterwards. A post goes back to the page it was posted from. htmx requests are sent to the login as a whole-page visit. Login takes a `next` only if it's a path on your site.

## Making accounts

With sign-up closed, make accounts with the commands `.accounts(…)` registers ([commands](/guide/routes#commands): your binary run with one does it and stops, rather than serving). The password is prompted for without echo, or read from standard input when piped, so it stays out of the shell's history:

```sh
mysite add-user ada                                  # prompts: Password:
read -rs pw && printf '%s' "$pw" | mysite add-user ada   # or piped
```

`.accounts(…)` takes the names `add-user` and `set-password`, so a site registering its own of either fails to load. On a server reached by `fly ssh console`, give the command a terminal so the prompt hides what's typed (`fly ssh console --pty -C "mysite add-user ada"`), or pipe the password in (`printf '%s' "$pw" | fly ssh console -C "mysite add-user ada"`); without either, nothing prompts and your own terminal echoes it.

`set-password NAME` changes a password and signs that account's sessions out.

For open sign-up, let anyone make an account:

```rust
.accounts(Accounts::new(Db(pool.clone()), sessions).home("/book").sign_up())
```

That serves `/signup`, Sherwood's form: it checks the name (3–30 letters, digits, `-` or `_`) and the password (8–1024 characters), stores the account, signs it in and sends it home, or shows the form again with the refused field marked. It's limited to 5 a minute per client, as logins are (each sign-up hashes a password, sharing the 4 slots logins use), and the nav offers "Sign up" beside "Log in".

With rules of your own (an invitation code, say), write your own route and use `SignUp`, which does the checking, storing and signing in; `Field::id()` names a refused field's input (`"username"`, `"password"`) for [`sherwood::form`](/guide/routes#form-errors). Rate-limit the route:

```rust
.route("/signup", get(sign_up_form).post(sign_up))
.rate_limit("/signup", 5)

async fn sign_up(sign_up: SignUp<Pool>, Form(form): Form<NewAccount>) -> Response {
    match sign_up.create(&form.name, &form.password).await {
        Ok(SignedUp::Made(_)) => Redirect::to("/book").into_response(),
        Ok(SignedUp::Refused { field, message }) => /* the form, Refusal { field: field.id(), message } marked */,
        Err(accounts::Error::Busy) => /* a 503: try again in a moment */,
        Err(err) => /* a 500 */,
    }
}
```

`/login`'s limit is Sherwood's: 5 a minute per client.

If signing in fails after the account is stored (the sessions' database down), the account stays: the visitor can log in once it's back.

## SSH keys

Over SSH, a visitor who proves they hold a key linked to an account is that account. Keep the keys in a table of your own, and implement `KeyStore` beside `Store`:

```sql
CREATE TABLE ssh_keys (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users ON DELETE CASCADE,
    key TEXT NOT NULL,                 -- SshKey::openssh(): the key itself, kept with its fingerprint
    fingerprint TEXT NOT NULL UNIQUE,  -- SshKey::fingerprint(): what's looked up
    added DATE NOT NULL DEFAULT CURRENT_DATE
);
```

```rust
use sherwood::SshKey;
use sherwood::accounts::{Inserted, Key, KeyStore};

impl KeyStore for Db {
    async fn by_fingerprint(&self, fingerprint: &str) -> Result<Option<User>, sqlx::Error> { /* JOIN users */ }
    async fn link_key(&self, account: i64, key: &SshKey) -> Result<Inserted<Key>, sqlx::Error> {
        /* INSERT key.openssh(), key.fingerprint(); a unique violation is Ok(Inserted::Taken) */
    }
    async fn keys(&self, account: i64) -> Result<Vec<Key>, sqlx::Error> {
        /* WHERE user_id ORDER BY id; each Key::new(id, fingerprint).added(label) */
    }
    async fn unlink_key(&self, account: i64, key: i64) -> Result<bool, sqlx::Error> { /* DELETE … WHERE id AND user_id */ }
}

let db = Db(pool.clone());
site.accounts(Accounts::new(db.clone(), sessions)).ssh_keys(db)
```

`sherwood::testing::keys_contract(&db)` checks it: each account sees and removes only its own keys.

### Linking a key

A key is linked by proving you hold it, never by pasting it: public keys are public (`github.com/NAME.keys`), so a pasted one proves nothing. Signed in on the web, an account's `/keys` page gives a one-time code (12 characters, for 10 minutes; a new one replaces it). Someone connected over SSH with a key that isn't linked sees `[l] link this key` on every screen (`[+]` where `l` is taken, and no offer on a screen using both). They type the code, and that key is linked to the code's account. The session is then signed in as that account straight away. The prompt names the key's fingerprint: with several keys in an agent, the first one the server verifies is offered, so connect with `ssh -i ~/.ssh/that_key -o IdentitiesOnly=yes` to choose. Five wrong codes end the offer for that connection, logged with the connecting address (a proxy's, behind one, as on Fly: ROADMAP's step 6).

A site with its own SSH layout (`Site::ssh_layout`) gets every key, so it doesn't offer linking.

Linking a key over SSH isn't ready for a live site yet: reconnecting to guess codes is only logged, not stopped ([#59](https://github.com/thombruce/sherwood/issues/59)). Until that's settled, keep SSH anonymous on deployed sites.

The codes are kept in memory, so the web request and the SSH connection have to reach the same process. That means one machine per app for now.

Screens and actions get the account as `ctx.account::<User>()`, your own model (the type itself, not `Arc<User>`), and its name as `ctx.user`. `Action::signed_in()` offers an action only to them. `/keys` lists an account's keys, with Remove, and gives the code. The nav's account line links it. An open SSH session keeps its account until it disconnects, even if its key is removed meanwhile.

## Testing

`sherwood::testing::sign_in(&app, "ada", password)` logs in through the form and returns the session's `Cookie` header, to add to the requests that follow.

Over SSH, `sherwood::testing::screen_context(state, site.load()?, Some(account))` is a `ScreenContext` as a visitor signed in by a linked key gets one (`None` for an anonymous visitor), so a test can call your screen and action functions as SSH would. It needs the `accounts` feature as well as `testing`:

```rust
use sherwood::testing::screen_context;

let content = site.load()?;
let anonymous = screen_context(pool.clone(), content.clone(), None::<User>);
assert_eq!(todos_screen(anonymous).await?.to_string(), SIGN_IN);
let ada = screen_context(pool, content, Some(ada_user));
assert!(todos_screen(ada).await?.to_string().contains("Milk"));
```

`sherwood::testing::screen(&site, "/todos", ctx)` and `act(&site, "/todos", 'x', ctx, "17")` run what your site registered at that path and on that key, as a visitor would. That tests the wiring too: which function each key runs, and that a `signed_in()` action isn't offered to an anonymous visitor.
