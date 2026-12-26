# Running in containers

Kanidm Admin ships a production image and can drive its own ephemeral dev
backend (Kanidm, mail sender, Mailpit) as Docker containers — both through
Docker Compose and when the app itself runs inside a container.

## Docker Compose

```bash
docker compose up -d     # builds the image and serves on port 4000
```

### With the dev testcontainer chain

To run the admin app itself as a container **with the dev testcontainer
chain** (ephemeral Kanidm, mail sender, Mailpit), add the compose override.
It mounts the host Docker socket into the app container and enables
`[testcontainer]`, so the backend drives the same dev chain through the
mounted socket:

```bash
docker compose -f docker-compose.yml -f docker-compose.testcontainers.yml up -d --build
```

The image `docker compose` builds carries the Dockerfile's **default**
cargo feature set (customization + testcontainer) because compose passes no
build args, so the override above works out of the box. This is a local dev
build only: the published images (release workflow and pipelight pipelines)
pass `--no-default-features --features customization` and therefore do
**not** include the `testcontainer` feature — see
[Image build check](#image-build-check-pipelight) below.

The runtime stage runs as an unprivileged user (uid/gid `10001`). The
compose testcontainers override needs to reach the mounted Docker socket
(usually `root:docker` mode `0660`), so it sets `user: "0:0"` on the app
service — a dev-only override that runs this one container as root solely
so uid 0 can open the socket. The production image stays non-root; plain
`docker compose up -d` does not touch the socket and runs as uid/gid
`10001` as-is.

If you run the dev override manually instead of through compose, give the
container either the same root user or the host's Docker group:
`docker run --user 0:0 ...` or
`docker run --group-add "$(stat -c %g /var/run/docker.sock)" ...`, or
grant uid `10001` access to the socket.

Inside the container the app talks to the dev chain over Docker DNS names
(`https://kanidm:8443`, `smtps://mailpit:1025`) on the shared
`kanidm-admin-dev` network — no `localhost` ports are involved for the app
itself. The browser-facing ports are still published loopback-only (Kanidm
UI at `https://localhost:4001`, Mailpit UI at `http://localhost:8025`).
`testcontainer.mode = "auto"` detects this automatically (`/.dockerenv`
plus a local socket) and picks `in-container` networking; the plain
variant (`docker compose up`) and the host-mode `cargo run` flow are
unchanged.

> **Note:** mounting `/var/run/docker.sock` gives the container
> root-equivalent access to the host Docker daemon. Only do this for a
> trusted local dev image. The runtime image itself drops root and runs as
> uid/gid `10001`; the dev-only testcontainers override is the one place
> that runs as root (`user: "0:0"`) so the socket is accessible.

## Dev testcontainers

The dev containers are **opt-in via the configuration**: enable the
`[testcontainer] enabled` master switch (default `false`, settable
per-run as `APP_TESTCONTAINER__ENABLED`; the development settings enable
it) and the backend starts a small chain of Docker containers at startup
instead of using `[kanidm]`. The per-container `enabled` keys select
*which* containers of the chain run:

- **Kanidm** — ephemeral `kanidm/server` container, provisioned with the
  built-in admin credentials (recovered at startup and logged at `debug`
  level — run with `RUST_LOG=debug` to print them; they are not written at
  the default `info` filter). Its HTTPS
  port is bound to `127.0.0.1` on the fixed
  `testcontainer.kanidm.host_port` (default `4001`) in **both** networking
  modes, so a host browser can open the dev Kanidm UI directly. In host
  mode the URL `https://localhost:4001` matches the certificate SAN;
  in-container mode the SAN is the container DNS name (`kanidm`), so the
  browser shows a certificate warning on the published port — expected for
  the throwaway dev chain.

  The dev server's origin follows the URL the app actually reaches the
  chain on, because its OIDC discovery document, issuer and endpoints are
  built from that origin (`KANIDM_ORIGIN`): `https://localhost:4001` in host
  mode, `https://kanidm:8443` in in-container mode. In in-container mode the
  container's 8443 is therefore published loopback-only as well, and the
  browser must resolve the container DNS name for sign-in — add
  `127.0.0.1 kanidm` to the host's `/etc/hosts` so the OIDC redirect to
  `https://kanidm:8443/ui/oauth2` reaches the dev server with a matching
  certificate SAN.
- **Kanidm mail sender** (`testcontainer.kanidm-mail-sender`) — worker
  container polling Kanidm for outgoing mail and relaying it. No ports are
  published for it.
- **Mailpit** (`testcontainer.mailpit`) — catch-all SMTP server with a web
  UI. The UI is published loopback-only on `mailpit.ui_port` (default
  `8025`) and its URL is printed in the startup log when mailpit runs; the
  SMTP port is bound to `127.0.0.1:1025` for host-mode mail delivery.

All containers share the `testcontainer.network` Docker network (default
`kanidm-admin-dev`); `testcontainer.mode` selects `auto`, `host` or
`in-container` networking. Both browser-facing ports — the Kanidm HTTPS
port and the Mailpit UI — are published loopback-only in either mode; the
mail sender publishes no ports. In host mode the app itself also reaches
the chain over loopback; in-container mode it uses Docker DNS names
instead. Container logs are captured under `logs/testcontainers/`.

The enablement chain is validated at startup: mailpit requires the mail
sender, and the mail sender requires kanidm.

The chain also provisions the app's sign-in. Once Kanidm is ready it creates
the confidential OAuth2 client `kanidm-admin` (redirect
`http://localhost:4000/api/auth/oidc/callback`, strict redirect, loopback
HTTP), the `idm_admins → openid profile groups_name` scope map with the
consent prompt disabled, and the service account `kanidm-admin-api` in
`idm_admins` with a read-write API token. The provisioned `client_id`,
`client_secret`, `redirect_uri` and `api_token` are placed in the effective
runtime settings, so no manual Kanidm provisioning is needed in dev. Sign-in
goes through Kanidm's own login page: open `http://localhost:4000`, click
**Sign in with Kanidm** and use the recovered dev credentials (see above) —
the app has no password form. Only members of the configured
`[oidc] admin_groups` (`idm_admins`) get through: a user outside them is
stopped by Kanidm at the authorization endpoint (the built-in dev `admin`
account is one of those — it is not in `idm_admins`).

Because a recovered generated-password session cannot re-authenticate at
Kanidm for step-up (`prompt=login` answers `SessionMayNotReauth`), both dev
overlays set the maximum write window, `[oidc] write_window_secs = 3600`
(the base config keeps the 600 s default), so the built-in dev account
(`idm_admin`) can write for an hour without a step-up that could not
succeed. Production should use a normal Kanidm account with a user-set
password/TOTP/passkey for full step-up. See
[Authentication and authorization](authentication.md#dev-container-mode).

To develop against an existing Kanidm instance instead, register the OAuth2
client and service account as described in
[Authentication and authorization](authentication.md#operator-setup) and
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

### Settings

| Setting                                  | Default                       | Description                                     |
| ---------------------------------------- | ----------------------------- | ----------------------------------------------- |
| `testcontainer.enabled`                  | `false` (`true` in dev)       | Master switch for the dev container chain       |
| `testcontainer.mode`                     | `auto`                        | `auto`, `host` or `in-container` networking     |
| `testcontainer.network`                  | `kanidm-admin-dev`            | Shared Docker network                           |
| `testcontainer.kanidm.enabled`           | `false` (`true` in dev)       | Start an ephemeral Kanidm container at startup  |
| `testcontainer.kanidm.image`             | `kanidm/server:1.11.2`        | Image used for the dev Kanidm                   |
| `testcontainer.kanidm.host_port`         | `4001`                        | Fixed loopback HTTPS port for the dev Kanidm    |
| `testcontainer.kanidm-mail-sender.enabled` | `false` (`true` in dev)     | Start the mail sender (requires kanidm)         |
| `testcontainer.kanidm-mail-sender.image` | `kanidm/tools:1.11.2`         | Image used for the mail sender                  |
| `testcontainer.mailpit.enabled`          | `false` (`true` in dev)       | Start Mailpit (requires the mail sender)        |
| `testcontainer.mailpit.image`            | `axllent/mailpit:v1.31.2`     | Image used for Mailpit                          |
| `testcontainer.mailpit.ui_port`          | `8025`                        | Loopback host port for the Mailpit UI           |

The mail sender table accepts both `kanidm-mail-sender` (kebab, natural in
TOML) and `kanidm_mail_sender` (snake, matching the env-override keys).

## Image build check (pipelight)

The production image builds are scripted as
[pipelight](https://pipelight.dev) pipelines (`pipelight.toml` at the repo
root) — one per shipped image variant, mirroring the release workflow's
tags:

```bash
pipelight run docker-build               # kanidm-admin:local            (default/latest: --no-default-features --features customization)
pipelight run docker-build-customization # kanidm-admin:local-customization (alias: same flags as docker-build)
pipelight run docker-build-minimal       # kanidm-admin:local-minimal    (--no-default-features)
```

The variant is selected through the `CARGO_BUILD_FLAGS` build arg in the
Dockerfile. The pipelight pipelines (like the release workflow) pass the
flags explicitly: the `docker-build` pipeline builds with `--no-default-features
--features customization`, the `docker-build-customization` pipeline is an
alias with the same feature set, and `docker-build-minimal` uses
`--no-default-features`. None of the pipelines build the Dockerfile's
no-arg default feature set (customization + testcontainer), so the published
`latest` image no longer ships the dev-only container-driver crates.
`docker compose up -d` passes no build args and therefore still builds the
default feature set, which is what its testcontainers override needs.

Validate the pipeline definition without building:

```bash
pipelight ls
```

The pipeline is manual-only (no triggers). To run it automatically on
`git push`, opt in with pipelight's git hooks:

```bash
pipelight enable git-hooks
```

The same pipeline runs in CI on every push/PR to `master`
(`.github/workflows/pipelight.yml`).

## Releases

Cut a release by pushing a version tag (or using the *Run workflow* button
on `.github/workflows/release.yml` with a version input):

```bash
git tag v0.1.0 && git push origin v0.1.0
```

The workflow builds **three image variants** — `vX.Y.Z` / `latest`
(customization feature set: `--no-default-features --features
customization`), `vX.Y.Z-customization` / `latest-customization` (alias
with the same feature set) and `vX.Y.Z-minimal` / `latest-minimal`
(`--no-default-features`) — and creates a GitHub Release whose notes
explain the exact feature set of each tag. Published images run as an
unprivileged user (uid/gid `10001`). The version tags always carry
the `v` prefix, matching the git tag. On a manual *Run workflow* dispatch
a `latest` checkbox (checked by default) controls whether the rolling
`latest*` tags are refreshed; pushing a version tag always refreshes
them. Images are amd64; point the container at your Kanidm instance by
mounting a TOML overlay into `/workspace/app` (or setting the `APP_*`
environment overrides — list-valued keys such as `APP_OIDC__ADMIN_GROUPS`
and `APP_OIDC__SCOPES` are comma-separated, for example
`APP_OIDC__ADMIN_GROUPS=idm_admins,ops_admins`) — the `[kanidm] api_token`
and the `[oidc]` client settings are required at startup, see
[Authentication and authorization](authentication.md#operator-setup) and
[Configuration reference](authentication.md#configuration-reference).
