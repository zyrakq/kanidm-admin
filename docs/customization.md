# Customization

The customization subsystem lets a deployment replace the console's logo,
favicon and light/dark theme stylesheets without rebuilding the app. It is
compiled in behind the `customization` Cargo feature (enabled by default).
The published `vX.Y.Z` / `latest` and `-customization` images build with
`--no-default-features --features customization`; the `-minimal` image
(`vX.Y.Z-minimal` / `latest-minimal`) is built with `--no-default-features`
and ships without the subsystem. The local `docker compose` default build
keeps the default feature set (`customization` + `testcontainer`) — see
[Running in containers](containers.md).

## The Design page — the intended workflow

The standalone Design page (`/design`) and its mutating management API are
**opt-in**: `[customization.page] enabled` defaults to `false` in the base
config and in the production overlay, while the development and docker
overlays set it to `true` for the dev chain. Enable it per deployment by
setting `[customization.page] enabled = true` in an overlay or with
`APP_CUSTOMIZATION__PAGE__ENABLED=true`.

The page now requires an authenticated session and a live write window:

- `/design` redirects to the welcome page when there is no session (and
  also when the page flag is off, because the management API is not
  mounted then).
- The footer **Design** link is shown only when the user is authenticated
  **and** the page is enabled.
- Every mutating call from the page is wrapped in step-up
  (`authService.withStepUp`): with an expired write window the API answers
  `403 reauth_required` and the step-up modal starts Kanidm
  re-authentication (`prompt=login`) in a popup, or a full redirect when the
  popup is blocked, before the request is retried. A missing/expired session
  answers `401 session_expired` and the SPA returns to sign-in.

The customizations are applied through the public asset-serving routes and
the read-only manifest, which are **not** gated by the page flag (see
below), so disabling the page never removes already-uploaded branding.

1. Sign in and open the app; click **Design** in the footer (only visible
   when authenticated and `[customization.page] enabled = true`).
2. Upload a logo and favicon (light and dark variants), upload theme
   variant stylesheets and pick the active variant per mode — a mutation
   outside the write window asks for Kanidm re-authentication (step-up), and
   everything is editable right there, no config or restart needed.
3. When you are done, set `[customization.page] enabled = false` (or leave
   it on, if the page should stay available).

Disabling the page removes the footer link and the mutating
`/api/customization*` management routes entirely (404 by absence) — but
**asset serving and the read-only manifest are never gated**: the uploaded
logo, favicon and theme overrides keep working on every page, because the
site header, login page, favicon and theme-override `<link>` elements
resolve them all the time (the manifest is what tells the frontend which
overrides exist). So the typical cycle is: enable → edit → disable, with
the results staying in place.

## Image slots

Four overrideable image slots exist: `logo-light`, `logo-dark`,
`favicon-light` and `favicon-dark`. Accepted content types are
`image/svg+xml` (sanitized at write time) and `image/png` (the upload must
carry the 8-byte PNG signature). Each slot is stored as `<slot>` plus a
`<slot>.meta` sidecar holding the persisted content type, and every upload
is limited to `customization.max_size_bytes` (default 512 KiB — plenty for
an SVG logo or a favicon PNG). The upload is read as a stream bounded by
that limit (never buffered whole first), and the management router caps
the whole request body at `max_size_bytes` + 64 KiB for multipart framing.

## SVG sanitizer

SVG uploads are parsed with `roxmltree` and re-serialized by an allow-list
sanitizer (`app/src/customization/sanitize.rs`):

- Only well-formed XML is accepted. A DOCTYPE / DTD (and therefore any
  custom `ENTITY`) is rejected outright.
- The root element must be `<svg>` in the SVG namespace; every element
  must be in that namespace and on the allow-list. `<script>` (any
  namespace), `<style>`, `<foreignObject>`, `<a>`, `<iframe>`, `<object>`,
  `<embed>`, SMIL `<animate>`/`<set>`/`<animateTransform>`/`<animateMotion>`,
  `<handler>`, `<listener>` and unknown elements reject the document.
- Attributes are allow-listed by canonical name; unknown attributes
  (`on*` handlers, `xml:base`, SMIL `attributeName`/`to`/`from`/`by`/`begin`/`dur`)
  are dropped.
- `href` / `xlink:href` are only kept for fragment references (`#id`) and,
  on `<image>`, for `data:image/(png|jpeg|gif|webp);base64,...` payloads;
  the value is checked **after** XML entity decoding. `url(...)` in
  presentation attributes must be fragment-only.
- `style` attributes are kept only when free of `url(`, `@import`,
  `expression`, `javascript:`, `behavior` and `-moz-binding` (a substring
  filter, not a CSS parser; see the residual note in the sanitizer source).
- Comments and processing instructions (e.g. `<?xml-stylesheet?>`) are
  dropped; CDATA is treated as text and re-escaped; output is canonical
  and deterministic (canonical names, escaped text/values, self-closing
  empty elements). The parsed tree is capped at 100 000 nodes.

Defense in depth: every `/customization/*` response additionally carries a
sandbox CSP (`default-src 'none'; style-src 'unsafe-inline'; sandbox`), so
a directly opened SVG can neither execute script nor load anything. The
console-wide CSP also applies (see [Security](../README.md#security)).

## Theme variants

Theme overrides are ordinary `.css` files in per-mode subfolders of the
customization dir: `themes/light/` and `themes/dark/` (default
`app/customization/themes/light|dark/`). Files uploaded into a mode's
folder appear automatically in that mode's dropdown on the Design page;
the folders are separate namespaces, so the same file name may exist in
both (its `:root` / `:root[theme='dark']` selectors decide what it
affects). A mode holds at most **50 variants**; an upload beyond the cap
is rejected with a validation error until one is deleted.

The active variant per mode resolves as:

1. a selection made on the Design page (persisted as `selection.json` in
   the customization dir),
2. the deployment default set via `[customization.theme]`
   (env: `APP_CUSTOMIZATION__THEME__LIGHT` /
   `APP_CUSTOMIZATION__THEME__DARK`, file name only — the folder is
   implied),
3. the built-in default (no override stylesheet; unset modes serve a
   `/* custom styles */` placeholder, following upstream Kanidm's
   `override.css` convention).

Legacy `theme-light` / `theme-dark` files in the customization root are
migrated into `themes/light/theme-light.css` /
`themes/dark/theme-dark.css` at startup.

Store mutations are serialized by a mutex, use unique temp files, and
reads/listings use `symlink_metadata` guards; stored selection and config
names are validated. A symlink check → open TOCTOU remains documented in
the store code (the store directory must be writable only by the app
user).

## Management API

The **mutating** `/api/customization*` routes exist only while the Design
page is enabled — the page is their only consumer. The **serving routes
and the read-only manifest are always mounted** and stay public: the site
header logo, login page, favicon and theme-override `<link>` elements
resolve their overrides on every page load, before any session exists.

| Endpoint                                         | Access                              | Purpose                                |
| ------------------------------------------------ | ----------------------------------- | -------------------------------------- |
| `GET /api/customization`                         | Public (when feature compiled in)   | Read-only manifest of slots, variants, selection |
| `GET /customization/{slot}`                      | Public                              | Serve an uploaded image asset          |
| `GET /customization/theme-light\|dark[.css]`     | Public                              | Serve the effective theme stylesheet   |
| `PUT /api/customization/{slot}`                  | Session + write window              | Upload a logo/favicon image            |
| `DELETE /api/customization/{slot}`               | Session + write window              | Remove an uploaded image               |
| `POST /api/customization/themes/{mode}`          | Session + write window              | Upload a theme variant CSS file        |
| `DELETE /api/customization/themes/{mode}/{name}` | Session + write window              | Delete a theme variant                 |
| `PUT /api/customization/theme/{mode}`            | Session + write window              | Select the active variant per mode     |

Every mutating route performs the same checks as the proxy's write
precheck, in this order:

- no cookie, malformed token or expired session → `401 session_expired`
  envelope with the stale cookie cleared (the SPA's 401 handling signs the
  user back in);
- active session without a live write window → `403 reauth_required`
  envelope (the SPA's `withStepUp` modal re-authenticates and retries).

This gate closes the previously unauthenticated write surface. There is no
separate authorization model for customization writes: they require the same
session and write window as the rest of the app, and the session itself comes
from Kanidm OIDC sign-in behind the admin-group gate (`[oidc] admin_groups`,
see [Authentication and authorization](authentication.md)). Customization
files are stored locally by the app (not in Kanidm), so the API token plays
no role here. The manifest returned by `GET /api/customization` stays
readable when the page is enabled (the login page needs it) and exposes only
slot and variant metadata, no secrets.

## Configuration

| Setting                        | Default                                  | Description                                      |
| ------------------------------ | ---------------------------------------- | ------------------------------------------------ |
| `customization.dir`            | `""` (`<manifest_dir>/customization/`)   | Directory for uploaded customization files       |
| `customization.max_size_bytes` | `524288`                                 | Max upload size per slot / per theme variant     |
| `customization.theme.light`    | `""`                                     | Deployment-default light theme variant file name |
| `customization.theme.dark`     | `""`                                     | Deployment-default dark theme variant file name  |
| `customization.page.enabled`   | `false`                                  | Design page + authenticated management API (dev/docker overlays set `true`; production `false`) |
