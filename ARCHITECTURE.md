# Architecture

## Overview

**kanidm-admin** is a full-stack web application for administering a
[Kanidm](https://github.com/kanidm/kanidm) identity provider. It consists of
a Rust/Axum backend that authenticates users through Kanidm OIDC, owns their
session in an HttpOnly cookie and reverse-proxies Kanidm API calls with a
server-side service-account API token, plus a TypeScript/Lit SPA frontend
served by that same backend. Sign-in, the admin-group gate and the trust
model are described in [docs/authentication.md](docs/authentication.md).

## Tech Stack

| Layer | Technology |
|---|---|
| Backend | Rust, Axum 0.8, Tokio, tower-http, `kanidm_client` 1.12.4, `roxmltree` (SVG sanitizer) |
| Frontend | TypeScript, Lit 3, Vite 7, `@lit/localize`, `@lit-labs/router` |
| Package manager | Bun (frontend), Cargo with `--locked` (backend) |
| Auth | Kanidm OIDC (Authorization Code + PKCE S256, confidential client, ES256 ID-token verification) → opaque `__Host-kadmin_session` cookie + server-side session store → admin-group gate → step-up write window (`min(auth_time, now)` + `write_window_secs`); Kanidm `/v1` calls use a service-account API token |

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
│   │   │                    #   oidc.rs, secret.rs, customization.rs, testcontainer.rs, tests.rs
│   │   ├── frontend.rs      # Serving-mode validation + bun watch (FrontendHandle)
│   │   ├── frontend_assets.rs # rust-embed container over ui/dist
│   │   ├── preflight.rs     # CLI dependency checks (e.g. `bun`)
│   │   ├── logging.rs       # env_logger/tracing init
│   │   ├── routes.rs        # API handlers, JSON 404 for unknown /api/*, disk/embedded SPA fallbacks
│   │   ├── security.rs      # Response security headers + CSP + CSRF middleware
│   │   ├── status.rs        # GET /api/status — Kanidm probe, cache, version-band resolution
│   │   ├── auth/            # Session subsystem
│   │   │   ├── mod.rs       #   AppState (session store + forwarder + rate limiter)
│   │   │   ├── oidc.rs      #   OIDC protocol: discovery, PKCE/state/nonce, token exchange, ID-token verification, admin gate
│   │   │   ├── oidc/test_support.rs # Loopback mock OIDC provider for tests
│   │   │   ├── cookie.rs    #   __Host-kadmin_session / OIDC state / popup-marker cookie build+parse (strict)
│   │   │   ├── handlers.rs  #   /api/auth routes: login, OIDC callback, session, logout, reauth
│   │   │   ├── ops.rs       #   Shared kanidm_client builder (dev/testcontainer provisioning)
│   │   │   ├── profile.rs   #   /api/auth/profile (identity + group names from the session)
│   │   │   ├── ratelimit.rs #   Per-IP sliding-window limiter (direct peer address)
│   │   │   ├── session.rs   #   Server-side session + pending-login store, refresh, write window
│   │   │   ├── error.rs     #   Uniform JSON error envelope
│   │   │   └── test_support.rs # Shared #[cfg(test)] AppState/session helpers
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
│       │   │   ├── auth/          # Kanidm sign-in form, session indicator, step-up modal + reauth landing, AuthService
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
| `main.rs` | Bootstrap, load config, validate the Kanidm URL / `[oidc]` / API-token settings, wire state/routers/layers, start server |
| `build.rs` | Compile-time frontend build (`bun install --frozen-lockfile` if stale, `bun run build`, skip flag) |
| `settings.rs` + `settings/` | Layered TOML configuration (`Settings::load()` in `loader.rs`); validates `APP_ENV`, the `https` `[kanidm] url`, the `[oidc]` section and `[kanidm] api_token`; secrets redact in `Debug` |
| `frontend.rs` | Serving-mode validation, `bun watch`, `FrontendHandle` |
| `frontend_assets.rs` | rust-embed asset container over `ui/dist` |
| `preflight.rs` | CLI dependency checks (currently: `bun`) |
| `logging.rs` | Tracing filter + `env_logger` init |
| `routes.rs` | Auth/status API routes, JSON 404 for unknown `/api/*`, disk/embedded SPA fallbacks |
| `security.rs` | Outermost middleware: CSP + security headers on every response, Origin/`Sec-Fetch-Site` CSRF check on mutating requests, sandbox CSP on `/customization/*` |
| `status.rs` | `GET /api/status` — cached, non-redirecting Kanidm probe + version-state/band resolution; `kanidmUrl` only for callers with a valid session |
| `auth/*` | OIDC sign-in (Authorization Code + PKCE, discovery, ID-token verification), admin-group gate, server-side session store, cookie handling, session/profile endpoints, step-up reauth, logout, rate limiting |
| `proxy/*` | Authenticated reverse proxy to Kanidm: normalized allowlist, session + write-window precheck, forwarding with the service-account API token, error mapping, bulk delete |
| `customization/*` | Feature-gated branding/theme subsystem: public serving + manifest, authenticated management routes, SVG sanitizer, filesystem store |
| `testcontainer/*` | Feature-gated ephemeral dev chain (Kanidm, mail sender, Mailpit) over Docker; provisions the dev OAuth2 client and API service account |

`main.rs` sequence:

1. Load `.env` (dotenvy), init tracing/logging
2. Load settings (`Settings::load()`; `APP_ENV` defaults to `development` and is validated as `[A-Za-z0-9_-]{1,64}`)
3. Start frontend (`frontend::start`): validate serving mode, optionally spawn `bun watch`
4. With the `testcontainer` feature, optionally start the dev container chain and take its provisioned `[kanidm]` and `[oidc]` settings (including the OAuth2 client and API token); otherwise use the configured settings
5. Validate `[kanidm] url` (must be `https`), `[oidc]` and `[kanidm] api_token` (startup errors name the offending key); warn if `verify_ca = false`
6. Build `AppState` (OIDC client + session store + forwarder + rate limiter), the status probe, and (feature-gated) the customization store
7. Bind a `TcpListener` on `settings.server.address`; warn when a non-loopback address is bound over plain HTTP
8. Build the router: API routes + customization serving router (and management router when `customization.page.enabled`), then mount the SPA fallback (disk `ServeDir` or embedded handler)
9. Install layers: 60 s request timeout (→ 408), 256 concurrent requests, then the security middleware outermost
10. Serve via `axum::serve` with `ConnectInfo` (the rate limiter keys on the direct peer address; `X-Forwarded-For` is not trusted)

### Frontend Features

Each feature is self-contained under `src/features/<name>/` with
`components/`, `services/`, `types/` and an `index.ts` public API.

#### `auth`

- **`AuthService`** — app-level session state; navigates to
  `/api/auth/login` for sign-in and talks to `/api/auth/session`,
  `/api/auth/profile`, `/api/auth/reauth` and `/api/auth/logout`.
  Exposes `withStepUp()` which, on `403 reauth_required`, opens the
  step-up modal and then starts the Kanidm re-authentication flow
  (`window.open('/api/auth/reauth?popup=1')`; a blocked popup falls back
  to a full redirect to `/api/auth/reauth?return_to=…`), refreshes the
  session to pick up the new `writeUntil` and retries the wrapped write.
  On `auth-session-expired` from the HTTP client it navigates a protected
  page to `/api/auth/login?return_to=<current>` (or resets state on `/`).
  `signOut()` only resets local state after the server logout succeeds (a
  401 counts as already signed out); a failed logout propagates so the UI
  stays signed in.
- **`<login-form>`** — welcome-page sign-in: a "Sign in with Kanidm"
  button that navigates the browser to `/api/auth/login?return_to=…`,
  plus localized handling of the `?login_error=<code>` result that the
  backend redirects back with (`not_admin`, `access_denied`,
  `state_expired`, `auth_failed`); the code is removed from the address
  bar after it is shown. There is no username/password form.
- **`<reauth-modal>`** — step-up prompt ("Elevated access required") that
  explains that a recent sign-in is needed and asks the service to run
  the Kanidm re-authentication; cancel returns to the original error.
- **`<reauth-complete>`** — public landing page for the step-up outcome
  (`/reauth-complete?ok=1` or `?error=…`): posts
  `{type: 'kanidm-reauth', ok, error}` to the opener (same origin) and
  closes, or replaces the location with `/` / `/?login_error=auth_failed`
  when opened without a popup.
- **`<session-indicator>`** — signed-in user + sign-out control
- No token ever reaches JavaScript state: the cookie is an opaque session
  id and the backend's response bodies carry derived JSON (`user`,
  `sessionExpiresAt`, `writeUntil`, group names); the refresh token,
  access token, ID token, client secret and API token stay server-side.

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
- **`shared/access/section-access.ts`** — maps the profile's Kanidm group names (from the ID token, via the session) to visible sections. Sign-in itself is gated server-side by `[oidc] admin_groups`; section visibility is a UI hint, while proxied API calls run with the service-account API token. A section visible to the user can still fail if the service account lacks the underlying Kanidm privilege, and the reverse (see [docs/authentication.md](docs/authentication.md#authorization-admin-role-gate-and-trust-boundary)).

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
Sign-in (full browser navigation; no password form)
  Welcome page → <login-form> "Sign in with Kanidm"
    → navigate to GET /api/auth/login?return_to=<current local path>
       → rate limit (direct peer IP: 30/60 s login, 30/60 s reauth,
         60/60 s callback; 429 carries Retry-After)
       → create pending login (state, nonce, PKCE S256 verifier, return_to)
         + Set-Cookie __Host-kadmin_oidc_state=…
           (HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600)
       → 302 to discovery authorization_endpoint
         (response_type=code, client_id, redirect_uri, scope, state, nonce,
          code_challenge, code_challenge_method=S256; no prompt)
       → Kanidm login page → 303 GET /api/auth/oidc/callback?code&state
       → consume pending entry + state cookie (the state cookie is cleared on
         every callback outcome except a 429, which leaves it for a retry)
         → token exchange at the token endpoint (HTTP Basic client auth,
           PKCE verifier; no redirects followed; response size-capped)
         → verify the ID token JWS (ES256 via JWKS): iss, aud, exp, iat,
           nonce, azp; discovery endpoints https + same-origin
         → admin gate: `groups` claim group names ∩ [oidc] admin_groups
           (default idm_admins), case-insensitive; a realm-suffixed value
           must match the realm in preferred_username; UUID-shaped values
           ignored; non-members → 302 /?login_error=not_admin
         → create the server-side session (identity, groups, write_until
           = min(auth_time, now) + write_window_secs — None without
           auth_time, refresh token, id_token_exp), dropping any prior
           session id the request carried
         → Set-Cookie __Host-kadmin_session=<opaque id>
           (HttpOnly; Secure; SameSite=Strict; Path=/; no Domain)
         → 302 return_to (validated safe local path)
       → failure → 302 /?login_error=<code> (access_denied / state_expired /
         auth_failed); popup step-up failures land on
         /reauth-complete?error=<code> instead (see Write actions)

Every subsequent /api/* call
  → browser sends the opaque session cookie; no token in JS state
  → backend resolves the server-side session; when the ID token is about to
    expire it runs the refresh grant, verifies the new ID token and re-checks
    the admin gate (membership loss deletes the session)
    → refresh rejected by the provider → 401 session_expired + cookie clear
    → refresh transport failure → keep the session until session_max_age_secs
    → now >= session_expires_at → 401 session_expired + cookie clear

GET /api/auth/session
  → session required → 200 {user, sessionExpiresAt, writeUntil}
  → no valid session → 401 session_expired + cookie clear

GET /api/auth/profile
  → session required → 200 {user, groups} (group names from the ID token)

Write actions (proxy writes, customization mutations)
  → 403 reauth_required when the session has no live write window
  → SPA wraps the call in withStepUp → <reauth-modal>
  → GET /api/auth/reauth?popup=1 (or ?return_to=… on the blocked-popup
    fallback) → the OIDC flow with prompt=login → Kanidm re-authenticates
    → fresh auth_time; the popup lands on /reauth-complete?ok=1 and
    postMessages the opener, which refreshes the session and retries
    → a popup start sets the short-lived __Host-kadmin_oidc_popup marker
      cookie (HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600), so any
      popup failure — including one before the pending entry resolves —
      lands on /reauth-complete?error=<code> instead of the full app
    → the completed step-up replaces the prior server-side session (its id
      is removed)

POST /api/auth/logout (CSRF-protected)
  → delete the current app session server-side, best-effort revoke its
    refresh token at Kanidm, always clear the cookie, 200 {"ok":true};
    other browsers' sessions and the Kanidm SSO session are untouched

CSRF: mutating requests with `Origin` must match `Host` (or the first
`X-Forwarded-Host`); `Sec-Fetch-Site`, when present, must be
same-origin/none; headers absent → allowed (non-browser clients).
```

### Proxy Pipeline

```
ANY /api/kanidm/{*path}
  1. session cookie → server-side session (missing/unknown/expired →
     401 session_expired + cookie clear)
  2. parse + normalize the upstream target, THEN allowlist:
       - allow /v1/* and /scim/v1/* (all methods); /ui/images/* (GET/HEAD)
       - reject dot-segment traversal, `//`, backslash, control chars,
         %2f/%5c, and anything that would change the origin → 403
       - forward exactly the normalized path+query, never the raw string
  3. write-window precheck (write_until) for POST/PUT/PATCH/DELETE
     and the state-changing GET endpoints `_credential/_update_intent[/<ttl>]`
     and `_message/_send_test` → 403 reauth_required before any upstream call
     (read-only `_` GETs stay allowed)
  4. buffer request body (10 MB cap → 413 envelope)
  5. forward with `Authorization: Bearer <[kanidm] api_token>` — the session
     cookie is never sent upstream — Content-Type verbatim, normalized
     path+query; upstream reqwest client: 30 s timeout, redirects NOT
     followed, TLS per [kanidm] settings
  6. response: 2xx passthrough (status + content-type + body);
     non-2xx mapped to the uniform error envelope with upstream text capped
     at 200 chars; upstream 401 → session_expired + cookie clear;
     body read capped at 32 MiB; transport failure → 502 kanidm_unreachable

POST /api/bulk-delete
  → auth + write-window check BEFORE the body is parsed (2 MB body cap)
  → ids capped, empty / "." / ".." ids rejected, then sequential
    per-id DELETE calls through the same policy
```

Server-wide limits (outermost layers): 60 s request timeout (408), 256
concurrent requests, security headers + CSRF on every response. The OIDC
entry points carry per-peer-IP sliding-window limits — login 30/60 s,
reauth 30/60 s, callback 60/60 s, answering `429` with `Retry-After` — and
key on the direct peer address (no `X-Forwarded-For` trust), so behind a
TLS-terminating reverse proxy all clients share one bucket.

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
| Kanidm | Identity provider administered by this app; OIDC sign-in (discovery, Authorization Code + PKCE, ID-token verification, admin-group check) and a reverse proxy of Kanidm API calls (`/api/kanidm/*`) authenticated with the configured service-account API token |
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
`kanidm.url` (must be `https`), `kanidm.ca_path`/`verify_ca`/`api_token`,
the `[oidc]` section (`client_id`, `client_secret`, `redirect_uri`,
`admin_groups`, `scopes`, `write_window_secs`, `session_max_age_secs` —
see [docs/authentication.md](docs/authentication.md#configuration-reference)),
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
- Per-user Kanidm API authorization is blocked on upstream Kanidm accepting
  OAuth2 access tokens on `/v1`
  ([kanidm#2544](https://github.com/kanidm/kanidm/issues/2544)); until then
  the console acts as its service-account API token and the admin-group gate
  is the user-level authorization check. Revisit when upstream lands.
- The session store is in-memory and single-process; running several
  replicas needs shared session state or sticky sessions.
