# Architecture

## Overview

**kanidm-admin** is a full-stack web application for administering a
[Kanidm](https://github.com/kanidm/kanidm) identity provider. It consists of
a Rust/Axum backend that authenticates users against Kanidm, owns their
session in an HttpOnly cookie and reverse-proxies Kanidm API calls, plus a
TypeScript/Lit SPA frontend served by that same backend.

## Tech Stack

| Layer | Technology |
|---|---|
| Backend | Rust, Axum 0.8, Tokio, tower-http, `kanidm_client` 1.12.4, `roxmltree` (SVG sanitizer) |
| Frontend | TypeScript, Lit 3, Vite 7, `@lit/localize`, `@lit-labs/router` |
| Package manager | Bun (frontend), Cargo with `--locked` (backend) |
| Auth | Kanidm password login → raw Kanidm JWS in the `__Host-kadmin_session` cookie → `whoami`-verified session → step-up write window |

## Directory Structure

```
kanidm-admin/
├── app/
│   ├── build.rs            # Compile-time frontend build (bun install --frozen-lockfile + build)
│   ├── Cargo.toml           # Rust package manifest (features: customization, testcontainer)
│   ├── appsettings*.toml    # Layered runtime configuration (base / env / local overlays)
│   ├── src/
│   │   ├── main.rs          # Entry point — bootstrap, config, router wiring, security layers
│   │   ├── settings.rs      # Settings module root (declares settings/ sections)
│   │   ├── settings/        # loader.rs, server.rs, frontend.rs, kanidm.rs,
│   │   │                    #   customization.rs, testcontainer.rs, tests.rs
│   │   ├── frontend.rs      # Serving-mode validation + bun watch (FrontendHandle)
│   │   ├── frontend_assets.rs # rust-embed container over ui/dist
│   │   ├── preflight.rs     # CLI dependency checks (e.g. `bun`)
│   │   ├── logging.rs       # env_logger/tracing init
│   │   ├── routes.rs        # API handlers, JSON 404 for unknown /api/*, disk/embedded SPA fallbacks
│   │   ├── security.rs      # Response security headers + CSP + CSRF middleware
│   │   ├── status.rs        # GET /api/status — Kanidm probe, cache, version-band resolution
│   │   ├── auth/            # Session subsystem
│   │   │   ├── mod.rs       #   AppState (auth ops + forwarder + rate limiter)
│   │   │   ├── cookie.rs    #   __Host-kadmin_session build/parse (strict)
│   │   │   ├── token.rs     #   JWS payload decode, expiry, write window (advisory)
│   │   │   ├── ops.rs       #   KanidmAuthOps trait over kanidm_client
│   │   │   ├── handlers.rs  #   /api/auth/{login,session,logout,reauth}
│   │   │   ├── profile.rs   #   /api/auth/profile (whoami + groups)
│   │   │   ├── ratelimit.rs #   Per-IP / per-account sliding-window limiter
│   │   │   ├── error.rs     #   Uniform JSON error envelope
│   │   │   └── known_groups.rs # Builtin group UUID → name table for /api/auth/profile
│   │   ├── proxy/           # Kanidm API reverse proxy
│   │   │   ├── handler.rs   #   /api/kanidm/{*path} pipeline
│   │   │   ├── allowlist.rs #   Target normalization + path/method allowlist
│   │   │   ├── forwarder.rs #   reqwest client (no redirects, response cap)
│   │   │   ├── error_map.rs #   Upstream error → envelope (text capped 200 chars)
│   │   │   ├── bulk.rs      #   /api/bulk-delete (auth, caps, sequential DELETEs)
│   │   │   └── integration.rs # Docker-gated integration tests
│   │   ├── customization/   # feature `customization`
│   │   │   ├── handlers.rs  #   serving router (public) + management router (auth + write window)
│   │   │   ├── store.rs     #   filesystem store (mutex, temp files, symlink guards, PNG magic)
│   │   │   └── sanitize.rs  #   roxmltree allow-list SVG sanitizer
│   │   └── testcontainer/   # feature `testcontainer` — ephemeral dev Kanidm/mail chain
│   └── ui/                  # TypeScript SPA
│       ├── index.html       # HTML entry point (inline anti-FART theme script)
│       ├── src/
│       │   ├── main.ts      # Vite entry module (urlpattern polyfill + app-component)
│       │   ├── app-component.ts   # Root Lit component and route table (guards)
│       │   ├── index.css          # Global CSS entry point
│       │   ├── assets/            # SVG logos (light/dark)
│       │   ├── features/          # Feature modules (self-contained)
│       │   │   ├── auth/          # Login form, session indicator, reauth modal, AuthService
│       │   │   ├── customization/ # /design page, slot cards, theme variant controls
│       │   │   ├── theme/         # Light/dark theme switching, favicon, theme override loader
│       │   │   ├── localization/  # i18n (en, ru, es, zh-Hans)
│       │   │   ├── notifications/ # Toast + modal notifications
│       │   │   └── persons, groups, service-accounts, oauth2, applications,
│       │   │       domain, system, messages, sync, recycle-bin
│       │   ├── pages/             # welcome-page, admin-overview-page, no-access-page
│       │   └── shared/            # components, services (http-client, router, status, bulk-delete),
│       │                          # access (section-access.ts), types
│       ├── xliff/           # Translation source files (ru, es, zh-Hans)
│       ├── vite.config.ts
│       ├── tsconfig.json
│       ├── lit-localize.json
│       └── package.json
├── Cargo.toml               # Workspace manifest (kanidm_client / kanidm_proto 1.12.4)
├── Dockerfile               # Digest-pinned multi-stage build, non-root runtime (uid/gid 10001)
├── docker-compose.yml       # Plain local compose
└── docker-compose.testcontainers.yml # Dev-only override: test container chain + Docker socket (root)
```

The upstream Kanidm source is not vendored in this checkout; the
[Kanidm repository](https://github.com/kanidm/kanidm) and
[book](https://kanidm.github.io/kanidm/stable/) are the reference for
server API contracts and behavior.

## Core Components

### Backend (`app/src/`)

Modular Axum server. `main.rs` is thin orchestration — business logic lives
in dedicated modules:

| Module | Responsibility |
|---|---|
| `main.rs` | Bootstrap, load config, validate Kanidm URL, wire state/routers/layers, start server |
| `build.rs` | Compile-time frontend build (`bun install --frozen-lockfile` if stale, `bun run build`, skip flag) |
| `settings.rs` + `settings/` | Layered TOML configuration (`Settings::load()` in `loader.rs`); validates `APP_ENV`; requires an `https` `[kanidm] url` |
| `frontend.rs` | Serving-mode validation, `bun watch`, `FrontendHandle` |
| `frontend_assets.rs` | rust-embed asset container over `ui/dist` |
| `preflight.rs` | CLI dependency checks (currently: `bun`) |
| `logging.rs` | Tracing filter + `env_logger` init |
| `routes.rs` | Auth/status API routes, JSON 404 for unknown `/api/*`, disk/embedded SPA fallbacks |
| `security.rs` | Outermost middleware: CSP + security headers on every response, Origin/`Sec-Fetch-Site` CSRF check on mutating requests, sandbox CSP on `/customization/*` |
| `status.rs` | `GET /api/status` — cached, non-redirecting Kanidm probe + version-state/band resolution; `kanidmUrl` only for callers with a valid session |
| `auth/*` | Password login, cookie handling, JWS payload decode, whoami-verified session endpoint, profile, step-up reauth, logout, rate limiting |
| `proxy/*` | Authenticated reverse proxy to Kanidm: normalized allowlist, write-window precheck, forwarding, error mapping, bulk delete |
| `customization/*` | Feature-gated branding/theme subsystem: public serving + manifest, authenticated management routes, SVG sanitizer, filesystem store |
| `testcontainer/*` | Feature-gated ephemeral dev chain (Kanidm, mail sender, Mailpit) over Docker |

`main.rs` sequence:

1. Load `.env` (dotenvy), init tracing/logging
2. Load settings (`Settings::load()`; `APP_ENV` defaults to `development` and is validated as `[A-Za-z0-9_-]{1,64}`)
3. Start frontend (`frontend::start`): validate serving mode, optionally spawn `bun watch`
4. With the `testcontainer` feature, optionally start the dev container chain and take its `[kanidm]` settings; otherwise use the configured settings
5. Validate `[kanidm] url` (must be `https`; startup error otherwise); warn if `verify_ca = false`
6. Build `AppState` (auth ops + forwarder + rate limiter), the status probe, and (feature-gated) the customization store
7. Bind a `TcpListener` on `settings.server.address`; warn when a non-loopback address is bound over plain HTTP
8. Build the router: API routes + customization serving router (and management router when `customization.page.enabled`), then mount the SPA fallback (disk `ServeDir` or embedded handler)
9. Install layers: 60 s request timeout (→ 408), 256 concurrent requests, then the security middleware outermost
10. Serve via `axum::serve` with `ConnectInfo` (the rate limiter keys on the peer address)

### Frontend Features

Each feature is self-contained under `src/features/<name>/` with
`components/`, `services/`, `types/` and an `index.ts` public API.

#### `auth`

- **`AuthService`** — app-level session state; talks to `/api/auth/login`,
  `/api/auth/session`, `/api/auth/profile`, `/api/auth/reauth` and
  `/api/auth/logout`. Exposes `withStepUp()` which opens the reauth modal
  on `403 reauth_required` and retries the wrapped write. `signOut()` only
  resets local state after the server logout succeeds (a 401 counts as
  already signed out); a failed logout propagates so the UI stays signed in.
- **`<login-form>`** — username/password sign-in form on the welcome page
- **`<reauth-modal>`** — step-up re-authentication prompt (password)
- **`<session-indicator>`** — signed-in user + sign-out control
- The raw Kanidm JWS never reaches JavaScript state: it lives only in the
  `HttpOnly` cookie and the backend's response bodies carry derived JSON
  (`user`, `sessionExpiresAt`, `writeUntil`).

#### `customization`

- **`<customization-page>`** — the `/design` page (route-guarded: requires
  an authenticated session and `customizationPage` in `/api/status`)
- **`<customization-slot-card>`** — per-slot upload/remove controls
- Theme variant upload/select/delete controls; all mutations are wrapped
  in `withStepUp`
- **Theme override loader** — appends the `/customization/theme-*`
  stylesheet links resolved from the public manifest

#### `theme`

- **`ThemeService`** — reads/writes `localStorage['kanidm-theme']`; sets `document.documentElement[theme]` attribute; notifies subscribers
- **`ThemeController`** — Lit Reactive Controller; subscribes to `ThemeService`, calls `host.requestUpdate()` on change
- **`<theme-toggler>`** — toggle button (moon/sun icons)
- **`FaviconService`** — syncs `<link>` favicon elements with current theme
- **`preventFART()`** — inline script in `<head>` (allow-listed in the CSP by its SHA-256 hash) to set theme before first paint

#### `localization`

- **`LocalizationService`** — wraps `@lit/localize`; dynamically imports locale modules; persists to `localStorage['kanidm-locale']`; cross-tab sync via `storage` event
- **`LocaleController`** — Lit Reactive Controller; listens to `lit-localize-status` on `window`, triggers re-render
- **`localized()` decorator** — auto-wires `LocaleController` into any component's `connectedCallback`
- **`<locale-switcher>`** — dropdown for selecting locale
- **`generated/locales/`** — auto-generated locale modules (do not edit manually)

#### `notifications`

- **`NotificationService`** — fires `CustomEvent('notification-add')` on `window`; no internal state
- **`<toast-container>`** — manages toast lifecycle: queuing (max 4 visible), rAF-based opacity fade, pause on hover/modal, slide-out animation
- **`<toast-notification>`** — single toast item; truncates messages > 150 chars, opens modal on click
- **`<notification-modal>`** — full-screen overlay for long messages; pauses all toast timers

### Shared Components and Access Model

- **`<app-header>`** — logo, app name, `<theme-toggler>`, `<locale-switcher>`
- **`<footer-info>`** — polls `GET /api/status` every 30s and renders a status dot; shows the **Design** footer link only when authenticated **and** the customization page is enabled
- **`<version-banner>`** — dismissable compatibility banner: amber for `version_warning`, red for `version_conflict`, hidden otherwise
- **`shared/services/http-client.ts`** — API fetch wrapper: parses the uniform error envelope, handles `401 session_expired` (drop to signed-out) and surfaces `403 reauth_required` to `withStepUp`
- **`shared/access/section-access.ts`** — maps the profile's Kanidm groups to visible sections. **Cosmetic only:** the app has no server-side admin-group gate; Kanidm ACLs remain the sole authorization authority. A user who can call an endpoint through the proxy still needs the underlying Kanidm permission, regardless of what the SPA shows.

### Kanidm Compatibility Model

kanidm-admin releases its own versions independently of the Kanidm server
releases; compatibility is expressed as a **declared band** around the
pinned `kanidm_client` version (currently **1.12.4**, compiled in via
`build.rs`), not as matching release numbers:

| Server vs pinned client | State | UI behavior |
|---|---|---|
| same major, minor within ±1 (`SUPPORTED_MINOR_SPAN`) | `alive` | green dot, app normal |
| same major, minor outside the band | `version_warning` | amber banner + footer dot, non-blocking |
| different major | `version_conflict` | red banner + footer dot, non-blocking |
| no/malformed `X-KANIDM-VERSION` header | `alive` | version comparison skipped |

With the 1.12.x client the advertised band is **1.11 – 1.13**. Bump the
pinned `kanidm_client` in `Cargo.toml`, verify the app against the server
versions the band claims to cover, and only then widen
`SUPPORTED_MINOR_SPAN` (`app/src/status.rs`).

## Data Flow

### Authentication Flow

```
Welcome page → <login-form> → AuthService.signIn(username, password)
  → POST /api/auth/login  {username, password}
     → rate limit (20/min per client IP + 10/min per normalized username)
     → Kanidm password auth (kanidm_client)
       → success: JWS stored in Set-Cookie: __Host-kadmin_session=…
         (HttpOnly; Secure; SameSite=Strict; Path=/; no Domain)
         response body: derived session view (user, sessionExpiresAt, writeUntil)
       → failure: uniform invalid_credentials envelope (no user-exists oracle)
  → AuthService fetches GET /api/auth/profile (whoami + groups) → section gating

Every subsequent /api/* call
  → browser sends the cookie automatically; no token in JS state

GET /api/auth/session
  → decode cookie token locally, then re-validate it at Kanidm (`whoami`)
     → accepted: 200 + derived session view
     → rejected/expired: 401 session_expired + cookie clear
     → Kanidm unreachable: 502 kanidm_unreachable (cookie kept)

Write actions (proxy writes, customization mutations)
  → API answers 403 reauth_required when the session has no live write window
  → SPA wraps the call in withStepUp → <reauth-modal>
  → POST /api/auth/reauth {password}  (20/min per IP + 20/min per user id)
     → Kanidm re-auth with the current token → refreshed JWS cookie,
       same session id, new write window

POST /api/auth/logout
  → revoke the session at Kanidm first (GET /v1/logout)
  → success: clear cookie, 204; Kanidm unreachable: 502 and cookie KEPT
     (the SPA only resets local state after server success)

CSRF: mutating requests with `Origin` must match `Host` (or the first
`X-Forwarded-Host`); `Sec-Fetch-Site`, when present, must be
same-origin/none; headers absent → allowed (non-browser clients).
```

### Proxy Pipeline

```
ANY /api/kanidm/{*path}
  1. cookie → token (missing/malformed/expired → 401 session_expired + cookie clear)
  2. decode JWS payload locally (unverified; advisory, fail-safe — Kanidm
     re-verifies every forwarded call)
  3. parse + normalize the upstream target, THEN allowlist:
       - allow /v1/* and /scim/v1/* (all methods); /ui/images/* (GET/HEAD)
       - reject dot-segment traversal, `//`, backslash, control chars,
         %2f/%5c, and anything that would change the origin → 403
       - forward exactly the normalized path+query, never the raw string
  4. write-window precheck (PrivilegesActive::True) for POST/PUT/PATCH/DELETE
     and the state-changing GET endpoints `_credential/_update_intent[/<ttl>]`
     and `_message/_send_test` → 403 reauth_required before any upstream call
     (advisory: Kanidm re-enforces ACLs; read-only `_` GETs stay allowed)
  5. buffer request body (10 MB cap → 413 envelope)
  6. forward with the user's bearer token, Content-Type verbatim,
     normalized path+query; upstream reqwest client: 30 s timeout,
     redirects NOT followed, TLS per [kanidm] settings
  7. response: 2xx passthrough (status + content-type + body);
     non-2xx mapped to the uniform error envelope with upstream text capped
     at 200 chars; upstream 401 → session_expired + cookie clear;
     body read capped at 32 MiB; transport failure → 502 kanidm_unreachable

POST /api/bulk-delete
  → auth + write-window check BEFORE the body is parsed (2 MB body cap)
  → ids capped, empty / "." / ".." ids rejected, then sequential
    per-id DELETE calls through the same policy
```

Server-wide limits (outermost layers): 60 s request timeout (408), 256
concurrent requests, security headers + CSRF on every response.

### Customization Subsystem

Feature-gated (`customization` Cargo feature, default on). Two routers are
merged into the app:

- **Serving router** (always mounted, public): `GET /api/customization`
  (read-only manifest), `GET /customization/{slot}` (uploaded images),
  `GET /customization/theme-light|dark[.css]` (effective override CSS or a
  `/* custom styles */` placeholder).
- **Management router** (mounted only when `[customization.page] enabled`;
  default `false` in base/production, `true` in dev/docker overlays): all
  mutating routes. Each performs the same session + write-window check as
  the proxy (`401 session_expired` / `403 reauth_required`).

Writes: per-file streaming limit (`max_size_bytes`, default 512 KiB),
request body capped at limit + 64 KiB, PNG magic-byte check, 50 variant
cap per mode, SVG uploads through the parser-based allow-list sanitizer
(DOCTYPE/DTD rejected, SVG namespace and allow-listed elements/attributes,
restricted `href`, comments/PIs dropped, canonical output), store
mutations serialized by a mutex with unique temp files and
`symlink_metadata` guards. `/customization/*` responses get an extra
sandbox CSP.

The SPA's `/design` route requires an authenticated session and an enabled
page; the footer Design link shows only then. Management calls are wrapped
in `withStepUp`.

### Status Update Bus

```
<footer-info> polls GET /api/status every 30s
  → backend: 5 s cached, non-redirecting Kanidm probe
     → { state, clientVersion, serverVersion, supportedRange,
         customizationPage, kanidmUrl? }
       (kanidmUrl only when the request has a valid, active session cookie)
  → kanidmStatusService.fetchStatus() updates lastKnown
    → window: 'kanidm-status-changed' (KanidmStatus payload)
      → <version-banner> re-renders (amber/red or hidden)

banner ✕ click
  → sessionStorage['kanidm-admin.version-banner-dismissed'] = '<state>:<serverVersion>'
  → hidden until state or server version changes
```

### Notification Event Bus

```
notificationService.success(msg)
  → window: 'notification-add'
    → <toast-container> queues toast, starts rAF fade timer

toast mouseenter → 'toast-pause' → pauseTimer (cancels rAF)
toast mouseleave → 'toast-resume' → resumeTimer (restarts rAF)
toast click (long msg) → window: 'open-notification-modal'
  → modal.open() → window: 'modal-opened' → pause all timers
modal close() → window: 'modal-closed' → resume all timers
```

### Theme Flow

```
ThemeService.init()
  → reads localStorage['kanidm-theme'] or matchMedia
  → document.documentElement.setAttribute('theme', value)
  → notifies all subscribers (ThemeController instances, ThemeToggler, FaviconService)

ThemeController (in any component)
  → subscribes to ThemeService
  → on change: host.requestUpdate() → component re-renders
```

## External Integrations

| Service | Integration |
|---|---|
| Kanidm | Identity provider administered by this app; password auth, `whoami`, and a reverse proxy of Kanidm API calls with the user's bearer token (`/api/kanidm/*`) |
| GitHub | External links in footer |

## Configuration

| File | Purpose |
|---|---|
| `app/appsettings*.toml` | Layered backend config (base / env / local overlays) |
| `app/.env` | Local env vars (e.g., `APP_ENV`, `APP_SKIP_FRONTEND_BUILD`) |
| `app/ui/vite.config.ts` | Path aliases, build options |
| `app/ui/tsconfig.json` | TypeScript strict mode, path mappings |
| `app/ui/lit-localize.json` | i18n source/target locales, XLIFF dir |
| `app/ui/.eslintrc.json` | ESLint (lit + prettier plugins) |
| `app/ui/.prettierrc` | Prettier (semicolons, single quotes, trailing commas) |

Key runtime settings: `server.address` (default `0.0.0.0:4000`, plain HTTP),
`kanidm.url` (must be `https`), `kanidm.ca_path`/`verify_ca`,
`frontend.serve_from` (`disk`/`embedded`) and `frontend.watch`,
`testcontainer.*` (see [docs/containers.md](docs/containers.md#settings)),
`customization.*` (see [docs/customization.md](docs/customization.md#configuration)).

### Path Aliases (Vite + tsconfig)

| Alias | Resolves to |
|---|---|
| `@/*` | `src/*` |
| `@/features/*` | `src/features/*` |
| `@/pages/*` | `src/pages/*` |
| `@/shared/*` | `src/shared/*` |
| `@/assets/*` | `src/assets/*` |

## Build & Deploy

The frontend is built at compile time: `cargo build` triggers `app/build.rs`,
which runs `bun install --frozen-lockfile` (only when `node_modules` is
stale) and `bun run build` (i18n codegen → tsc → vite) into `app/ui/dist`.

```bash
# Build backend + frontend together (from repo root)
cargo build            # debug: dist read from disk at runtime
cargo build --release  # release: dist embedded into the binary

# Skip the frontend build (CI, Docker, or bun unavailable)
APP_SKIP_FRONTEND_BUILD=1 cargo build

# Dev loop: cargo run (development env) spawns `bun watch`;
# source edits rebuild dist in place and ServeDir serves them live
cargo run              # Server starts at http://localhost:4000

# i18n workflow (unchanged, run in app/ui)
bun i18n:extract   # extract msg() strings → xliff/*.xlf
bun i18n:build     # compile xliff → generated/locales/*.ts
```

Production (Docker) ships a single binary with assets embedded via
rust-embed; the runtime stage contains no `ui/dist` directory. The
Dockerfile pins its base stages by digest, builds with `cargo build
--release --locked`, and runs as unprivileged uid/gid `10001`
(`USER 10001:10001`) with `/workspace/app/customization` and
`/workspace/app/logs` owned by that user.

Image variants (selected through the `CARGO_BUILD_FLAGS` build arg; see
[docs/containers.md](docs/containers.md)):

| Tag | Cargo flags | Features |
|---|---|---|
| `vX.Y.Z` / `latest`, `vX.Y.Z-customization` / `latest-customization` | `--no-default-features --features customization` | customization, no dev container driver |
| `vX.Y.Z-minimal` / `latest-minimal` | `--no-default-features` | no optional subsystems |
| local `docker compose` default build | (no args) | default features: customization + testcontainer |

Only the dev-only `docker-compose.testcontainers.yml` override mounts the
host Docker socket, and it runs as root (`user: "0:0"`) solely to reach
that socket; production stays non-root. CI runs `cargo audit` and
`bun audit` in `.github/workflows/security.yml` on push, PR, weekly and
manual runs; release/pipeline actions are SHA-pinned and version inputs
are validated as semver.

## Open Questions

- Whether kanidm-admin will eventually need any local persistent storage
  beyond the customization store (settings, audit log) is deferred until a
  concrete need arises.
- The trust model (Kanidm ACLs as the only authorization authority) is
  intentional; a server-side admin-group gate would be defense in depth
  (tracked in SECURITY_AUDIT.md as KA-22, documented by design).
