# Security Audit — kanidm-admin

- **Target:** `kanidm-admin` v1.0.1 (commit `907b95a`)
- **Remediation branch:** `security/audit-remediation`
- **Date:** 2026-12-26
- **Remediation status: all 30 findings addressed** — see the
  [Remediation log](#remediation-log-branch-securityaudit-remediation) at the end of this
  document, including the accepted residual advisories and the verification record.
- **OIDC follow-up (`feature/oidc-auth`):** password sign-in was then replaced by Kanidm OIDC
  sign-in with an admin-group gate and a service-account API token; see
  [OIDC authentication follow-up](#oidc-authentication-follow-up-featureoidc-auth) at the end
  for the changed trust model, security review, verification and residual risks.
- **Scope:** entire repository — Rust/Axum backend (`app/src`, ~11.4k LOC), TypeScript/Lit SPA
  (`app/ui`, 180 files), build scripts, container/compose definitions, CI workflows,
  configuration defaults, and the resolved dependency graph (593 crates, 219 npm packages).
- **Method:** manual source review in six parallel work packages (auth/session, proxy/authorization,
  customization, HTTP surface/deployment, frontend, dependencies), followed by independent
  reproduction of the two highest-impact bypasses by compiling the exact shipped code, live
  advisory queries against the OSV.dev API for every locked dependency version, and line-by-line
  verification of every High/Medium finding against the repository.
- **Result:** no unauthenticated remote code execution or auth bypass found. One unauthenticated
  write API + one sanitizer bypass chain into stored same-origin XSS, one allowlist bypass, one
  vulnerable TLS dependency, and a set of hardening gaps. Findings are listed by severity with
  confidence and reproduction status.

> **Important context:** at audit time `ARCHITECTURE.md` was stale — it still described a
> stubbed auth and a TypeScript-only frontend with no proxy. The shipped application is a
> full-stack console with cookie-based Kanidm sessions, a reverse proxy to Kanidm, and a
> customization upload feature. This audit reflects the actual code at commit `907b95a`, not
> that document; `ARCHITECTURE.md` was rewritten to match the shipped app during remediation.
>
> The findings and their index below are preserved as the **audit record of commit `907b95a`**;
> the "Status" column there describes audit-time confirmation, not remediation. Remediation is
> mapped finding-by-finding in the [Remediation log](#remediation-log-branch-securityaudit-remediation).

---

## 1. Trust model (as implemented)

- The backend authenticates a user against Kanidm with username/password and stores the raw
  Kanidm JWS session token in an `HttpOnly; Secure; SameSite=Strict; Path=/api` cookie
  (`kadmin_session`). The browser only sees derived JSON.
- Every proxied call re-attaches the user's token as a Bearer credential; **Kanidm ACLs are the
  sole authorization authority**. The app has no server-side "is admin" gate; the SPA's section
  visibility is cosmetic.
- Local controls in front of the proxy: a path/method allowlist, a write-privilege ("reauth")
  precheck on POST/PUT/PATCH/DELETE, and bulk-request caps.
- The customization feature (`/api/customization*`, `/customization/*`, `/design`) is
  **documented in-code as unauthenticated** ("until the real Kanidm OIDC integration lands").
  It is enabled by default outside production.

---

## 2. Findings index

| ID | Severity | Finding | Status |
|----|----------|---------|--------|
| KA-01 | **High** | Unauthenticated customization management API (default-on outside production) | Confirmed |
| KA-02 | **High** | SVG deny-list sanitizer bypass → stored same-origin XSS | Confirmed (reproduced) |
| KA-03 | **High** | Compiled, reachable vulnerable dependencies (`rustls-webpki` CVE-2026-111943 + others) | Confirmed (OSV) |
| KA-04 | **Medium** | Proxy path allowlist bypass via dot-segment normalization | Confirmed (reproduced) |
| KA-05 | **Medium** | No HTTP security headers anywhere (CSP, nosniff, frame-ancestors, HSTS, Referrer-Policy) | Confirmed |
| KA-06 | **Medium** | Proxy follows upstream redirects (SSRF pivot) | Code-confirmed, runtime impact check |
| KA-07 | **Medium** | No login/reauth rate limiting or lockout at the app layer | Confirmed |
| KA-08 | **Medium** | Unauthenticated customization storage abuse (disk exhaustion, variant flood, O(n²) sanitizer, no magic-byte check, buffered upload) | Confirmed |
| KA-09 | **Medium** | Build/supply-chain integrity: stale `Cargo.lock`, unpinned base images & actions, no dep scanning, CI input interpolation, `bun install` in `build.rs` | Confirmed |
| KA-10 | **Medium** | Container hardening: image runs as root; dev compose mounts the Docker socket | Confirmed |
| KA-11 | Low | Unauthenticated `/api/status` discloses Kanidm URL + version; uncached upstream probe per call | Confirmed |
| KA-12 | Low | Unverified JWS payload trusted for local session view and prechecks | Confirmed, fail-safe |
| KA-13 | Low | Cookie shadowing/first-match parsing; no `__Host-` prefix | Confirmed |
| KA-14 | Low | CSRF defense is `SameSite=Strict` only (no Origin check); forced logout via 401 | Confirmed |
| KA-15 | Low | Upstream error text reflected to clients; auth responses lack `Cache-Control: no-store` | Confirmed |
| KA-16 | Low | `kanidm.url` scheme unvalidated (cleartext if `http://`); `verify_ca=false` disables CA + hostname checks | Confirmed |
| KA-17 | Low | Bulk `encode_id` leaves `.`/`..` unencoded (path normalizes to collection) | Confirmed |
| KA-18 | Low | Customization store: non-atomic image+meta write, fixed temp names, symlink/TOCTOU reads | Confirmed (local precondition) |
| KA-19 | Low | SVG sanitizer still permits DOCTYPE/ENTITY, `<style>` blocks, external resource refs | Code-confirmed, browser-dependent |
| KA-20 | Low | Dev testcontainer logs generated admin passwords at warn level | Confirmed |
| KA-21 | Low | Default bind `0.0.0.0:4000` plain HTTP; `Secure` cookie requires a TLS terminator | Confirmed |
| KA-22 | Info | No server-side admin gate — Kanidm ACLs are the only authority | By design; document |
| KA-23 | Info | Unknown `/api/*` paths return 200 + SPA shell | Confirmed |
| KA-24 | Info | Inline anti-FART theme script has no nonce/hash for a future CSP | Confirmed |
| KA-25 | Info | `.dockerignore` lacks `.git`; Dockerfile comment about "no git dependencies" is inaccurate | Confirmed |
| KA-26 | Low | `appsettings.local.toml` is not git-ignored despite the loader comment | Confirmed |
| KA-27 | Low | Write-window step-up precheck is method-based; Kanidm's mutating GET endpoints bypass the prompt | Confirmed |
| KA-28 | Low | Proxy response buffering has no size cap; no inbound timeouts/concurrency limits | Confirmed |
| KA-29 | Low | Failed logout leaves a valid server session while the SPA reports signed-out | Confirmed |
| KA-30 | Info | Status probe follows redirects; `APP_ENV` interpolated into config path; JSON parsed before auth on bulk-delete | Confirmed |

---

## 3. Detailed findings

### KA-01 — Unauthenticated customization management API  (High)

**Where:** `app/src/customization/handlers.rs:54-70` (`management_router`: `PUT`/`DELETE /api/customization/{slot}`,
`POST /api/customization/themes/{mode}`, `DELETE /api/customization/themes/{mode}/{name}`,
`PUT /api/customization/theme/{mode}`), mounted in `app/src/main.rs:82` whenever
`[customization] page.enabled` is true; default is `true` (`app/src/settings/customization.rs:47-52`).
Only `app/appsettings.production.toml` sets `page.enabled = false`; the base config, the
development overlay and the docker overlay all leave it on.

**Evidence:** none of the handlers in `management_router` extract a session cookie, call
`cookie_token`, decode the token, or check a group (`upload_handler` at `handlers.rs:216`,
`upload_variant_handler` at `:261`, `select_variant_handler` at `:302`, `delete_handler` at `:247`,
`delete_variant_handler` at `:319`). The module header (`handlers.rs:26-27`) states:
"Caveat (accepted in the design): endpoints are unauthenticated until the real Kanidm OIDC
integration lands." The SPA route is equally public (`app/ui/src/app-component.ts:161-174`).

**Exploit (no credentials needed):**
1. `POST /api/customization/themes/light` with multipart `file=@evil.css` (Content-Type `text/css`).
2. `PUT /api/customization/theme/light` body `{"name":"evil.css"}`.
3. Every visitor now loads `/customization/theme-light.css` via `theme-override-loader.ts`
   (imported globally in `app-component.ts:14`) — attacker CSS controls the whole app shell for
   every user, including authenticated admins. Arbitrary CSS enables full-page UI redressing /
   credential-phishing overlays, external `@import`/`url()` callbacks (tracking), and hiding of UI.
   Separate slots (`logo-light`, `favicon-light`, …) can be replaced or deleted.
4. Because management endpoints are also exposed to anyone on the network, `DELETE` operations
   can wipe branding, and `POST` variants can be used to fill disk (see KA-08).

**Impact:** persistent, zero-interaction UI compromise of all users; global defacement/phishing.
Chained with KA-02 it becomes arbitrary same-origin script execution against authenticated
sessions. Conditional on `page.enabled = true` — the default for local (`APP_ENV` unset →
`development`) and the docker dev overlay; the production overlay disables the mutating routes
(serving and the manifest stay mounted, `handlers.rs:78-84`).

**Fix:** require a valid session and an admin-authorizing group (or at minimum the write
privilege step-up) on every mutating route; default `page.enabled` to `false` in the base config;
add an `Origin`/`Content-Type` check; ideally move customization management behind Kanidm's own
authentication rather than the documented "unauthenticated until OIDC" placeholder.

---

### KA-02 — SVG sanitizer bypass → stored same-origin XSS  (High)

**Where:** `app/src/customization/sanitize.rs` (deny-list sanitizer applied at write time in
`store.rs:484-489`), served as `image/svg+xml` from `handlers.rs:328-379`.

**Root cause:** the sanitizer is a hand-rolled deny-list over raw tag/attribute text:
- tag names are compared after `to_ascii_lowercase` against exactly five names
  (`BLOCKED_TAGS`, `sanitize.rs:15,35`) — namespace prefixes are not stripped;
- attribute names starting with `on` are removed and `href`/`xlink:href` values are checked for a
  literal `javascript:` prefix (`sanitize.rs:177-190`) — only a leading-whitespace trim is done
  (`:188`); XML character references (`&#106;`, `&#9;`) and embedded control whitespace are not
  decoded/normalized, and `attributeName`/SMIL-driven attributes are never inspected;
- `<style>` element content is not scanned at all.

**Reproduced** by compiling the shipped `sanitize.rs` verbatim and feeding payloads through
`sanitize_svg` (output unchanged in every case; see §6):

```
<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="http://www.w3.org/2000/svg"><s:script>alert(1)</s:script></svg>
<svg xmlns="http://www.w3.org/2000/svg"><a href="&#106;avascript:alert(document.domain)"><text>x</text></a></svg>
<svg xmlns="http://www.w3.org/2000/svg"><a id="a"><text>x</text><set attributeName="href" to="javascript:alert(1)"/></a></svg>
<svg xmlns="http://www.w3.org/2000/svg"><a id="a"><text>x</text><animate attributeName="href" values="javascript:alert(1)" begin="0s"/></a></svg>
```

The `<s:script>` element resolves to the SVG namespace `script` element in an XML-parsed SVG
document and executes when the SVG is opened as a top-level document; the entity-encoded `href`
decodes to `javascript:` in the XML parser and runs on click; SMIL `<set>`/`<animate>` rewrites
`href` to a script URL.

**Exploit:** upload the payload through KA-01 (or a legitimate admin upload), then lure a user to
`https://<app>/customization/logo-light` (or replace a logo/favicon so users click the image).
The script runs on the **application origin** and can call `/api/*` with the victim's cookie
(cookie `Path=/api` is sent by same-origin fetch), reading `/api/auth/session`,
`/api/auth/profile` and performing proxied Kanidm writes while the write window is open. Uploads
loaded only via `<img>` do not execute scripts, so the practical trigger is direct navigation or
`<object>`/`<iframe>` embedding.

**Fix:** replace the text scanner with a real XML parser + allow-list policy (or a maintained
sanitizer such as `ammonia`'s SVG/profile subset), reject DOCTYPE/ENTITY, forbid all `<script>`
in any namespace, forbid `on*` on every element, validate href schemes after XML entity decoding,
reject SMIL elements or check `attributeName`, and serve customization SVGs under a sandbox CSP
(`Content-Security-Policy: default-src 'none'; sandbox; style-src 'unsafe-inline'`) plus
`X-Content-Type-Options: nosniff` and `Content-Disposition: attachment` where appropriate.

---

### KA-03 — Compiled vulnerable dependencies  (High)

The lockfile pins versions with published advisories; several are on the trust path or parse
untrusted input. Every advisory below was returned by OSV for the exact locked version; the
compiled/binary reachability was verified with `cargo tree` on a scratch copy.

| Crate (locked) | Advisory | Summary | Fixed in | Reachability |
|---|---|---|---|---|
| `rustls-webpki 0.103.15` | [RUSTSEC-2026-0382](https://rustsec.org/advisories/RUSTSEC-2026-0382.html) / CVE-2026-111943 | Accepts distrusted emSign intermediates whose private keys are well known | 0.103.16 | **Compiled**, TLS trust path for the Kanidm bearer-token channel |
| `rustls 0.23.44` | RUSTSEC-2026-0285, -0346, -0347, -0348, -0349 | Handshake boundary, `Debug` secret exposure, ECH leak/downgrade, Brotli alloc | 0.23.46 | Compiled (reqwest, bollard) |
| `serde_json 1.0.151` | RUSTSEC-2026-0650, -0649, -0659 | Stack overflow on crafted `Value` (RawValue depth bypass); RawValue validation; bool map key UB | 1.0.157 | Compiled; parses untrusted JSON (`Json<_>` extractors, `error_map.rs:62`) |
| `tokio 1.53.1` | RUSTSEC-2026-0386 | `AsyncFd` I/O-safety unsoundness | 1.53.3 | Compiled (runtime) |
| `rsa 0.9.10` | RUSTSEC-2023-0071 / CVE-2023-49092 | Marvin timing side channel | 0.9.x unfixed; 0.10.0 | Compiled via `kanidm_proto`/`kanidm_client` crypto stack |
| `crypto-bigint 0.5.5` | RUSTSEC-2026-0387 | Non-constant-time arithmetic | 0.7.6 | Compiled (ECC/P-384) |
| `url 2.5.8` | RUSTSEC-2026-0592 | `Url::origin()` stack overflow | 2.5.9 | Compiled; app does not call `origin()` |
| `cookie 0.18.2`, `rustix 1.1.4`, `block-buffer 0.11.0` | RUSTSEC-2026-0594, -0486, GHSA-qwgh-2vcv-g2f7 | fork nonce reuse (axum not affected), xattr init, panic OOB | 0.18.3 / 1.1.6 / 0.12.1 | Compiled, low exposure |
| `gix 0.86.0` | GHSA-q54r-jf2p-rfr2 (High) | Untrusted `.git/config` disables path protections | 0.90.0 (a plain `cargo update` only reaches 0.87.1) | Build-script subgraph only |
| `astral-tokio-tar 0.6.4`, `heapless 0.8.0`, `faster-hex 0.10.0` | RUSTSEC-2026-0440 + 9 unsoundness advisories + -0306 | Unmaintained tar crate ships in the default image; unsoundness | varies | `faster-hex` build-only; `astral-tokio-tar` compiled via default `testcontainer` feature |

**Why it matters:** `rustls-webpki` is the certificate-verification path for every outbound TLS
connection to Kanidm carrying an admin bearer token — a machine-in-the-middle with a cert chaining
through the leaked emSign intermediates is silently accepted. `serde_json`'s stack-overflow bug is
reachable from request JSON and upstream response parsing.

**Fix:** `cargo update -w` (resolves to `rustls-webpki 0.103.17`, `rustls 0.23.49`,
`serde_json 1.0.157`, `tokio 1.55.0`, `rsa 0.10.0`, `crypto-bigint 0.7.12`, `url 2.5.9`, …),
commit the refreshed `Cargo.lock`, then re-run a dependency scan in CI. Residual after update:
`gix` (needs ≥0.90.0), `heapless` (held at 0.8.0), and the unmaintained `astral-tokio-tar`
(consider moving `testcontainer` out of default features).

---

### KA-04 — Proxy allowlist bypass via dot-segment normalization  (Medium)

**Where:** `app/src/proxy/handler.rs:40-49` takes the raw request `path_and_query`, strips
`/api/kanidm`, and passes it to `is_allowed` (`allowlist.rs:12-22`) which only checks
`starts_with("/v1/")` / `starts_with("/scim/v1/")` / `starts_with("/ui/images/")`. The same raw
string is then concatenated into the upstream URL in `forwarder.rs:98`
(`format!("{}{}", base_url, path_and_query)`), where `url::Url::parse` **normalizes dot segments**,
including percent-encoded `%2e%2e`.

**Reproduced** with the exact locked `url 2.5.8`:

| Request path | Allowlist check | Upstream after normalization |
|---|---|---|
| `/v1/../ui/login` | passes (`/v1/`) | `/ui/login` |
| `/v1/%2e%2e/ui/login` | passes | `/ui/login` |
| `/v1/%2e%2e/%2e%2e/oauth2/token` | passes | `/oauth2/token` |
| `/v1/./person` | passes | `/v1/person` |

**Exploit:** an authenticated user calls `GET/POST /api/kanidm/v1/%2e%2e/<path>` to reach Kanidm
endpoints outside the intended allowlist (e.g. `/ui/*`, `/oauth2/*`, `/raw/*`) with their own
bearer token; the method restriction around `/ui/images/` (GET/HEAD only) can also be escaped by
routing through `/v1/` and traversing back. The Bearer token is still attached and still validated
by Kanidm, so authorization remains Kanidm's ACLs; the allowlist's protective value is what is
bypassed. (The URL host cannot be overridden — the path always starts with `/`.)

**Fix:** parse the request path into `url::Url` (or a normalized path type) once, reject any
segment equal to `.`/`..`/empty or containing `\`/`%2e`-decoded dots, then run `is_allowed` on
the *parsed, normalized* path and forward that exact path (never re-concatenate raw input).

---

### KA-05 — No HTTP security headers anywhere  (Medium)

**Where:** repo-wide grep finds no `Content-Security-Policy`, `X-Content-Type-Options`,
`X-Frame-Options`/`frame-ancestors`, `Referrer-Policy`, `Strict-Transport-Security`, or
`Permissions-Policy` anywhere (grep result: zero hits). `routes.rs:61-73` (API router),
`routes.rs:100-110` (disk static), `routes.rs:157-170` (embedded static) and
`customization/handlers.rs:344-351,372-379` (served assets) set only `Content-Type` and
`Cache-Control`; no `tower_http` middleware layer is installed (`Cargo.toml:11` enables only
`fs`/`cors` features; `CorsLayer` is never used).

**Impact:** clickjacking/frame embedding of the admin console; no CSP mitigating the SVG XSS of
KA-02 or any future injection; MIME sniffing of uploaded assets (`image/png` served with no
`nosniff`); no HSTS on a TLS deployment; referrer leakage of URL paths to third parties.
This is a hardening gap that amplifies KA-01/KA-02.

**Fix:** add a response-header layer (or `tower_http::set_header::SetResponseHeaderLayer`) for
`Content-Security-Policy` (default-src 'self'; script-src 'self' plus a nonce for the anti-FART
inline script; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'),
`X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Permissions-Policy`, HSTS when
served over TLS, and a sandbox CSP on `/customization/*` responses.

---

### KA-06 — Proxy follows upstream redirects  (Medium)

**Where:** `app/src/proxy/forwarder.rs:69-88` builds a reqwest client with only a timeout; no
`redirect(Policy::none())`. Reqwest's default follows up to 10 redirects server-side. Sensitive
headers are stripped on cross-host redirects by reqwest, so the bearer token is not leaked to the
redirect target, but the response body of the redirect target is buffered and returned to the
client — an SSRF pivot from the app server to internal hosts if any reachable Kanidm endpoint can
be made to redirect to an attacker-chosen URL. Also changes status semantics (3xx not preserved).

**Fix:** `.redirect(reqwest::redirect::Policy::none())` and map 3xx to the client as-is. The
unauthenticated status probe (`status.rs:210-232`) shares the same default redirect behaviour
(see KA-30).

---

### KA-07 — No login/reauth rate limiting  (Medium)

**Where:** `app/src/auth/handlers.rs:137-171` (login) and `:210-270` (reauth) perform one Kanidm
auth call per request with no app-level throttle, backoff, lockout, or per-IP cap; `bulk.rs:124`
similarly allows unlimited step-up-amplified operations. Kanidm's own soft-lock provides partial
mitigation but the console neither tracks nor enforces it.

**Impact:** online password guessing against any Kanidm account through the login endpoint, and
password guessing against a stolen read/write session for the reauth endpoint.

**Fix:** add per-IP and per-username token buckets on login/reauth (e.g. `tower_governor`),
log and surface repeated failures, and consider a small exponential delay.

---

### KA-08 — Unauthenticated customization storage abuse  (Medium)

**Where/evidence:**
- Upload bytes are read fully into memory before the size check:
  `handlers.rs:233-238` (`field.bytes().await`), size check later in `store.rs:474-481`
  (per-upload limit 512 KiB, but the request body is only bounded by axum's 2 MB default).
- No magic-byte/content validation: any bytes accepted with `Content-Type: image/png` and served
  back as `image/png` (`store.rs:456-500`, `handlers.rs:372-379`).
- Unlimited theme variants, no cap and no cleanup: `store.rs:278-315`; each upload creates a file;
  `list_variants` scans the directory on every manifest/serve call (`store.rs:220-237`).
- The SVG sanitizer is quadratic: `skip_block` lowercases and re-searches the whole remaining
  document for every blocked tag (`sanitize.rs:80-87`) → O(n²) worst case (measured ≈189 ms for a
  crafted 512 KiB SVG), synchronous inside the async handler.
- No per-IP upload limit; disk exhaustion is reachable by anyone while the management API is
  exposed (KA-01).

**Fix:** stream multipart with an early limit, check magic bytes + dimension rules, cap variant
count and total store size, add cleanup of orphan temp files, and make sanitization linear-time
(single pass, bounded input) — ideally all moot once the management API is authenticated.

---

### KA-09 — Build/supply-chain integrity gaps  (Medium)

- **Stale lockfile:** `Cargo.lock:2969-2970` records `kanidm-admin 1.0.0` while
  `app/Cargo.toml:3` is `1.0.1`; `cargo metadata --locked` fails with "cannot update the lock file"
  and the Dockerfile's `cargo build` (without `--locked`, `Dockerfile:58,70`) silently rewrites
  the lock, so the audited lockfile is not what a clean image is built from.
- **Unpinned base images:** `Dockerfile:13,27,75` use floating tags (`oven/bun:1-debian`,
  `rust:1-bookworm`, `debian:bookworm-slim`) not digests.
- **Unpinned CI actions:** `.github/workflows/release.yml` and `pipelight.yml` use mutable tags
  (`actions/checkout@v4`, `docker/build-push-action@v6`, `softprops/action-gh-release@v2`, …);
  no `permissions:` block in `pipelight.yml`.
- **CI input interpolation:** `release.yml:48-49` interpolates `${{ inputs.version }}` directly
  into a shell script (privileged `workflow_dispatch` trigger — injection risk is that of the
  triggerer, still worth env-passing).
- **No automated dependency scanning:** no `cargo audit`/`bun audit` in CI, no Dependabot/Renovate,
  no `deny.toml`.
- **`build.rs:116-125`** runs `bun install` (without `--frozen-lockfile`) during a plain
  `cargo build`, executing package install scripts from whatever the registry/lockfile resolves.
- **`[patch.crates-io]`** pulls `bisync` from a personal GitHub fork (correctly rev-pinned to a
  full SHA); network dependency at build time.
- **No committed secrets** were found in the working tree or git history (`.env` gitignored,
  `.env.example` placeholder-only); the only "PRIVATE KEY" hit is a test assertion in
  `mail_certs.rs:126`.

**Fix:** `cargo update -w` + commit the lock and add `--locked`; pin images by digest; pin
actions by full SHA; pass workflow inputs through `env:`; add `cargo audit`/`bun audit` (or OSV
scanner) to CI; use `bun install --frozen-lockfile` in `build.rs`.

---

### KA-10 — Container hardening  (Medium)

- `Dockerfile:75-100` never sets `USER`, so the app runs as root in the runtime image; any
  server-side process compromise yields root inside the container.
- `docker-compose.testcontainers.yml:20` mounts the host Docker socket into the container
  (`/var/run/docker.sock`) for the dev chain — combined with root, any server-side compromise in
  that dev setup becomes host Docker control (defense-in-depth; neither KA-01 nor KA-02 alone
  gives server-side code execution).
- The default (no-arg) image includes the `testcontainer` feature, i.e. the dev container driver
  and the unmaintained `astral-tokio-tar` ship in the `latest` tag.

**Fix:** add a non-root `USER`, drop capabilities, use the `-customization` feature variant for
production images, and keep the Docker-socket mount strictly to local dev.

---

### KA-11 — Unauthenticated `/api/status` info disclosure  (Low)

`GET /api/status` (`routes.rs:65-68`, handler `status.rs:272-279`) is unauthenticated and returns
`kanidm_url` (effective Kanidm base URL, `status.rs:154`) plus client/server versions and support
range, and performs one outbound probe to Kanidm per request with no cache (reachability oracle /
request amplification). **Fix:** drop the URL from the public payload or gate it, and cache the
probe for a few seconds.

### KA-12 — Unverified JWS payload trusted locally  (Low)

`decode_user_auth_token` (`auth/token.rs:36-45`) splits/decodes/parses the JWS payload without
verifying the signature; `/api/auth/session` returns its claims, and the proxy/reauth/bulk
prechecks trust its expiry and write-window. Tampering only affects the caller's own session
(every forwarded call re-verifies at Kanidm; the write precheck defaults to requiring privilege),
so it is fail-safe, but the session endpoint can show a forged identity to the browser.
**Fix:** document the invariant; optionally verify against Kanidm (`whoami`) on session fetch.

### KA-13 — Cookie parsing / shadowing  (Low)

`cookie.rs:36-42` takes the first `kadmin_session=` pair in the header; no `__Host-` prefix, so a
cookie set by a sibling subdomain with a more specific path can shadow the session. **Fix:** use
`__Host-kadmin_session` (Path=/) or reject ambiguous duplicate cookies.

### KA-14 — CSRF residual  (Low)

State-changing routes rely solely on `SameSite=Strict` (`cookie.rs:16-25`) with no `Origin`
check; same-site sibling subdomains and older clients can craft same-site requests. A 401 from
the proxy clears the cookie (`handler.rs:138-141`), permitting forced-logout. **Fix:** check
`Origin`/`Sec-Fetch-Site` on mutating `/api/*` requests; don't clear the cookie on proxy 401
unless the caller asks.

### KA-15 — Error text reflection and caching  (Low)

`proxy/error_map.rs:52-82` reflects up to 200 chars of raw upstream body into the client error
envelope (and an unbounded JSON `error` string); auth session/profile responses
(`auth/handlers.rs:165-170,189`, `profile.rs:55-62`) lack `Cache-Control: no-store`. **Fix:**
normalize/limit error messages; add `Cache-Control: no-store` to auth responses.

### KA-16 — Kanidm URL scheme / TLS options  (Low)

`settings/kanidm.rs` accepts any URL; `http://` sends the password and bearer token in cleartext
to Kanidm. `verify_ca = false` disables both CA and hostname verification in all three HTTP clients
(`forwarder.rs:71-75`, `ops.rs:106-108`, `status.rs:210-212`); `ca_path` *adds* a root rather than replacing the
system store. **Fix:** warn/fail on non-HTTPS URLs (except explicit dev flag); isolate
`verify_ca=false` to dev config; document CA behavior.

### KA-17 — Bulk id `.`/`..` not encoded  (Low)

`proxy/bulk.rs:77-100` treats `.` as unreserved, so an id `..` yields `/v1/person/..`, which the
URL parser normalizes to `/v1/`. Not an escalation (ids come from the authenticated caller and
all `/v1` is already allowed) but breaks the documented contract. **Fix:** reject ids equal to
`.`/`..` and empty ids.

### KA-18 — Customization store races/symlinks  (Low)

`store.rs:493-497` writes the image then the `.meta` sidecar non-atomically; temp names are fixed
(`.{slot}.tmp`, `.selection.json.tmp`), so concurrent requests can collide; `read`/`read_variant`
follow symlinks and trust the stored selection name (`store.rs:402-412`, `518-526`). Only
exploitable with a pre-existing local foothold in the store directory. **Fix:** single atomic
rename pair under a lock, unpredictable temp names, `O_NOFOLLOW`/canonicalize checks.

### KA-19 — Sanitizer leaves XML prologue/DOCTYPE/entities and `<style>`  (Low, browser-dependent)

The sanitizer passes `<!DOCTYPE ... [<!ENTITY ...>]>` through (`tag_end` treats it as a tag;
`skip_block` is not involved) and never scans `<style>` content or external references. Whether an
external entity is fetched depends on the browser's XML parser (Chromium-based browsers do not
load external entities by default; some contexts may); `<image href="https://…">`,
`<use href="…">`, `@import url(...)` survive and leak requests when the SVG is opened directly.
**Fix:** strip DOCTYPE/ENTITY and forbid external references in the allow-list policy; this is
subsumed by the KA-02 sanitizer replacement.

### KA-20 — Dev passwords logged  (Low)

`testcontainer/kanidm.rs:383-395` logs the generated admin password at `warn` on startup; that
code path is part of the default feature set of the published `latest` image (though only runs
when testcontainers are enabled). **Fix:** don't log the password, or only at `debug`, and only
in the testcontainer feature.

### KA-21 — Plain HTTP default bind  (Low)

`appsettings.toml:1-2` binds `0.0.0.0:4000` with no TLS in the process; the session cookie is
hard-coded `Secure` (`cookie.rs:16-18`), so a direct HTTP deployment breaks session delivery and
password/reauth bodies travel in cleartext. Document that a TLS reverse proxy is mandatory
(fail closed or log a startup warning when `APP_ENV=production` and no proxy is configured).

### KA-22 — No server-side admin gate (Info, by design)

Any Kanidm account that can authenticate gets the proxy under the allowlist; the app never checks
group membership server-side (the profile's group list is cosmetic section gating in
`app/ui/src/shared/access/section-access.ts`). This is only safe if Kanidm ACPs restrict what
each account may call. **Recommendation:** document this trust model prominently and consider a
server-side configured admin-group check for defense in depth.

### KA-23 — Unknown `/api/*` paths serve the SPA  (Info)

`routes.rs:104-107,148-152` fall back to `index.html` for any extension-less path, so
`GET /api/nope` returns 200 HTML. Confusing for clients; ensure clients treat non-JSON as errors.

### KA-24 — Inline anti-FART script needs a nonce when CSP lands  (Info)

`index.html:16-20` contains an inline anti-FART theme script. It works today (it reads
`kanidm-theme`, matching `theme.service.ts:228`) but carries no nonce/hash, so the CSP proposed in
KA-05 must account for it: add a per-response nonce or move it to an external/hashed script.
(A previous draft claimed it read a stale key — that was wrong; the key matches.)

### KA-25 — Docker context and stale comment  (Info)

`.dockerignore` omits `.git/` (build context includes repository metadata); `Dockerfile:31`
claims "no git dependencies" although `[patch.crates-io]` pulls the bisync fork. **Fix:** add
`.git` to `.dockerignore`, update the comment.

### KA-26 — `appsettings.local.toml` is not git-ignored  (Low)

`.gitignore` lists `.env` and `*.local` but not `appsettings.local.toml`
(`git check-ignore app/appsettings.local.toml` → not ignored), while `settings/loader.rs:53-57`
loads it as layer 3 and labels it "personal overrides (gitignored)". A developer's local config
(which can contain a personal Kanidm URL, CA path, or feature toggles such as
`customization.page.enabled`) can be committed by accident and supersede production defaults if it
lands in the image/context. **Fix:** add `appsettings.local.toml` (or `appsettings.*.local.toml`) to
`.gitignore`.

### KA-27 — Write-window precheck is method-based  (Low, not an authz bypass)

`proxy/handler.rs:70-83` requires an active write window only for `POST/PUT/PATCH/DELETE`. Kanidm
has state-changing **GET** endpoints — the SPA itself calls them, e.g.
`GET /v1/person/{id}/_credential/_update_intent` (`person.service.ts:172-183`) and
`GET /scim/v1/Person/{id}/_message/_send_test` (`message.service.ts:60-68`) — so they execute
without the client-side step-up prompt (the reauth modal is only triggered by the SPA's
`withStepUp` on write methods). Kanidm still enforces `AccessScope::ReadWrite` server-side, so
this is a UX/invariant gap, not a privilege escalation. **Fix:** classify mutating paths
(known `_`-prefixed action endpoints) as writes in the precheck, and have the SPA request
step-up for them too; or document that the precheck is advisory.

### KA-28 — Proxy response buffering has no size cap  (Low)

`forwarder.rs:124-127` reads the upstream body with `response.bytes().await` (unbounded), while
request bodies are capped at 10 MB; `axum::serve` runs with no request timeout and no
concurrency limit. A large upstream response (e.g. an export/list endpoint) or many slow clients
can exhaust memory. **Fix:** stream or cap the response (e.g. `Content-Length`/streaming with an
8–32 MB limit), and add `tower_http::timeout::TimeoutLayer` + `ConcurrencyLimitLayer`.

### KA-29 — Failed logout leaves a valid session while the UI shows signed-out  (Low)

Backend: on a Kanidm-unreachable logout the cookie is deliberately kept and a 502 returned
(`auth/handlers.rs:192-207`). Frontend: `signOut()` nevertheless calls `resetState()` in a
`finally` (`auth.service.ts:203-209`), and the session indicator only redirects to `/` after
`signOut()` resolves — so on failure the user sees a signed-out UI while the `HttpOnly` cookie
still holds a valid Kanidm session (usable by a later reload or by an attacker with page access).
**Fix:** surface the failure and don't clear local state / navigate until logout succeeds (or
retry), or mark the session "logout pending" and retry before allowing further interaction.

### KA-30 — Miscellaneous code-path observations  (Info)

- `/api/status` probe (`status.rs:210-232`) uses a default reqwest client, so it follows up to 10
  redirects for each unauthenticated call (2 upstream requests per client call; SSRF pivot same
  as KA-06, from an unauthenticated route). Add `.redirect(Policy::none())` and cache the probe.
- `APP_ENV` is interpolated raw into the config file path (`loader.rs:44-53`):
  `appsettings.{env}`; only server-side env can set it (not attacker-controlled), but path
  traversal characters in the variable are not rejected. Validate `APP_ENV` to a safe charset.
- `/api/bulk-delete` deserializes the JSON body before checking the session (`bulk.rs:107-132`;
  the extractor runs before the handler), like login/reauth; a 2 MB body is parsed for
  unauthenticated callers. Not a vulnerability by itself (axum's body cap applies) — noted for
  completeness.

---

## 4. Areas checked and cleared (verified non-issues)

- **Frontend XSS:** the SPA is genuinely Lit-escaped. Sweep of all 173 UI source files found
  **zero** `innerHTML`/`outerHTML`/`insertAdjacentHTML`/`document.write`/`eval`/`new Function`/
  `unsafeHTML`/`srcdoc`; 417 `html\`` templates escape interpolations by default; the single
  `unsafeSVG` (`ui-icon.ts:120`) is fed from a static closed `ICONS` map guarded by a key check.
  Route `:id` params are property-bound and `encodeURIComponent`-ed in all 175 API path builders.
  Server error text and Kanidm attribute values reach the DOM as text.
- **Frontend auth flows:** token never stored in `localStorage`/`sessionStorage` (only locale /
  theme / UI-preference keys, all re-validated on read); no `postMessage` listener; no
  `window.opener` use; three `target=_blank` links use `rel="noopener noreferrer"`; QR code is a
  module-only SVG data URL; no OIDC callback / `redirect_to` handling → no open redirect.
- **Token exposure:** the raw JWS never appears in a response body, log line, or error message;
  `Location`/`Set-Cookie`/CORS headers from upstream are not passed through.
- **Proxy SSRF via URL join:** host is fixed by `base_url` + path starting with `/`; `//host`,
  absolute URLs and `?`/`#` cannot change the host; only header `Content-Type` is forwarded
  (no `Authorization`/`Host`/`X-Forwarded-*` spoofing); hop-by-hop headers are not forwarded;
  request body is fully buffered and reframed (no request smuggling).
- **Proxy authz prechecks:** every `/api/kanidm/*`, `/api/bulk-delete`, `/api/auth/profile`
  path requires a valid session; writes require an active write window (default-deny if the
  precheck fails); logout revokes server-side first; login session-fixation semantics rely on
  Kanidm issuing the session (no caller-supplied session id).
- **Login error oracle:** uniform `invalid_credentials` for unknown user vs wrong password
  (Kanidm 1.11 returns `Denied` in both cases).
- **Static serving:** `ServeDir` rejects `..` path segments; embedded mode is an asset-map lookup;
  no dotfiles under `dist/`; source maps are dev-only.
- **Customization path traversal:** slot enum + strict variant-name sanitizer (`[a-z0-9._-]`,
  `.css` suffix, no `..`/separators); no arbitrary file overwrite from remote names; no header
  injection via content type (allow-listed types); no directory listing.
- **Upload type confusion:** management API only accepts `image/svg+xml`, `image/png` (slot) and
  `text/css` (variant); the stored content type is validated at upload and then trusted from the
  `<slot>.meta` sidecar on read (`store.rs:456-500`, `:524-526`) — an uploaded HTML file cannot be
  served as `text/html`.
- **CORS:** `CorsLayer` is never mounted — no `Access-Control-Allow-Origin` is emitted, so no
  cross-origin credentialed reads.
- **WebSocket surface:** `tokio-tungstenite` / axum `ws` are declared but unused (no CSWSH).
- **Secrets hygiene:** none committed in tree or history; `.env` is git-ignored; no credentials in
  the config schema. Note `appsettings.local.toml` is **not** actually ignored — see KA-26.
- **Dev containers:** the testcontainer chain's published ports are loopback-only and it exposes
  no extra host ports; the app service itself publishes `4000:4000` on all interfaces
  (`docker-compose.yml:15-16`, see KA-21).
- **No raw JWS in tests/fixtures** except deliberately generated test tokens.

---

## 5. Coverage gaps and limitations

- No live Kanidm instance or Docker daemon was available: findings that depend on Kanidm behavior
  or browser rendering are marked "runtime impact check" (KA-06 redirect pivot, KA-19 XXE/external
  refs, whether any reachable Kanidm endpoint redirects).
- The SVG bypasses were reproduced against the exact shipped `sanitize_svg` function (compiled
  verbatim and executed) and reasoned from the XML/SVG specification; they were not executed in a
  real browser in this environment. Payloads and outputs are in §6.
- Dependency advisories were queried from OSV.dev for every locked version (same corpus as
  `cargo-audit`, plus GHSA). `cargo-audit` itself is not installed and a full `cargo build` was
  not run (network fetch of the pinned `bisync` git dependency failed in this environment);
  reachability was verified with `cargo tree` on a scratch copy. Yanked-crate handling was not
  evaluated.
- Static analysis only — no DAST, fuzzing, or runtime instrumentation.
- Out of scope: the vendored `vendor/kanidm` reference mentioned in `ARCHITECTURE.md` (not present
  in this checkout), and the Kanidm server itself.

---

## 6. Reproduction appendix

### SVG sanitizer bypass (exact shipped code, compiled verbatim)

```
$ cp app/src/customization/sanitize.rs /tmp/sancheck/san.rs
$ cat > /tmp/sancheck/main.rs <<'EOF'
include!("san.rs");
fn main() {
  let p = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="http://www.w3.org/2000/svg"><s:script>alert(1)</s:script></svg>"#;
  println!("{}", sanitize_svg(p));
}
EOF
$ cd /tmp/sancheck && rustc --edition 2021 -O main.rs -o sancheck && ./sancheck
<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="http://www.w3.org/2000/svg"><s:script>alert(1)</s:script></svg>
```

Observed: every payload in KA-02 is returned **unchanged** by `sanitize_svg` (namespace-prefixed
script, numeric-entity `javascript:` href, SMIL `<set>`/`<animate>` href rewrite, `<style>` with
`@import`/`url()`).

### Proxy allowlist bypass (exact locked `url` crate)

```
$ url::Url::parse("https://localhost:8443/v1/%2e%2e/ui/login").path()
"/ui/login"
$ url::Url::parse("https://localhost:8443/v1/../ui/login").path()
"/ui/login"
```

### Dependency advisory spot check

```
$ curl -s -X POST https://api.osv.dev/v1/query \
    -d '{"package":{"name":"rustls-webpki","ecosystem":"crates.io"},"version":"0.103.15"}'
→ RUSTSEC-2026-0382 / CVE-2026-111943 ("Certificate verification may accept distrusted
   intermediates"), fixed 0.103.16
```

---

## 7. Recommended remediation order

1. **Lock down customization management** (KA-01): authenticate + authorize every mutating route,
   default `page.enabled=false` in the base config. This closes the zero-credential write path.
2. **Replace the SVG sanitizer** (KA-02, KA-19) and add a sandbox CSP for `/customization/*`.
3. **Refresh dependencies and the lockfile** (KA-03, KA-09): `cargo update -w`, commit the lock,
   add `--locked` to Docker builds, start scanning in CI.
4. **Normalize the proxy path before allowlist + forward** (KA-04) and disable upstream redirects
   (KA06).
5. **Add security headers** (KA-05), login/reauth throttling (KA-07), and upload resource limits
   (KA-08).
6. **Harden the deployment** (KA-10, KA-21): non-root user, pinned base images, documented TLS
   termination.
7. Schedule the Low/Info items; they are cheap and mostly one-line fixes.

---

*Audit phase: this document is the authoritative consolidated report; no source files were
modified during the audit itself. Remediation was performed separately on
`security/audit-remediation` and is recorded below.*

---

## Remediation log (branch security/audit-remediation)

All 30 findings are addressed on `security/audit-remediation`. Findings marked
**Fixed — defensively mitigated** retain a documented residual that is listed under
[Residual advisories and accepted risks](#residual-advisories-and-accepted-risks).

| ID | Status | What changed |
|----|--------|--------------|
| KA-01 | Fixed | `customization.page.enabled` now defaults to `false` in the base config and the production overlay (dev/docker overlays opt in). Every mutating `/api/customization*` handler requires a valid active session **and** a live write window (`401 session_expired` / `403 reauth_required`); `/design` requires login, the footer Design link appears only when authenticated and enabled, and SPA mutations are wrapped in `withStepUp`. Serving routes and the manifest stay public. |
| KA-02 | Fixed | The text scanner was replaced by a `roxmltree` parser allow-list sanitizer: well-formed XML only, DOCTYPE/DTD rejected, SVG-namespace root, allow-listed elements/attributes, `href` values checked after entity decoding (fragment or inline `data:image` on `<image>` only), SMIL/`<style>`/`<script>`/`<foreignObject>`/`<a>` etc. rejected, comments/PIs dropped, canonical re-serialization. `/customization/*` responses also carry a sandbox CSP. |
| KA-03 | Fixed — residual advisories accepted | `Cargo.lock` refreshed (`rustls-webpki 0.103.17`, `rustls 0.23.49`, `rsa 0.10.0`, `url 2.5.9`, `kanidm_client`/`kanidm_proto 1.12.4`, …) and `cargo audit` reports 0 vulnerabilities. Build-time `gix`/`heapless` and unmaintained `chrono`/`astral-tokio-tar` residuals are documented below. |
| KA-04 | Fixed | The upstream target is parsed and normalized with `url::Url` **before** the allowlist; dot-segment traversal, `//`, backslash, control chars and `%2f`/`%5c` are rejected, the allowlist runs on the normalized path, and exactly that path+query is forwarded (`proxy/allowlist.rs`). |
| KA-05 | Fixed | An outermost security middleware sets CSP (hash allow-list for the inline anti-FART script), `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Permissions-Policy` and HSTS on every response; `/customization/*` gets an extra sandbox CSP. |
| KA-06 | Fixed | The proxy reqwest client uses `redirect(Policy::none())`; 3xx status and body are preserved to the client. The status probe likewise does not follow redirects. |
| KA-07 | Fixed | In-memory sliding-window limiter: login 20/min per client IP + 10/min per normalized username; reauth 20/min per IP + 20/min per token user id; `429 too_many_requests` with `Retry-After`. (Per-process only — see residual.) |
| KA-08 | Fixed | Multipart fields are streamed with a per-file limit (`max_size_bytes`, default 512 KiB) and the body is capped at limit + 64 KiB; PNG magic bytes required; 50 variants per mode; parser-based linear sanitizer; uploads sit behind the authenticated management API. |
| KA-09 | Fixed — residual advisories accepted | `Cargo.lock` refreshed in this branch; Dockerfile builds `--locked`; base images digest-pinned; workflow actions SHA-pinned; release version inputs validated as semver and passed via `env:`; new `security.yml` runs `cargo audit` + `bun audit` on push/PR/weekly/manual; `build.rs` uses `bun install --frozen-lockfile`; `.gitignore` covers `appsettings.local.toml`, `.dockerignore` excludes `.git`. Residuals below. |
| KA-10 | Fixed — defensively mitigated | Runtime image sets `USER 10001:10001` and owns only `/workspace/app/customization` + `/workspace/app/logs`; published images drop the `testcontainer` feature (`--no-default-features --features customization`); the Docker-socket compose override is dev-only and now explicitly runs as root (`user: "0:0"`) so the production image stays non-root. |
| KA-11 | Fixed | The probe no longer follows redirects, its result is cached 5 s, and `kanidmUrl` is returned only when the request carries a valid, active session cookie. |
| KA-12 | Fixed | `GET /api/auth/session` re-validates the token with Kanidm `whoami` (401 when rejected, 502 when unreachable) before returning the local view; local JWS decode remains advisory and every proxied call is re-verified by Kanidm. |
| KA-13 | Fixed | Cookie renamed to `__Host-kadmin_session` (`Path=/`, no Domain); the parser accepts only a single, non-empty, well-formed token (duplicate/empty/bad-charset rejected). |
| KA-14 | Fixed — defensively mitigated | Mutating requests are checked against `Origin` (must match `Host` or the first `X-Forwarded-Host`) and `Sec-Fetch-Site` (same-origin/none when present); missing headers pass for non-browser clients; `SameSite=Strict` retained. Upstream 401 still clears the cookie (forced logout now requires same-origin); Host trust residual below. |
| KA-15 | Fixed | Upstream error text is normalized (control chars) and capped to 200 chars, including JSON `error` strings; every `/api/*` response carries `Cache-Control: no-store` from the security middleware (covered by unit tests). |
| KA-16 | Fixed | `[kanidm] url` must be `https` and is validated at startup (plain http/other scheme is a startup error); `verify_ca = false` logs a warning; the CA file is documented as additive to the system trust store. |
| KA-17 | Fixed | Bulk delete rejects empty, `.` and `..` ids before encoding. |
| KA-18 | Fixed — defensively mitigated | Store mutations are serialized by a mutex; temp files get unique names; reads/listings use `symlink_metadata`; stored selection and config names are validated. The symlink check→open TOCTOU remains documented in code (residual). |
| KA-19 | Fixed | Subsumed by the parser sanitizer: DOCTYPE/ENTITY rejected, no `<style>` element allowed, external references restricted to fragment hrefs / inline `data:` images, sandbox CSP on served assets. |
| KA-20 | Fixed | Generated dev admin credentials are logged at `debug` only, in the feature-gated testcontainer module. |
| KA-21 | Fixed — defensively mitigated | Startup warns when a non-loopback bind serves plain HTTP; HSTS is sent; README/ARCHITECTURE require terminating TLS at a reverse proxy (the process still serves plain HTTP by design; the cookie is `Secure`). |
| KA-22 | Documented (by design) | Kanidm ACLs remain the sole authorization authority; there is no server-side admin group. The trust model is prominent in README + ARCHITECTURE and in code comments; SPA section gating is explicitly cosmetic. |
| KA-23 | Fixed | Unknown `/api` and `/api/*` paths return a JSON 404 envelope instead of the SPA shell. |
| KA-24 | Fixed | CSP `script-src` allow-lists the inline anti-FART script by SHA-256 hash (a unit test guards drift); the app entry module is the external `app/ui/src/main.ts`. |
| KA-25 | Fixed | `.dockerignore` excludes `.git`; the Dockerfile comment now describes the current dependency graph (no git dependencies; the bisync patch was removed). |
| KA-26 | Fixed | `.gitignore` now ignores `appsettings.local.toml`. |
| KA-27 | Fixed | The write-window precheck also covers the state-changing GET endpoints `_credential/_update_intent[/<ttl>]` and `_message/_send_test`; read-only `_` GETs are unaffected; the SPA wraps them in `withStepUp`. The precheck stays advisory (Kanidm re-enforces ACLs). |
| KA-28 | Fixed | Response bodies are capped at 32 MiB; the server has a 60 s request timeout (→ 408) and a 256-request concurrency limit; request bodies are capped at 10 MB. |
| KA-29 | Fixed | The backend keeps the cookie and returns 502 when Kanidm logout fails; frontend `signOut()` resets local state only after server success (401 counts as already signed out) and propagates failures for retry. |
| KA-30 | Fixed | Status probe uses `Policy::none()` + 5 s cache; `APP_ENV` is validated as `[A-Za-z0-9_-]{1,64}` before path interpolation; bulk-delete auth/write-window checks run before body buffering/parsing. |

### Residual advisories and accepted risks

- **`gix 0.87.1` — GHSA-q54r-jf2p-rfr2** (HIGH in OSV; fixed in 0.90.0). Build-time only via
  `kanidm_proto` → `kanidm_build_profiles 1.12.4`, which pins `gix ^0.87.1` (latest available).
  Not present in the release binary; not in the RustSec DB, so `cargo audit` does not report it.
  Tracked for upstream.
- **`heapless 0.8.0` — RUSTSEC-2026-0574..0582** (unsound, fixed 0.9.4). Build-time only via
  `gix 0.87.1` → `gix-hash` → `faster-hex 0.10.1` (requires `heapless ^0.8`; `faster-hex 2.x`
  needs `gix ≥ 0.90`). Unreachable from app runtime code; blocked on `kanidm_build_profiles`.
- **`chrono 0.4.46` — RUSTSEC-2026-0543** (unmaintained). Transitive via a `serde_with` feature;
  not used by app code.
- **`astral-tokio-tar 0.6.4` — RUSTSEC-2026-0440** (unmaintained). Optional `testcontainers`
  feature (dev/test only; not in release images).
- **`humantime` RUSTSEC-2026-0542** — resolved by removing `pretty_env_logger` (`env_logger 0.11`
  is now a direct dependency).
- **Store symlink check→open TOCTOU** — documented in code; the store directory must be
  writable only by the app user.
- **SVG `style` attribute is substring-filtered** — CSS escapes could theoretically construct
  `url()` that the filter misses, and presentation-attribute `url()` checks do not parse CSS
  escapes; mitigated by the appended `/customization/*` sandbox CSP
  (`default-src 'none'; style-src 'unsafe-inline'; sandbox`) and the absence of `<style>`
  elements. No script-execution path.
- **CSRF check trusts `Host` / first `X-Forwarded-Host`** — reverse proxies that rewrite `Host`
  must preserve it or set `X-Forwarded-Host`.
- **Login rate limiter is in-memory per process** (per replica).
- **Dev testcontainers compose override runs as root with `docker.sock`** — dev-only; the
  production image stays non-root uid 10001.
- **`/api/customization` manifest stays readable when the page is enabled** — needed for the
  login page; only names/slot metadata, no secrets.

### Verification

- **Unit tests:** `cargo test` with default features: **355 passed**, 0 failed, 6 Docker-gated
  integration tests ignored. With `--no-default-features --features customization`: **300
  passed**, 0 failed.
- **Compilation:** `cargo check` passes for default features, `--no-default-features --features
  customization`, and `--no-default-features`.
- **Frontend:** `bun run build` passes; `bun audit` reports **0 vulnerabilities** (213 packages).
- **Rust advisories:** `cargo audit` against the final `Cargo.lock`: **0 vulnerabilities**, 11
  informational warnings — `chrono` 1 (unmaintained), `astral-tokio-tar` 1 (unmaintained),
  `heapless` 9 (unsound).
- **OSV batch:** an OSV query against the final `Cargo.lock` (591 lock entries, 590 crates.io
  packages) returns **12 advisory matches across 4 crates**: `gix` 1 (GHSA only, not in
  RustSec), `heapless` 9, `chrono` 1, `astral-tokio-tar` 1. The earlier audit-time query on the
  pre-cleanup lockfile (597 packages) saw 13 matches including `humantime`; removing
  `pretty_env_logger` resolved that one.
- All of the above were run on `security/audit-remediation` after the remediation changes.

---

## OIDC authentication follow-up (`feature/oidc-auth`)

This follow-up, on top of `security/audit-remediation`, replaces username/password sign-in with
real Kanidm OIDC sign-in and an admin-role gate ("sign in as your Kanidm user with admin roles
via OIDC"). The findings above remain the audit record of `907b95a` and the remediation log the
record of `security/audit-remediation`; this section records the later auth-model change.

### What changed

- **Sign-in:** OAuth 2.0 Authorization Code + PKCE (S256) against a confidential Kanidm OAuth2
  client; endpoints from discovery; ES256 ID-token verification against the provider JWKS with
  `iss`/`aud`/`azp`/`exp`/`iat`/`nbf`/`nonce`/`sub` checks; server-side one-shot pending login
  bound to an `HttpOnly; Secure; SameSite=Lax` `__Host-kadmin_oidc_state` cookie (constant-time
  state compare before the pending entry is consumed); allowlisted error redirects only; the
  app has no password form and the old `POST /api/auth/login` and `POST /api/auth/reauth` are
  gone. `return_to` is a validated local path (no open redirect).
- **Sessions:** only an opaque 43-character random session id is carried in
  `__Host-kadmin_session` (`HttpOnly; Secure; SameSite=Strict; Path=/`, no `Domain`). The
  bounded in-memory server-side session holds the identity and group names from the ID token
  plus the refresh token (never sent to the browser). The ID token is renewed with the refresh
  grant before expiry; refreshes are serialized, verify `sub` continuity and re-run the admin
  gate; protocol rejection invalidates the session while a transport failure keeps it until the
  absolute `session_max_age_secs` cap (default 12 h). A step-up/re-login replaces the prior
  server-side session (old session id removed). A non-refresh request only touches `last_seen`
  so a stale clone cannot clobber a concurrent refresh.
- **Authorization:** `[oidc] admin_groups` (default `["idm_admins"]`) is checked against the
  ID-token `groups` claim at login and on every refresh; non-members are refused. Group names
  are matched case-insensitively; realm-suffixed claim values are accepted only when the realm
  matches the realm part of `preferred_username` (bare names always work); UUID-shaped values
  are dropped. Kanidm's OAuth2 scope map for the admin groups remains the primary gate; the
  app-side check is defense in depth. UI section gating follows the signed-in user's groups
  (cosmetic only; the API enforces the session/write window, never the SPA).
- **API access / trust model (supersedes KA-22):** Kanidm's `/v1` API does not accept OAuth2
  access tokens today (kanidm/kanidm#2544), so `/api/kanidm/*` and customization writes call
  Kanidm with a configured service-account API token (`[kanidm] api_token`, env
  `APP_KANIDM__API_TOKEN`). The session cookie id, refresh token, client secret and API token
  never reach the browser or upstream respectively; secrets are redacted in `Debug` and never
  logged or returned. The service account's Kanidm privileges are the effective authorization
  ceiling — per-user Kanidm ACLs are no longer enforced through the proxy — so use a dedicated
  least-privilege service account (normally in `idm_admins` for the console; it inherits the
  nested IDM admin roles but not `domain_admins`, `system_admins` or `idm_recycle_bin_admins`).
  KA-12's `whoami` re-validation is gone with the token-in-cookie model; ID-token signature
  verification replaces it (the old unverified JWS trust was already removed in remediation).
- **Write window / step-up:** writes are allowed while `min(auth_time, now) +
  [oidc] write_window_secs` is in the future (default 600 s; missing `auth_time` means no write
  window; a future `auth_time` is clamped to `now`). Past the window the API answers
  `403 reauth_required`; the SPA drives `prompt=login` through `/api/auth/reauth`, either in a
  popup that finishes at `/reauth-complete` (`?ok=1` / `?error=<code>`, with a short-lived
  `__Host-kadmin_oidc_popup` marker cookie so pre-pending failures still land there) or a full
  redirect fallback. All writes (proxy, bulk delete, customization, state-changing GET actions)
  are gated identically to before.
- **Rate limiting (KA-07 updated):** no username input remains, so limits are per direct peer
  IP: `/api/auth/login` 30/60 s, `/api/auth/reauth` 30/60 s, `/api/auth/oidc/callback` 60/60 s,
  returning `429 too_many_requests` + `Retry-After`; a callback 429 leaves the state cookie so
  the flow can be retried.
- **Logout (KA-29 updated):** removes the current app session, best-effort revokes its refresh
  token at Kanidm (5 s cap), always clears the cookie, never fails on provider errors; it does
  not end the Kanidm SSO session or other browsers' sessions.
- **Dev/testcontainers:** the dev chain auto-provisions the OAuth2 client (`kanidm-admin`,
  loopback callback, scope map for the admin groups, consent disabled), a service account
  (`kanidm-admin-api`) in `idm_admins`, and a read-write API token over real TLS. Dev overlays
  set `[oidc] write_window_secs = 3600` because the built-in `idm_admin` account's
  recovered/generated-password session is not reauth-capable at Kanidm (`prompt=login` fails
  with `SessionMayNotReauth`); debug builds set `KANIDM_DEV_YOLO=1` for the kanidm_client
  version check (dev only). No secrets are logged.
- **Config:** `[oidc]` is validated at startup (client id/secret, redirect URI exact path,
  admin groups, scopes including `openid` + `groups_name`, window bounds, session cap) and
  `[kanidm] api_token` is required non-empty; env list overrides
  (`APP_OIDC__ADMIN_GROUPS`, `APP_OIDC__SCOPES`) are comma-separated. Base config ships empty
  secrets; dev credentials are provisioned at runtime.

### Security review and verification

- An independent adversarial review of the full diff (OIDC protocol/JWS/JWKS handling, session
  and pending-login lifecycle, refresh races, admin gate, redirect/state/cookie handling, CSRF
  and cache headers, trust boundary, frontend popup/postMessage, config/secrets, prior
  KA-01..KA-30 controls) found **no Blocker and no High** issues. Low findings were fixed with
  regression tests: duplicate session left valid after step-up (now removed), refresh `sub`
  continuity, stale write-back race (last-seen-only touch), state cookie checked before pending
  consumption, popup early-failure routing via the marker cookie, comma-separated env list
  parsing, realm-aware group claim cleaning, `auth_time` clamping, callback 429 keeping the
  state cookie; router-level CSRF/no-store tests for the new auth routes and whole-`Settings`
  redaction tests were added.
- **Unit tests:** default features **474 passed**; `--no-default-features --features
  customization` **412 passed**; `--no-default-features` **329 passed**; 0 failed.
- **Docker-gated real-Kanidm tests:** **8/8 passed** (`proxy::integration` headless OIDC flow
  over real TLS: profile groups, non-admin refused at Kanidm, person CRUD, OAuth2 image
  roundtrip, upstream 403 mapping, write-window expiry + `prompt=login` redirect, logout
  invalidation; plus the mail-chain test). Compilation (`cargo check`) and `bun run build` pass.
- **Dependencies:** `compact_jwt`, `sha2` and `rand` were already in `Cargo.lock` and became
  direct dependencies; `cargo audit` reports **0 vulnerabilities** (same 11 informational
  warnings: 2 unmaintained, 9 unsound in build/test-only transitives as listed above).
- **Dev smoke:** `APP_ENV=development` app startup with the provisioned containers served
  `GET /api/auth/login` as `302` to `https://localhost:4001/ui/oauth2?...` with the state
  cookie set. An interactive real-browser Kanidm login/step-up is not automated; the headless
  authorization-code flow with real Kanidm is the end-to-end proof, and the protocol/step-up
  paths are covered by unit tests against a loopback mock provider.

### Residual risks and accepted limitations

- **In-memory single-process session and pending-login stores:** a restart signs users out;
  multiple replicas need shared state or sticky sessions. Maps are bounded and evict oldest
  entries at capacity (bounded-memory nuisance DoS only; no unbounded growth). One shared OIDC
  state cookie per browser means starting two sign-ins at once overwrites the first pending
  flow (restart the login).
- **Rate limiter placement:** keys on the direct peer address with no `X-Forwarded-For` trust;
  behind a TLS-terminating reverse proxy all clients share one bucket (availability only).
  In-memory per process.
- **Logout scope:** clears the current app session only (not Kanidm SSO or other browsers);
  refresh tokens of sessions replaced by a step-up are dropped server-side without an explicit
  revoke and expire at Kanidm (≤16 h default). Refresh tokens rotate; a refresh rejection ends
  the session.
- **Admin-group changes** take effect at the next ID-token refresh (≤15 min) and are re-checked
  at every refresh. Kanidm's discovery does not advertise the `refresh_token` grant, but the
  grant works and is used without relying on the advertisement.
- **Step-up (`prompt=login`)** requires a reauth-capable Kanidm session (user-set
  password/TOTP/passkey). Built-in accounts signed in with a generated/recovered password
  cannot complete `prompt=login` at Kanidm (Kanidm returns `SessionMayNotReauth`); the dev
  overlay therefore uses a 3600 s write window, and production deployments should use normal
  user accounts.
- **Kanidm authorization error pages:** for some authorization errors (e.g. scope-map Access
  Denied for a non-admin), Kanidm renders an HTML error page to the browser instead of
  redirecting to the callback; the app-side admin gate still applies whenever a code is
  issued, and the scope map is the primary gate. `login_error=not_admin` is reachable when a
  code is issued for a non-admin (e.g. a broader scope map).
- **Claim parsing is fail-closed:** a non-array `groups` claim or a missing
  `preferred_username` refuses sign-in (`auth_failed`); include `profile` in the scopes.
- **`groups` claim realm rule:** with a single realm and `groups_name` this is an exact
  case-insensitive name match; realm-suffixed values must match the `preferred_username`
  realm and UUID-shaped values are ignored.
- **Trust model:** per-user Kanidm ACL separation in the proxy is intentionally replaced by
  the OIDC admin gate + service-account API token (see above); the API token is a powerful
  secret and should be handled as one (env/secret file, least-privilege service account). The
  token is never sent to the browser and is forwarded only to the configured `[kanidm] url`
  (HTTPS enforced at startup).
