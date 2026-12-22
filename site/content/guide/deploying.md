---
title: Deploying
order: 4
---
# Deploying

## As a server

`Site::serve` runs HTTP on `$PORT` (default 3000) and SSH on `$SSH_PORT` (default 2222) until SIGTERM or Ctrl+C. Map the host's port 22 to `$SSH_PORT` to offer `ssh your.domain`.

Set `$SSH_HOST_KEY` to an OpenSSH-format private key in production so the host fingerprint stays stable. Without it, an ephemeral key is generated on each start and returning visitors see a host-key warning.

Requests to `www.` are redirected to the apex domain.

Logs go to stderr, filtered by `$RUST_LOG` (default `info`): startup, one line per HTTP request, and warnings. `RUST_LOG=info,tower_http=warn` drops the request lines. Install your own `tracing` subscriber before calling `serve` or `export` to replace the default.

## As static files

A site with no [dynamic routes](/guide/routes) can be exported instead:

```rust
use std::path::Path;

Site::new(&CONTENT).export(Path::new("_site"))?;
```

Each page becomes `<path>/index.html`, alongside `style.css` and a `404.html`. Pages link the stylesheet with a fingerprint (`/style.css?v=…`) that changes whenever the CSS does; static hosts ignore the query, but browsers treat each version as a new file, so nobody sees a stale one. Links are root-relative, so serve the output at a domain's root, not a sub-path. You lose the SSH frontend, but any static host will do.

These docs are exported this way and published to GitHub Pages; see the [site's source](https://github.com/thombruce/sherwood/tree/main/site).
