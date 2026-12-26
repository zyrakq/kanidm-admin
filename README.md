# Kanidm Admin

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![Kanidm](https://img.shields.io/badge/works%20with-Kanidm%201.11%E2%80%931.13-orange)

A modern web-based administration console for
[Kanidm](https://github.com/kanidm/kanidm) — a simple, secure and fast
identity management platform (identity provider) written in Rust.

Kanidm Admin talks to a Kanidm server through its HTTP API and provides a
clean, responsive UI for day-to-day identity administration: people, groups,
service accounts, OAuth2 clients and more.

> **Note:** Kanidm Admin is an independent companion project and is not part
> of the upstream [Kanidm](https://github.com/kanidm/kanidm) codebase. For
> server installation, configuration and general documentation, see the
> official [Kanidm book](https://kanidm.github.io/kanidm/stable/).

## Documentation

- [Customization](docs/customization.md) — logo/favicon overrides and
  light/dark theme variants
- [Running in containers](docs/containers.md) — Docker Compose, the dev
  testcontainer chain, image build variants and releases

## Screenshots

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/login-dark.png">
    <img src="docs/screenshots/login-light.png" alt="Sign-in page">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/persons-dark.png">
    <img src="docs/screenshots/persons-light.png" alt="Persons list with search, bulk selection and delete">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/person-detail-dark.png">
    <img src="docs/screenshots/person-detail-light.png" alt="Person details page">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/groups-dark.png">
    <img src="docs/screenshots/groups-light.png" alt="Groups list">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/oauth2-dark.png">
    <img src="docs/screenshots/oauth2-light.png" alt="OAuth2 resource servers list">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/system-dark.png">
    <img src="docs/screenshots/system-light.png" alt="System settings page">
  </picture>
</p>

<p>
  The full set — including light and dark variants of every page, detail
  views and mobile layouts — lives in
  <a href="docs/screenshots/">docs/screenshots/</a>.
</p>

## Features

- **Persons** — search, create, edit and delete people and their attributes
- **Groups** — group management and membership
- **Service Accounts** — manage machine/service identities
- **OAuth2** — configure OAuth2 resource servers and clients
- **Applications, system settings, messages** — further admin sections
- **Sync & recycle bin** — sync state overview and soft-deleted entry recovery
- **Session auth** — password sign-in with an HttpOnly session cookie
  (Kanidm JWS) and privilege step-up (re-authentication) for write actions
- **Secure proxying** — the Rust backend proxies Kanidm API calls on behalf
  of the authenticated session; no direct browser-to-Kanidm traffic, and
  Kanidm ACLs remain the sole authorization authority
- **Light & dark themes** — with flash-free theme initialization
- **Internationalization** — English, Russian, Spanish, Simplified Chinese
- **Version compatibility indicator** — footer status dot and banner when the
  connected Kanidm server version drifts outside the supported band
- **Single-binary deployment** — release builds embed the compiled SPA
  (`rust-embed`); production ships one static binary

## Tech Stack

| Layer     | Technology                                        |
| --------- | ------------------------------------------------- |
| Backend   | Rust, Axum, Tokio, tower-http, `kanidm_client`    |
| Frontend  | TypeScript, Lit 3, Vite                           |
| Auth      | Kanidm password login, session cookies, step-up   |

## Requirements

- **Rust** (stable, recent) — backend and release builds
- **Bun** — frontend toolchain for local builds and the dev loop
- **Kanidm server** reachable over **https** — `[kanidm] url` is validated
  at startup and must use the `https://` scheme (the password and bearer
  token are sent to that origin)
- **Docker** *(optional)* — for the bundled development Kanidm container and
  the production image

## Quick Start

### Development

```bash
git clone https://github.com/zyrakq/kanidm-admin.git
cd kanidm-admin
cargo run            # server starts at http://localhost:4000
```

In development mode the app can run an **ephemeral Kanidm container**
(`kanidm/server:1.11.2` via Docker, within the supported server band),
provision it and recover the built-in admin credentials — no pre-existing
Kanidm server needed. The generated credentials are logged at `debug` level
(run with `RUST_LOG=debug` to see them; they are not printed at the default
`info` filter).
The containers are **opt-in**: they start only when the
`[testcontainer]` master switch is enabled (see
[Running in containers](docs/containers.md#dev-testcontainers)).
Frontend source edits trigger a rebuild (`bun watch`) and are served live.

To develop against an existing Kanidm instance instead:

```toml
# app/appsettings.toml (or a local overlay)
[kanidm]
url = "https://idm.example.com"

[testcontainer.kanidm]
enabled = false
```

### Production build

```bash
cargo build --release    # SPA is compiled and embedded into the binary
```

### Docker

```bash
docker compose up -d     # builds the image and serves on port 4000
```

Running the app itself as a container — with or without the dev
testcontainer chain — plus image build variants and releases are
covered in [Running in containers](docs/containers.md).

## Configuration

Settings are layered TOML files: `app/appsettings.toml` (base), then
`app/appsettings.{APP_ENV}.toml` (`APP_ENV` defaults to `development`).

| Setting                 | Default                        | Description                                     |
| ----------------------- | ------------------------------ | ----------------------------------------------- |
| `server.address`        | `0.0.0.0:4000`                 | HTTP bind address (plain HTTP — see Security)   |
| `frontend.serve_from`   | `disk` (dev) / `embedded` (prod) | Serve the SPA from disk or the embedded assets |
| `frontend.watch`        | `false`                        | `bun watch` live rebuild (development)          |
| `kanidm.url`            | `https://localhost:8443`       | Kanidm server URL — **must be https**, validated at startup |

The `testcontainer.*` settings are documented in
[Running in containers](docs/containers.md#settings), the
`customization.*` settings in
[Customization](docs/customization.md#configuration).

## Security

A full code audit and its remediation record live in
[SECURITY_AUDIT.md](SECURITY_AUDIT.md) — all 30 findings are addressed on
the `security/audit-remediation` branch, including the accepted residual
advisories listed there.

- **Trust model (KA-22):** Kanidm ACLs are the **sole authorization
  authority**. The app has no server-side admin group; the SPA's section
  gating is cosmetic. Any Kanidm account that can authenticate reaches the
  proxy under its path allowlist, and every proxied call re-attaches the
  user's own bearer token so Kanidm enforces what that account may do.
  Restrict what operators can do with Kanidm ACPs.
- **Sessions:** Kanidm password login stores the raw Kanidm JWS in the
  cookie `__Host-kadmin_session` (`HttpOnly; Secure; SameSite=Strict;
  Path=/`, no `Domain`), with strict cookie parsing (duplicate, empty or
  bad-charset values rejected). `GET /api/auth/session` re-validates the
  token with Kanidm (`whoami`) — `401` on a rejected token, `502` when
  Kanidm is unreachable. Logout only clears local state after the server
  succeeds.
- **CSRF:** mutating requests carrying `Origin` must match `Host` (or the
  first `X-Forwarded-Host`), and `Sec-Fetch-Site`, when present, must be
  `same-origin`/`none`. Requests with neither header (non-browser clients)
  pass. Reverse proxies that rewrite `Host` must preserve it or set
  `X-Forwarded-Host`.
- **Rate limiting:** login is limited to 20 attempts/min per client IP and
  10/min per normalized username; re-auth to 20/min per IP and 20/min per
  user id. Exceeding a limit returns `429 too_many_requests` with
  `Retry-After`. The limiter is in-memory per process.
- **Proxy hardening:** the upstream target is parsed and normalized
  *before* the allowlist (dot-segment traversal, `//`, backslash, control
  chars and `%2f`/`%5c` rejected), and the normalized path+query is what is
  forwarded. Upstream redirects are not followed. Caps: 32 MiB response,
  200 chars of upstream error text, 10 MB request body, 60 s request
  timeout, 256 concurrent requests. The write-window precheck covers
  POST/PUT/PATCH/DELETE and the state-changing `GET` actions
  (`_credential/_update_intent`, `_message/_send_test`); it is advisory,
  because Kanidm re-enforces ACLs on every call.
- **HTTP security headers:** every response carries CSP (with a SHA-256
  hash allow-listing the inline anti-FART theme script; the app entry is
  the external module `app/ui/src/main.ts`), `X-Content-Type-Options:
  nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`,
  `Permissions-Policy` and HSTS (`max-age=31536000`). `/customization/*`
  responses additionally get a sandbox CSP
  (`default-src 'none'; style-src 'unsafe-inline'; sandbox`).
- **Customization uploads:** SVG uploads go through a parser-based
  allow-list sanitizer (DOCTYPE/DTD rejected, SVG namespace and
  allow-listed elements/attributes only, restricted `href`, comments/PIs
  dropped, canonical output); PNG uploads require PNG magic bytes. All
  mutating customization routes require a session and a live write window;
  the page is off by default (`customization.page.enabled = false`).
- **TLS:** the app serves **plain HTTP** and the session cookie is
  `Secure`. Terminate TLS at a reverse proxy in front of it; binding to a
  non-loopback address logs a plain-HTTP warning at startup. The Kanidm
  URL must be https (validated at startup), and `[kanidm] verify_ca = false`
  logs a warning because it disables chain and hostname verification.
- **Container:** the production image runs as unprivileged uid/gid `10001`
  (`USER 10001:10001`); only the dev-only testcontainers compose override
  runs as root with the host Docker socket (root-equivalent access, local
  dev only).
- **Advisory scanning:** `.github/workflows/security.yml` runs `cargo
  audit` and `bun audit` on push, pull request, a weekly schedule and
  manual dispatch. Both report 0 vulnerabilities on the current lockfiles;
  accepted informational advisories (build-time `gix`/`heapless`,
  unmaintained `chrono`/`astral-tokio-tar`) are listed in
  [SECURITY_AUDIT.md](SECURITY_AUDIT.md#residual-advisories-and-accepted-risks).

## Kanidm Compatibility

Kanidm Admin builds against **`kanidm_client` 1.12.4** (the version pinned in
`Cargo.toml`) and advertises server band **1.11 – 1.13** — same major,
minor within ±1. The server must be reached over https (`kanidm.url` is
validated at startup). When the connected server drifts outside the band,
the UI shows an amber or red banner and footer indicator; it stays usable
either way.

## Related Projects

- [Kanidm](https://github.com/kanidm/kanidm) — the identity provider this
  tool administers
- [Kanidm book](https://kanidm.github.io/kanidm/stable/) — official server
  documentation

## License

Distributed under the [MIT License](LICENSE).
Kanidm itself is licensed under the
[MPL-2.0](https://github.com/kanidm/kanidm/blob/master/LICENSE.md).
