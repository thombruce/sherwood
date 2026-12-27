---
title: Deploying
order: 5
---
# Deploying

## As a server

`Site::serve` runs HTTP on `$PORT` (default 3000) and SSH on `$SSH_PORT` (default 2222) until SIGTERM or Ctrl+C. Map the host's port 22 to `$SSH_PORT` to offer `ssh your.domain`.

Set `$SSH_HOST_KEY` to an OpenSSH-format private key in production so the host fingerprint stays stable. Without it, an ephemeral key is generated on each start and returning visitors see a host-key warning.

SSH and HTTP share one process, so SSH is bounded to keep it from crowding out the site: at most 32 connections at once (more are refused), each must sign in within 30 seconds or it's closed (anonymous visitors are signed in at once), and a terminal is drawn at most 300×100. A signed-in session closes after 10 minutes with no traffic at all. There's no per-client cap yet (behind a proxy, every SSH client shares the proxy's address), so 32 visitors holding sessions open fill the cap and keep anyone else out of SSH until they leave; HTTP is unaffected.

Requests to `www.` are redirected to the apex domain.

Logs go to stderr, filtered by `$RUST_LOG` (default `info`): startup, one line per HTTP request, and warnings. `RUST_LOG=info,tower_http=warn` drops the request lines. Install your own `tracing` subscriber before calling `serve` or `export` to replace the default.

Behind a proxy that puts the client's address in a header, set `$TRUSTED_PROXY_HEADER` to that header (`Fly-Client-IP` on Fly.io) so request logs and `sherwood::ClientIp` see the real client rather than the proxy. Set it only if every request comes through that proxy: on a server reachable directly, anyone could forge the header. Unset, the connection's own address is used. The header's last value is taken, which is right for exactly one proxy; prefer a single-value header like `Fly-Client-IP` over `X-Forwarded-For` (on Fly, its last entry is the app's own address).

HTTP requests are rate-limited per client: `$RATE_LIMIT` a minute, sustained, after a burst of as many (default 600; `off` disables). A client over it gets `429 Too Many Requests` with a `Retry-After`. Clients are told apart by address (IPv6 by /64), and only public addresses are limited: a private, loopback or CGNAT address is a proxy or your own machine. So behind a proxy, set `$TRUSTED_PROXY_HEADER`; without it nothing is limited, and the server logs a warning once.

## As static files

A site with no [dynamic routes](/guide/routes) can be exported instead:

```rust
use std::path::Path;

Site::new(&CONTENT).export(Path::new("_site"))?;
```

Each page becomes `<path>/index.html`, alongside `style.css`, the site's assets under `assets/`, and a `404.html`. Pages link the stylesheet with a fingerprint (`/style.css?v=…`) that changes whenever the CSS does; static hosts ignore the query, but browsers treat each version as a new file, so nobody sees a stale one. Links are root-relative, so serve the output at a domain's root, not a sub-path. You lose the SSH frontend, but any static host will do.

These docs are exported this way and published to GitHub Pages; see the [site's source](https://github.com/thombruce/sherwood/tree/main/site).
