# Authentication and authorization

Kanidm Admin signs users in through Kanidm's OpenID Connect (OIDC)
provider and calls Kanidm's REST API with a server-side service-account
API token. There is no app-side password form: no Kanidm password ever
reaches the app or its browser session.

## Model overview

- **Sign-in** — OAuth 2.0 Authorization Code flow with PKCE (S256)
  against a confidential OAuth2 client registered in Kanidm. Endpoints
  come from the provider's discovery document
  (`{kanidm.url}/oauth2/openid/{client_id}/.well-known/openid-configuration`).
  The token endpoint is called with HTTP Basic client authentication
  (`client_id`/`client_secret`) and the PKCE verifier.
- **ID-token verification** — the ID token JWS is verified against the
  provider JWKS (ES256, the Kanidm default); `iss`, `aud`, `exp`, `iat`,
  `nonce` and (when present) `azp` are validated. `sub` and
  `preferred_username` must be present (a client whose scope map omits
  `profile` yields no `preferred_username` and is refused with
  `auth_failed`). Discovery endpoints must be HTTPS and same-origin with
  `[kanidm] url`.
- **Session** — the browser receives only an opaque
  `__Host-kadmin_session` cookie (`HttpOnly; Secure; SameSite=Strict;
  Path=/`, no `Domain`). The server-side (in-memory) session holds the
  identity and groups from the ID token plus the refresh token. The
  refresh token, access token, ID token and API token never reach the
  browser. A step-up or any re-login in the same browser replaces the
  prior server-side session: the old session id is removed and only the
  new session remains.
- **Renewal** — the ID token is valid 15 minutes at Kanidm; the app
  renews it with the refresh grant when it is about to expire (Kanidm
  rotates refresh tokens; default refresh-token lifetime is 16 h). The
  admin-group check re-runs on every refresh. A refresh the provider
  rejects (`invalid_grant` / 400 / 401) ends the session; a transport
  failure keeps it usable until the absolute cap.
  `[oidc] session_max_age_secs` (default 12 h) caps the session
  regardless of refreshes.
- **Write window and step-up** — a write is allowed while
  `min(auth_time, now) + [oidc] write_window_secs` (default 600 s) is
  in the future, where `auth_time` is the ID token's last real
  authentication at Kanidm. Clamping `auth_time` to the app's clock
  means a provider clock running ahead cannot extend the window, and an
  ID token without `auth_time` gives no write window until the next
  step-up. Past the window the API answers `403 reauth_required` and
  the SPA starts step-up: Kanidm is asked to re-authenticate
  (`prompt=login`) through the `/api/auth/reauth` flow, then the
  original request is retried.
- **Logout** — removes the current app session and best-effort revokes
  its refresh token at Kanidm; it does not end the user's Kanidm SSO
  session or sessions held in other browsers.

## Sign-in flow

```
Browser                              App                              Kanidm
  │ "Sign in with Kanidm"             │                                 │
  │ GET /api/auth/login?return_to=/…  │                                 │
  │ ─────────────────────────────────>│                                 │
  │ <── 302 to the authorize endpoint │                                 │
  │     + __Host-kadmin_oidc_state    │                                 │
  │     (HttpOnly, Lax, 10 min)       │                                 │
  │ ── Kanidm login / consent ────────────────────────────────────────>│
  │ <── 303 /api/auth/oidc/callback?code=…&state=… ────────────────────│
  │ GET /api/auth/oidc/callback?code&state                              │
  │ ─────────────────────────────────>│                                 │
  │                                   │ token exchange (Basic auth,    │
  │                                   │ PKCE S256 verifier)            │
  │                                   │ ──────────────────────────────> │
  │                                   │ <── id_token, refresh_token    │
  │                                   │ verify ID token + admin gate   │
  │ <── 302 return_to + Set-Cookie __Host-kadmin_session (Strict)       │
```

The authorize endpoint is the provider's discovery
`authorization_endpoint` (Kanidm serves its browser login at
`/ui/oauth2`). A normal sign-in sends no `prompt`; step-up adds
`prompt=login`. `return_to` is restricted to a safe local path.

| Route | Method | Purpose |
| --- | --- | --- |
| `/api/auth/login` | GET | Public. Starts the flow; optional `return_to` (safe local path, default `/`). Sets the OIDC state cookie. |
| `/api/auth/oidc/callback` | GET | Public. Redirect target: consumes the state + nonce + PKCE entry, exchanges the code, verifies the ID token, applies the admin gate, creates the session and sets the cookie. |
| `/api/auth/reauth` | GET | Requires an active session. Step-up flow with `prompt=login`; `popup=1` finishes at `/reauth-complete` (`?ok=1` or `?error=<code>`), otherwise returns to `return_to`. |
| `/api/auth/session` | GET | Session required. 200 `{user, sessionExpiresAt, writeUntil}` (epoch seconds); 401 `session_expired` otherwise. |
| `/api/auth/profile` | GET | Session required. 200 `{user, groups}` with group names from the ID token; 401 `session_expired` otherwise. |
| `/api/auth/logout` | POST | CSRF-protected. Ends the current app session, best-effort revokes its refresh token, always clears the cookie; other browsers' sessions and the Kanidm SSO session are untouched. |

There is no app-side password endpoint: the former
`POST /api/auth/login` and `POST /api/auth/reauth` requests are gone.

Failed sign-ins redirect to `/?login_error=<code>`, where `code` is an
allowlisted value: `not_admin` (admin-gate refusal), `access_denied`,
`state_expired` or `auth_failed`. (A step-up that falls back to the
blocked-popup full redirect fails the same way.) A failed step-up popup
always lands on `/reauth-complete?error=<code>` with the same codes: the
reauth popup sets a short-lived `__Host-kadmin_oidc_popup` marker cookie
(`HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600`) at start, so a
failure that happens before the pending entry resolves (for example an
expired state) is still routed to the popup landing page instead of
loading the full app inside the popup. The login page shows a localized
message and removes the parameter from the address bar. API errors keep
the uniform JSON envelope (`401 session_expired`, `403 reauth_required`,
`502 kanidm_unreachable`, `429 too_many_requests`).

### Step-up (recent authentication) in the UI

When a write fails with `403 reauth_required`, `withStepUp` opens the
step-up modal. Confirming starts the Kanidm re-authentication popup:

- `window.open('/api/auth/reauth?popup=1')` → Kanidm `prompt=login`
  page → callback → `/reauth-complete?ok=1` (or `?error=…`);
- `/reauth-complete` posts `{type: 'kanidm-reauth', ok, error}` to the
  opener (same origin) and closes;
- the service refreshes `/api/auth/session` to pick up the new
  `writeUntil` and retries the original request; on cancel or error the
  original failure is surfaced.

If the popup is blocked, the SPA falls back to a full redirect to
`/api/auth/reauth?return_to=<current path>`, and Kanidm brings the
browser back to the current page afterwards.

A completed step-up (or any re-login in the same browser) replaces the
prior server-side session: the old session id is removed and only the
new session remains. `POST /api/auth/logout` removes the current app
session and best-effort revokes its refresh token; it does not end the
Kanidm SSO session or sessions in other browsers.

Step-up needs a Kanidm session that can re-authenticate. Sessions
created with a user-set password, TOTP or passkey can; sessions created
from a generated/recovered password (Kanidm's built-in accounts such as
`idm_admin` in the dev container) cannot — Kanidm answers
`SessionMayNotReauth`. Use a real account with a password + MFA when
testing step-up.

## Why an API token

Kanidm's `/v1` REST API does not accept OAuth2 access tokens. In the
supported server versions its token parser accepts only Kanidm's own
user-auth tokens (UAT) and API tokens; allowing OAuth2 access tokens in
place of a UAT is tracked upstream in
[kanidm#2544](https://github.com/kanidm/kanidm/issues/2544), which is
still open. The app therefore does not call `/v1` with the OIDC access
token. Instead:

- people are authenticated through OIDC (identity and groups);
- every Kanidm API call the app makes on their behalf — the
  `/api/kanidm/*` proxy and bulk delete — is sent with the configured
  service-account API token as the upstream bearer.

`[kanidm] api_token` (env `APP_KANIDM__API_TOKEN`) carries that token.
It is read at startup, kept server-side, redacted in debug output, and
never included in a response, log line or redirect URL. The session
cookie value is never sent upstream.

## Authorization: admin role gate and trust boundary

Sign-in is limited to members of the configured Kanidm admin groups:

- `[oidc] admin_groups` (default `["idm_admins"]`) is matched against
  the ID token's `groups` claim, which carries group names when the
  `groups_name` scope is granted (the default `[oidc] scopes` include
  it). Matching is case-insensitive. A realm-suffixed claim value
  (`idm_admins@realm`) is accepted only when the realm matches the realm
  part of the token's `preferred_username`; when the username has no
  realm part, realm-suffixed group values are ignored. Values shaped like
  a hyphenated UUID are dropped. Configured `admin_groups` entries should
  be bare group names.
- The check runs at login and on every token refresh. If the user is no
  longer in an admin group, the session is removed and the next request
  is unauthenticated.
- **The Kanidm-side scope map is the primary gate.** Only accounts
  whose group has a scope map for the requested scopes receive them;
  with the recommended map (`idm_admins → openid profile groups_name`)
  a non-admin is refused on Kanidm's own authorization page and the app
  never sees a code. The app-side group check is defense in depth: it
  still applies when the scope map is broader (for example mapped to
  `idm_all_persons`) or when membership changed between refreshes.
- **Trust boundary.** The effective Kanidm privileges of the console
  are those of the API token's service account: every proxied call runs
  as that account. `[oidc] admin_groups` decides *who may use the
  console*; the service account's ACLs decide *what the console can
  do*. Use a dedicated service account and give it only the privileges
  the console needs. For the full console it is normally a member of
  `idm_admins`. `idm_admins` inherits the nested IDM admin roles
  (`idm_people_admins`, `idm_group_admins`,
  `idm_service_account_admins`, `idm_oauth2_admins`,
  `idm_application_admins`, `idm_account_policy_admins`,
  `idm_unix_admins`, `idm_mail_service_admins`, `idm_message_admins`,
  `idm_radius_service_admins`, `idm_client_certificate_admins`,
  `idm_oauth2_account_admins`, plus `idm_all_accounts` and
  `idm_high_privilege`), but **not** `domain_admins`, `system_admins`,
  `idm_schema_admins`, `idm_access_control_admins` or
  `idm_recycle_bin_admins`. The Domain and Sync sections (gated on
  `domain_admins`) and the recycle bin (gated on
  `idm_recycle_bin_admins`) stay hidden for an `idm_admins`-only
  sign-in, and the matching API calls fail the same way for the service
  account.
- The console's section gating in the UI follows the signed-in user's
  groups from the ID token. It is a visibility hint; the actual API
  calls are authorized by the service account. A section visible to a
  user can still fail if the service account lacks the privilege, and
  conversely.

This replaces the earlier KA-22 model ("Kanidm ACLs are the sole
authorization authority; every call re-attaches the user's own bearer
token"). That model is no longer accurate: OIDC access tokens cannot be
used with `/v1`, and the proxy calls Kanidm as the service account.
Per-user Kanidm ACL separation between console users is therefore not
enforced by the proxy; the admin-group gate and the service account's
privileges are the boundary. Per-user API enforcement would need
upstream Kanidm to accept OAuth2 access tokens
([kanidm#2544](https://github.com/kanidm/kanidm/issues/2544)).

## Operator setup

Run the `kanidm` CLI as an account that can manage OAuth2 clients and
groups (typically `idm_admin`, a member of `idm_admins`). The client
name must equal `[oidc] client_id`; this example uses `kanidm-admin`.

1. **Create the confidential OAuth2 client** with the console's landing
   page and exact redirect URL:

   ```bash
   kanidm system oauth2 create kanidm-admin "Kanidm Admin" https://kanidm-admin.example.com
   kanidm system oauth2 add-redirect-url kanidm-admin https://kanidm-admin.example.com/api/auth/oidc/callback
   kanidm system oauth2 enable-strict-redirect-url kanidm-admin
   ```

   The redirect URL must match the app's `[oidc] redirect_uri`
   character for character (scheme, host, port, path
   `/api/auth/oidc/callback`). HTTPS is required except for a loopback
   development URL (`http://localhost:4000/...`).

2. **Map the admin group to the requested scopes** — members of
   `idm_admins` get `openid profile groups_name`; add `email` if you
   want the email claim (it is only issued when the scope map includes
   it):

   ```bash
   kanidm system oauth2 update-scope-map kanidm-admin idm_admins openid profile groups_name
   ```

   If you change `[oidc] admin_groups`, map those groups here as well.
   Every requested scope (`[oidc] scopes`, default `openid profile
   groups_name`) must be available to the account, or Kanidm refuses the
   authorization.

3. **Disable the consent prompt** (admin console; consent is implied by
   the admin-group mapping):

   ```bash
   kanidm system oauth2 disable-consent-prompt kanidm-admin
   ```

4. **Read the client secret** for `[oidc] client_secret`:

   ```bash
   kanidm system oauth2 show-basic-secret kanidm-admin
   ```

5. **Create the API service account**, managed by `idm_admins` and
   added to it (the console needs an admin-capable account for the
   calls it proxies):

   ```bash
   kanidm service-account create kanidm-admin-api "Kanidm Admin API" idm_admins
   kanidm group add-members idm_admins kanidm-admin-api
   ```

6. **Generate a read-write API token** as a member of the service
   account's managing group (`idm_admins` here):

   ```bash
   kanidm service-account api-token generate kanidm-admin-api "kanidm-admin api" --readwrite
   ```

   The token is printed once; store it as `[kanidm] api_token`.

7. **Configure the app** — in `app/appsettings.local.toml` (gitignored)
   or through the environment:

```toml
[kanidm]
url = "https://idm.example.com"
api_token = "..."            # or APP_KANIDM__API_TOKEN

[oidc]
client_id = "kanidm-admin"
client_secret = "..."        # or APP_OIDC__CLIENT_SECRET
redirect_uri = "https://kanidm-admin.example.com/api/auth/oidc/callback"
admin_groups = ["idm_admins"] # default
# scopes = ["openid", "profile", "groups_name"]  (default; must include openid + groups_name)
# write_window_secs = 600        (step-up window based on Kanidm auth_time)
# session_max_age_secs = 43200   (absolute session cap; refresh token expiry at Kanidm is 16h by default)
```

The app validates these at startup and exits with an error naming the
offending key when required OIDC or API-token settings are missing.

## Configuration reference

`[kanidm] api_token`:

| Key | Default | Notes |
| --- | --- | --- |
| `kanidm.api_token` | `""` | Service-account API token used for `/v1` calls. Required non-empty at startup. Secret: redacted in debug output. Env: `APP_KANIDM__API_TOKEN`. |

`[oidc]`:

| Key | Default | Validation and meaning |
| --- | --- | --- |
| `client_id` | `""` | Required. 1–128 characters from `[A-Za-z0-9_.-]` (it becomes part of the discovery URL path). Must equal the Kanidm OAuth2 client name. |
| `client_secret` | `""` | Required. Confidential client secret (HTTP Basic at the token endpoint). Secret: redacted in debug output. |
| `redirect_uri` | `""` | Required. Absolute URL, no credentials, no fragment, path exactly `/api/auth/oidc/callback`; HTTPS, or HTTP on a loopback host (`localhost`, `127.0.0.1`, `[::1]`) for development. |
| `admin_groups` | `["idm_admins"]` | Non-empty list of bare Kanidm group names; membership is checked against the ID-token `groups` claim at login and every refresh (case-insensitive, realm rule above). Entries non-empty, no whitespace or control characters. |
| `scopes` | `["openid", "profile", "groups_name"]` | Must contain `openid` and `groups_name`; entries `[A-Za-z0-9_.:-]+`. |
| `write_window_secs` | `600` | 1–3600. A write is allowed while `min(auth_time, now) + write_window_secs` is in the future; a missing `auth_time` means no write window until step-up. |
| `session_max_age_secs` | `43200` | `>= write_window_secs` and `<= 604800`. Absolute session lifetime, independent of ID-token refreshes. |

Environment overrides: `APP_OIDC__CLIENT_ID`,
`APP_OIDC__CLIENT_SECRET`, `APP_OIDC__REDIRECT_URI`,
`APP_OIDC__ADMIN_GROUPS`, `APP_OIDC__SCOPES`,
`APP_OIDC__WRITE_WINDOW_SECS`, `APP_OIDC__SESSION_MAX_AGE_SECS`, and
`APP_KANIDM__API_TOKEN`. List-valued keys are comma-separated, for
example `APP_OIDC__ADMIN_GROUPS=idm_admins,ops_admins` and
`APP_OIDC__SCOPES=openid,profile,groups_name`.

Discovery is derived from `[kanidm] url` and `client_id`:
`{kanidm.url}/oauth2/openid/{client_id}/.well-known/openid-configuration`;
the expected issuer is `{kanidm.url}/oauth2/openid/{client_id}`.
`[kanidm] url` itself must be `https://`.

## Security caveats

- **The API token is a powerful secret.** A read-write token acts as its
  service account, which is normally in `idm_admins`. Keep it out of
  source control; use the `APP_KANIDM__API_TOKEN` environment variable or
  a gitignored `appsettings.local.toml` with restrictive permissions.
  Grant the service account only the privileges the console needs, and
  rotate the token by generating a new one and updating the
  configuration.
- **The session store is in-memory and single-process.** Restarting the
  app signs every user out. Running several replicas needs shared
  session state or sticky sessions, because both the session store and
  the pending OIDC login state live in the process that handled the
  request.
- **Rate limits and reverse proxies.** The OIDC entry points are
  rate-limited per direct peer address in a sliding window: `GET
  /api/auth/login` 30 requests/60 s, `GET /api/auth/reauth`
  30 requests/60 s and `GET /api/auth/oidc/callback` 60 requests/60 s;
  exceeding a limit answers `429 too_many_requests` with `Retry-After`.
  The key is the **direct peer address** (the app does not trust
  `X-Forwarded-For`), so behind a TLS-terminating reverse proxy every
  client shares one bucket: size or plan the limits accordingly. A 429
  on the callback does not clear the state cookie, so the flow can be
  retried; every other callback outcome clears it. The limiter is
  in-memory and per process.
- **Logout scope.** Logout removes the current app session and
  best-effort revokes its refresh token at Kanidm. It does not end the
  user's Kanidm SSO session or sessions in other browsers; sign out of
  Kanidm separately to end the SSO session.
- **Group changes are not instant.** The admin-group gate re-evaluates
  at every token refresh (ID token lifetime 15 min), so removing a user
  from `idm_admins` takes effect at the next refresh. Kanidm-side
  scope-map changes apply to new authorizations.
- **Step-up needs a reauth-capable account.** `prompt=login` works for
  Kanidm sessions created with a user-set password, TOTP or passkey.
  Built-in accounts signed in with a generated/recovered password (for
  example the dev `idm_admin`) cannot re-authenticate; Kanidm returns
  `SessionMayNotReauth`.
- **Provider requirements.** The provider must expose the OIDC
  discovery document with authorization, token, JWKS and revocation
  endpoints over HTTPS on the same origin as `[kanidm] url` (Kanidm
  does; ES256-signed ID tokens, `prompt=login`, token revocation and
  refresh tokens are used). Plain HTTP is accepted only for a loopback
  redirect URI in development.
- **Tokens stay server-side.** The browser receives only opaque
  HttpOnly cookies (`__Host-kadmin_session`, plus the short-lived OIDC
  state and popup-marker cookies) and derived JSON (`user`,
  `sessionExpiresAt`, `writeUntil`, group names). See
  [Security](../README.md#security) for the cookie, CSRF, CSP and
  rate-limit rules.

## Dev container mode

With the testcontainer chain enabled (the development and docker
overlays), no manual Kanidm provisioning is needed:

- the dev chain creates the OAuth2 client `kanidm-admin` with redirect
  `http://localhost:4000/api/auth/oidc/callback` (strict redirect,
  loopback HTTP), the `idm_admins → openid profile groups_name` scope
  map, consent disabled, and reads its basic secret;
- it creates the service account `kanidm-admin-api`, adds it to
  `idm_admins` and generates a read-write API token;
- the provisioned `client_id`, `client_secret`, `redirect_uri` and
  `api_token` are placed in the effective runtime settings.

Sign-in in dev goes through Kanidm's own login page: open
`http://localhost:4000` and use **Sign in with Kanidm** with the
recovered dev credentials (the built-in admin credentials are recovered
at startup and logged at `debug` level — run with `RUST_LOG=debug`).
The app's login page has no password form.

Because a recovered generated-password session is not reauth-capable at
Kanidm (`prompt=login` answers `SessionMayNotReauth`), the dev overlays set
the maximum write window, `write_window_secs = 3600` (the base config keeps
the 600 s default), so the built-in dev account can write for an hour
without step-up; production should use a real account with
password/TOTP/passkey for full step-up testing. Only members of the
configured `admin_groups` (`idm_admins`) pass the authorization endpoint —
the dev `admin` account does not and is refused by Kanidm. The dev Kanidm UI
is at `https://localhost:4001`. See
[Running in containers](containers.md#dev-testcontainers) for the
chain's settings.
