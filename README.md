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

- [Authentication and authorization](docs/authentication.md) — Kanidm OIDC
  sign-in, the admin-group gate, the API-token model, operator setup and
  configuration reference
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
- **Session auth** — Kanidm OIDC sign-in (Authorization Code + PKCE S256,
  confidential client) with an opaque HttpOnly session cookie; no app-side
  password form, and no Kanidm password ever reaches the app. Write actions
  require a recent Kanidm authentication (step-up via `prompt=login`)
- **Admin role gate** — sign-in is limited to members of configured Kanidm
  admin groups (default `idm_admins`) checked from the ID token at login and
  every refresh; non-members are refused
- **Secure proxying** — the Rust backend proxies Kanidm API calls for the
  authenticated session with a server-side service-account API token (the
  OIDC access token is not accepted by Kanidm's `/v1` API yet); no direct
  browser-to-Kanidm traffic, and the session cookie is never sent upstream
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
| Auth      | Kanidm OIDC (Authorization Code + PKCE S256), server-side sessions, step-up |

## Requirements

- **Rust** (stable, recent) — backend and release builds
- **Bun** — frontend toolchain for local builds and the dev loop
- **Kanidm server** reachable over **https** — `[kanidm] url` is validated
  at startup and must use the `https://` scheme (the API token, OIDC client
  secret and OIDC tokens are sent to that origin)
- **A Kanidm OAuth2/OIDC client and a service-account API token** — required
  at startup (the dev container chain provisions them automatically); see
  [Authentication and authorization](docs/authentication.md#operator-setup)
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
The dev chain also **provisions sign-in**: it creates the confidential OAuth2
client `kanidm-admin` (redirect
`http://localhost:4000/api/auth/oidc/callback`), the `idm_admins` scope map
and a `kanidm-admin-api` service account with a read-write API token, and
injects them into the runtime settings. Sign-in goes through **Kanidm's own
login page**: open `http://localhost:4000`, click **Sign in with Kanidm** and
use the recovered dev credentials. The app has no password form. The dev
`idm_admin` account signs in with a recovered generated password, which
Kanidm cannot use for step-up re-authentication (`prompt=login` answers
`SessionMayNotReauth`); the dev overlays therefore set the maximum write
window, `[oidc] write_window_secs = 3600` (base default 600), so the built-in
account works without step-up — production should use a real account with
MFA/password for full step-up testing (see
[Authentication and authorization](docs/authentication.md#dev-container-mode)).
The containers are **opt-in**: they start only when the
`[testcontainer]` master switch is enabled (see
[Running in containers](docs/containers.md#dev-testcontainers)).
Frontend source edits trigger a rebuild (`bun watch`) and are served live.

To develop against an existing Kanidm instance instead, register the OAuth2
client and service account as described in
[Authentication and authorization](docs/authentication.md#operator-setup) and
configure the connection:

```toml
# app/appsettings.local.toml (gitignored) or a local overlay
[kanidm]
url = "https://idm.example.com"
api_token = "..."            # or APP_KANIDM__API_TOKEN

[oidc]
client_id = "kanidm-admin"
client_secret = "..."        # or APP_OIDC__CLIENT_SECRET
redirect_uri = "https://kanidm-admin.example.com/api/auth/oidc/callback"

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
`app/appsettings.{APP_ENV}.toml` (`APP_ENV` defaults to `development`),
`app/appsettings.local.toml` (gitignored personal overrides) and `APP_*`
environment variables (`APP_SERVER__ADDRESS` style; list-valued keys are
comma-separated, e.g. `APP_OIDC__ADMIN_GROUPS=idm_admins,ops_admins`).

| Setting                   | Default                           | Description                                     |
| ------------------------- | --------------------------------- | ----------------------------------------------- |
| `server.address`          | `0.0.0.0:4000`                    | HTTP bind address (plain HTTP — see Security)   |
| `frontend.serve_from`     | `disk` (dev) / `embedded` (prod)  | Serve the SPA from disk or the embedded assets |
| `frontend.watch`          | `false`                           | `bun watch` live rebuild (development)          |
| `kanidm.url`              | `https://localhost:8443`          | Kanidm server URL — **must be https**, validated at startup |
| `kanidm.api_token`        | `""` (required)                   | Service-account API token for Kanidm `/v1` calls — secret; env `APP_KANIDM__API_TOKEN` |
| `oidc.client_id`          | `""` (required)                   | Kanidm OAuth2 client name (must match the Kanidm client) |
| `oidc.client_secret`      | `""` (required)                   | Confidential client secret — secret; env `APP_OIDC__CLIENT_SECRET` |
| `oidc.redirect_uri`       | `""` (required)                   | Callback URL, `https://<app-host>/api/auth/oidc/callback` (loopback HTTP allowed in dev) |
| `oidc.admin_groups`       | `["idm_admins"]`                  | Bare Kanidm group names allowed to sign in (case-insensitive); checked from the ID token `groups` claim |
| `oidc.scopes`             | `["openid", "profile", "groups_name"]` | Requested scopes — must contain `openid` and `groups_name` |
| `oidc.write_window_secs`  | `600`                             | Recent-authentication window for writes (1–3600) — `min(auth_time, now) + window` |
| `oidc.session_max_age_secs` | `43200`                         | Absolute session cap (≥ `write_window_secs`, ≤ 604800) |

The OIDC and API-token settings are required at startup outside dev
testcontainer mode; the dev chain provisions them. Key-by-key validation and
operator setup are in
[Authentication and authorization](docs/authentication.md#configuration-reference).
The `testcontainer.*` settings are documented in
[Running in containers](docs/containers.md#settings), the
`customization.*` settings in
[Customization](docs/customization.md#configuration).

## Security

A full code audit and its remediation record live in
[SECURITY_AUDIT.md](SECURITY_AUDIT.md) — all 30 findings are addressed on
the `security/audit-remediation` branch, including the accepted residual
advisories listed there. The Kanidm OIDC sign-in follow-up (with its own
security review and residual risks) is recorded in the same document under
`feature/oidc-auth`.

- **Authentication (OIDC):** sign-in is Kanidm OIDC — Authorization Code +
  PKCE S256 against a confidential OAuth2 client, endpoints from discovery,
  ID-token JWS verified (ES256; `iss`/`aud`/`exp`/`iat`/`nonce`/`azp`).
  The app has no password form and never receives a Kanidm password; the
  OIDC state, nonce and PKCE verifier stay server-side, and `return_to` is
  restricted to safe local paths. See
  [Authentication and authorization](docs/authentication.md).
- **Authorization and trust model:** sign-in is gated on membership in
  `[oidc] admin_groups` (default `idm_admins`), read from the ID token
  `groups` claim at login and on every refresh; non-members are refused.
  The Kanidm-side scope map is the primary gate and the app-side group check
  is defense in depth for broader scope maps or mid-session group changes.
  Kanidm's `/v1` API does not accept OAuth2 access tokens
  ([kanidm#2544](https://github.com/kanidm/kanidm/issues/2544)), so proxied
  calls authenticate with the server-side service-account API token
  `[kanidm] api_token`: the effective Kanidm privileges are that service
  account's, so use a dedicated least-privilege account (normally in
  `idm_admins` for the full console). This replaces the earlier KA-22 model
  in which every call re-attached the user's own Kanidm bearer token and
  Kanidm ACLs were the sole authority; per-user ACL separation is not
  enforced by the proxy today.
- **Sessions and secrets:** the browser holds only an opaque session id in
  `__Host-kadmin_session` (`HttpOnly; Secure; SameSite=Strict; Path=/`, no
  `Domain`; strict parsing rejects duplicate, empty or bad-charset values).
  The in-memory session store keeps identity, groups and the refresh token
  server-side; the ID token is renewed with the refresh grant and re-checked
  against the admin gate, with an absolute cap (`session_max_age_secs`,
  default 12 h). A restart signs users out; multiple replicas need shared
  state or sticky sessions. The API token and client secret are server-side
  only, redacted in debug output and never in responses, logs or redirect
  URLs; no OIDC token (ID, access or refresh) is returned in an API response,
  and the session cookie is never sent upstream. `401 session_expired`
  clears the cookie; logout removes the current app session, best-effort
  revokes its refresh token at Kanidm and clears the cookie (it does not
  end the Kanidm SSO session or other browsers' sessions). A step-up or
  re-login in the same browser replaces the prior server-side session: the
  old session id is removed and only the new session remains.
- **Step-up:** writes require a recent authentication
  (`min(auth_time, now) + [oidc] write_window_secs`, default 600 s — a
  provider clock ahead of the app cannot extend the window, and a missing
  `auth_time` means no write window until step-up). Past the window the
  API answers `403 reauth_required` and the SPA re-authenticates with
  Kanidm (`prompt=login`) in a popup or full redirect before retrying. A
  failed popup step-up lands on `/reauth-complete?error=<code>`; a failed
  non-popup flow (normal sign-in or the blocked-popup fallback) lands on
  `/?login_error=<code>`. Step-up needs a
  reauth-capable Kanidm session (user-set password/TOTP/passkey);
  built-in accounts signed in with a generated/recovered password cannot
  re-authenticate.
- **CSRF:** mutating requests carrying `Origin` must match `Host` (or the
  first `X-Forwarded-Host`), and `Sec-Fetch-Site`, when present, must be
  `same-origin`/`none`. Requests with neither header (non-browser clients)
  pass. Reverse proxies that rewrite `Host` must preserve it or set
  `X-Forwarded-Host`.
- **Rate limiting:** per-IP sliding-window limits cover the OIDC entry
  points: `/api/auth/login` 30 per 60 s, `/api/auth/reauth` 30 per 60 s and
  `/api/auth/oidc/callback` 60 per 60 s. Exceeding a limit returns
  `429 too_many_requests` with `Retry-After`. The limiter keys on the
  **direct peer address** (no `X-Forwarded-For` trust), so behind a
  TLS-terminating reverse proxy all clients share one bucket — size and plan
  accordingly. A 429 on the callback leaves the OIDC state cookie in place so
  the flow can be retried. The limiter is in-memory per process.
- **Proxy hardening:** the upstream target is parsed and normalized
  *before* the allowlist (dot-segment traversal, `//`, backslash, control
  chars and `%2f`/`%5c` rejected), and the normalized path+query is what is
  forwarded. Upstream redirects are not followed. Caps: 32 MiB response,
  200 chars of upstream error text, 10 MB request body, 60 s request
  timeout, 256 concurrent requests. The write-window precheck covers
  POST/PUT/PATCH/DELETE and the state-changing `GET` actions
  (`_credential/_update_intent`, `_message/_send_test`); it is enforced by
  the app before any upstream call, and Kanidm then enforces the service
  account's ACLs on the forwarded call.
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
