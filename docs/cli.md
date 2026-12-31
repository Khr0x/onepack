# `onepack` CLI

> Phase 6 ([ADR-015](adr/README.md#adr-015), [ADR-016](adr/README.md#adr-016)).
> Last updated: 2026-12-31

`onepack` runs the registry from the terminal, for people and pipelines alike. It is a separate binary from the server (`onepackd`) and does not need the server installed.

```bash
cargo build --release -p onepack-cli   # target/release/onepack
```

## Contexts

A context is a named server. The configuration (`config.json`) never contains secrets.

```bash
onepack context add prod --url https://packages.example.com --use
onepack context add lab --url https://lab.example.test --ca-cert ./ca.pem
onepack context list
onepack context use lab
onepack context remove lab --yes
```

Location: `$ONEPACK_CONFIG_DIR`, else `$XDG_CONFIG_HOME/onepack`, else `~/.config/onepack` (`%APPDATA%\onepack` on Windows). `--context` or `ONEPACK_CONTEXT` picks another context for one command; `--url` or `ONEPACK_URL` points at a server without a context.

## Credentials

The token is resolved in this order:

1. `--token-env VAR`: the token is in the variable `VAR`. This is the option for pipelines.
2. `ONEPACK_TOKEN`.
3. The system keychain (macOS Keychain, Windows Credential Manager, Secret Service on Linux), stored with `onepack login`.

```bash
onepack login                  # prompts for the token without echo
printf %s "$TOKEN" | onepack login --token-stdin
onepack logout
onepack whoami
```

`login` validates the token against the server before storing it. **There is no plain-text fallback**: without a keychain, `login` fails with `KEYCHAIN_UNAVAILABLE` (exit 9) and suggests `--token-env`. `ONEPACK_KEYRING=off` turns the keychain off on purpose (containers, CI).

## Commands

| Command | What it does | Requires |
|---|---|---|
| `whoami` | Principal, id and expiry of the token in use, and per-feed permissions. | authenticated |
| `feed list`, `feed show NAME` | Visible feeds with format, usage and quotas. | read |
| `feed create NAME [--format FORMAT]` | Creates a feed with an immutable format. Defaults to `nuget`. | admin |
| `feed configure NAME [--max-storage-mib N] [--max-versions N]` | Quotas; anything not given is kept, `0` means no limit. | admin |
| `principal create NAME [--kind user\|service] [--admin]` | Creates a user (default) or a service account; `--admin` grants the global administrator role. | admin |
| `principal list` | Principals, kind, whether they are administrators and whether they are active. | admin |
| `principal disable NAME [--yes]` | Cuts off all of its tokens immediately. It is permanent: there is no `enable`. The last administrator cannot be disabled. | admin |
| `token create --principal P [--name N] [--expires-in-days D]` | Issues a token. Expires after 90 days by default (1 to 3650). In text mode only the token goes to stdout; it is never shown again. | admin |
| `token list [--principal P]` | Active tokens, without secrets. | admin |
| `token revoke ID [--yes]` | `ID` is the 16 characters after `opk_`. | admin |
| `grant add --principal P --feed F --role R [--publish-pattern X]…` | Assigns or replaces the role (see [Roles](#roles)). `--publish-pattern` is repeatable. | admin |
| `grant remove --principal P --feed F [--yes]` | Removes the principal's access to the feed. | admin |
| `grant list [--principal P] [--feed F]` | | admin |
| `package list --feed F` | Packages with their number of versions and the highest one. | read |
| `package inspect --feed F ID [VERSION]` | Without a version, the versions by precedence; with one, its state, SHA-256 and size. Only a Maintainer or an admin sees why a version is blocked. | read |
| `package push --feed F FILE… [--skip-existing-identical]` | Publishes through the same route as `dotnet nuget push`. Validates the package locally before uploading. With the option, an existing version with the **same** content (SHA-256) is not an error; with different content it is. | publish |
| `package unlist\|relist --feed F ID VERSION` | Visibility in search; does not affect downloads. | publish |
| `package block --feed F ID VERSION --reason R [--yes]` | Prevents downloads ([security](security.md#version-blocking)). | Maintainer |
| `package unblock --feed F ID VERSION --reason R` | Allows downloads again. The reason is also required and audited. | Maintainer |
| `audit list [--feed F] [--action PREFIX] [--limit N]` | Newest first; 50 events by default. `--action` filters by prefix (`package.`, `token.create`). | admin |
| `python init --feed F [--config DIR] [--dry-run] [--yes]` | [Private Python feeds](#private-python-feeds). Create pip.conf and .pypirc without credentials. | read |
| `npm init --feed F [--scope @org] [--default-registry] [--config PATH] [--dry-run] [--yes]` | [Private npm feeds](#private-npm-feeds). Choose at least one scope or the default. | read |
| `nuget init --feed F… --pattern P… [--config PATH] [--dry-run] [--yes]` | See [NuGet.Config](#nugetconfig-and-nuget-credentials). `--feed` and `--pattern` are repeatable. | — |
| `exec --feed F… [--source-name N] -- CMD…` | See [NuGet.Config](#nugetconfig-and-nuget-credentials). `--source-name` only with a single feed. | read |
| `doctor [--feed F] [--scope @org] [--require read\|publish\|maintain] [--config PATH]` | See [Diagnostics](#diagnostics). `--require` defaults to `read`. | — |
| `completion bash\|zsh\|fish\|powershell\|elvish` | Shell completion script. | — |

Destructive operations (`token revoke`, `principal disable`, `grant remove`, `package block`, `context remove`) ask for confirmation. Without a terminal, or with `--no-input` (`ONEPACK_NO_INPUT=1`), they require `--yes`.

## Feed formats

```sh
onepack feed create libraries
onepack feed create js --format npm
onepack feed create python --format pypi
onepack feed list
onepack --json feed show js
```

The local `onepackd feed create`, `list` and `show` commands also support feed
formats. Grants follow the format of the target feed. For example, npm accepts
`--publish-pattern '@acme/*'` and PyPI normalizes `Hemia._Core` to `hemia-core`.

For npm, `doctor` checks the grant, server capability, npm identity and project
configuration. For PyPI it checks access to the Simple API and the
[project settings](#private-python-feeds) for pip and Twine. A missing adapter yields
`CAPABILITY_MISSING` (exit 10). When the server reports a non-NuGet feed,
`exec` and `package push` reject it. `nuget init` still works offline.

Against a server without the `formats` capability, the CLI reads legacy feeds
as NuGet and refuses npm or PyPI creation before sending a POST
(`CAPABILITY_MISSING`, exit 8).

## Private Python feeds

`onepack python init --feed NAME` prepares a project for pip and Twine.
It verifies the feed and the authenticated Simple API before creating
`.onepack-python/pip.conf` and `.onepack-python/.pypirc`. The files contain
registry URLs and a username, with no token. Pass `--config DIR` to select
another dedicated directory. The parent must exist. Existing files must
match the generated settings. A repeat run only creates missing files.
Use `--dry-run` for a preview or `--json` for automation.

The walkthrough uses Bash, Python 3.14, the [tested client combinations](compatibility.md#python-client-checks)
and a new feed. Run with shell tracing off and stop on errors. Set
`ONEPACK_URL` to your server's public HTTPS base, without a trailing slash.
The CLI accepts HTTP on loopback for local tests. Use an isolated virtual
environment with pip, Twine, build, wheel and setuptools already installed.

### Provision a feed once

Run in an administrative shell. Keep the resulting tokens in separate
secret stores. Never pass the administrator token to a package job.

```sh
set -e
onepack feed create demo-python --format pypi
onepack principal create py-publish --kind service
onepack grant add --principal py-publish --feed demo-python --role publisher --publish-pattern 'hemia-*'
onepack principal create py-read --kind service
onepack grant add --principal py-read --feed demo-python --role reader
PUBLISH_TOKEN="$(onepack token create --principal py-publish --name publish --expires-in-days 30)"
READ_TOKEN="$(onepack token create --principal py-read --name install --expires-in-days 30)"
```

### Build a private library and application

Use an empty working directory without registry credentials. The build
uses preinstalled tools. The application requires the private library.

```sh
set -e
for package in core app; do
  mkdir "hemia-$package"
  deps='[]'
  if [ "$package" = app ]; then deps='["hemia-core==1.0.0"]'; fi
  cat >"hemia-$package/pyproject.toml" <<TOML
[build-system]
requires = ["setuptools", "wheel"]
build-backend = "setuptools.build_meta"
[project]
name = "hemia-$package"
version = "1.0.0"
dependencies = $deps
[tool.setuptools]
py-modules = ["hemia_$package"]
TOML
  printf 'VERSION = "1.0.0"\n' >"hemia-$package/hemia_$package.py"
  python -m build --no-isolation --wheel --outdir "$PWD/dist" "hemia-$package"
done
```

### Publish with Twine

In the build directory or a clean release job containing only the two wheels
in `dist/`, inject the publisher secret as `ONEPACK_TOKEN`. Use an explicit
[Twine](https://twine.readthedocs.io/en/stable/) repository and config file.
This also works with supported source distributions ending in `.tar.gz`.

```sh
set -e
onepack python init --feed demo-python --dry-run
onepack python init --feed demo-python --yes --no-input
onepack doctor --feed demo-python --require publish --config .onepack-python
TWINE_PASSWORD="$ONEPACK_TOKEN" TWINE_USERNAME=__token__ python -m twine upload \
  --non-interactive --config-file .onepack-python/.pypirc --repository onepack dist/*.whl
```

### Install in development or CI

Start in a fresh directory. Inject only the reader token as `ONEPACK_TOKEN`.
This example scopes the [netrc credential](https://pip.pypa.io/en/stable/topics/authentication/)
to a temporary file for pip. It applies to the hostname across ports and paths.
Use a dedicated registry host. Keep the credential outside the checkout and
discard it after installation.

```sh
set -e
onepack python init --feed demo-python --yes --no-input
export PIP_CONFIG_FILE="$PWD/.onepack-python/pip.conf"
onepack doctor --feed demo-python --config .onepack-python --no-input
(
  umask 077
  auth_file="$(mktemp /tmp/onepack-pip.XXXXXXXX)"
  trap 'rm -f "$auth_file"' EXIT
  host="$(python -c 'import os, urllib.parse; print(urllib.parse.urlsplit(os.environ["ONEPACK_URL"]).hostname)')"
  printf 'machine %s login __token__ password %s\n' "$host" "$ONEPACK_TOKEN" >"$auth_file"
  unset ONEPACK_TOKEN
  NETRC="$auth_file" python -m pip --isolated --no-input install \
    --no-cache-dir --ignore-installed --only-binary :all: --report install.json \
    --target packages hemia-app==1.0.0
)
PYTHONPATH="$PWD/packages" python -c 'import hemia_app, hemia_core; assert hemia_app.VERSION == hemia_core.VERSION == "1.0.0"'
```

Both URLs in `install.json` should start with the server base followed by
`/pypi/demo-python/packages/`. Keep the report and install target out of
version control. For local contexts, the Onepack keychain authenticates
the CLI only. Supply native client credentials separately. A private CA
configured in Onepack must also be trusted by pip and Twine.

Use a single private index. The generated [pip configuration](https://pip.pypa.io/en/stable/topics/configuration/)
pins the index and clears extra indexes and find-links for installation.
Avoid `--extra-index-url`, untrusted requirements files, direct URLs and
other sources that bypass the registry. Review any inherited site settings.
Onepack does not proxy public dependencies. Upload all required distributions
to the feed, including build dependencies for isolated source builds.

If `doctor` reports `PYTHON_SOURCE_OVERRIDE`, clear the named variable in
the job and repeat the check. A missing `formats.pypi` requires a compatible
server. On `AUTH_REQUIRED`, replace the expired or revoked credential in the
job and refresh any cached native credentials. pip can report “No matching
distribution” for an authentication failure. Run `doctor` with the same
token before changing package pins.

## Private npm feeds

Run the commands in this section from a trusted project root. Set
`ONEPACK_URL` to the public HTTPS server base without a trailing slash, for
example `https://packages.example.com`. HTTP is accepted for loopback tests.
The feed must already exist. An administrator can provision two service
accounts with separate, short-lived credentials. Skip the feed creation line
if you already created `js`.

```sh
onepack feed create js --format npm
onepack principal create ci-web --kind service
onepack grant add --principal ci-web --feed js --role publisher --publish-pattern '@acme/*' --publish-pattern widgets
onepack principal create ci-read --kind service
onepack grant add --principal ci-read --feed js --role reader
PUBLISH_TOKEN="$(onepack token create --principal ci-web --name npm-publish --expires-in-days 30)"
READ_TOKEN="$(onepack token create --principal ci-read --name npm-install --expires-in-days 30)"
```

Save each token in its respective CI secret store. Disable shell tracing.
Inject the publisher token as `ONEPACK_TOKEN` for publication and the reader
token under the same name for consumption. Keep the admin credential out
of both jobs. Native npm reads its environment independently of the Onepack
keychain. To use a different variable, pass `--token-env WEB_TOKEN` to both
`onepack npm init` and `onepack doctor` and supply `WEB_TOKEN` to npm.

### Publish a scoped package

In the directory containing `@acme/widgets` version `1.2.3`, confirm the
package name and any `publishConfig.registry` before publishing. Set the
registry explicitly. Run these commands with the publisher credential.

```sh
onepack npm init --feed js --scope @acme --dry-run
onepack npm init --feed js --scope @acme --yes
onepack doctor --feed js --scope @acme --require publish
npm publish --registry="$ONEPACK_URL/npm/js/"
npm view @acme/widgets dist-tags
```

Only the requested scope uses this registry. Repeat `--scope` for additional
scopes. The resulting project `.npmrc` contains a literal variable reference
bound to this host and feed path.

```ini
@acme:registry=https://packages.example.com/npm/js/
//packages.example.com/npm/js/:_authToken=${ONEPACK_TOKEN}
```

### Publish an unscoped package

For a package named `widgets`, use its own project directory. Explicitly
select the default registry when unscoped packages should resolve privately.
All dependencies resolved there must exist in the feed. Onepack does not proxy
npmjs. In a project with both kinds of private packages, combine
`--scope @acme` with `--default-registry`.

```sh
onepack npm init --feed js --default-registry --yes
onepack doctor --feed js --require publish --config .npmrc
npm publish --registry="$ONEPACK_URL/npm/js/"
```

### Install and run CI

In the consuming project, use the reader credential. The example installs
both packages. Omit `--default-registry` and `widgets` for scoped-only use.

```sh
onepack npm init --feed js --scope @acme --default-registry --yes
onepack doctor --feed js --scope @acme --config .npmrc
npm install @acme/widgets widgets
```

Review the project `.npmrc` and `package-lock.json` before committing them.
In a clean checkout with `ONEPACK_URL` and the reader's `ONEPACK_TOKEN` set,
verify the mapping and install the locked versions.

```sh
onepack doctor --feed js --scope @acme --config .npmrc --no-input
npm ci
```

### Configuration behavior and limits

- `npm init` checks the server, feed access and npm identity even in
  `--dry-run` mode. It requires at least one scope or explicit default.
  `--config PATH` selects a file instead of the current directory's `.npmrc`.
  When using another file, direct npm to it with `npm_config_userconfig`
  and check for project overrides.
- Only missing entries are added. Repeating the command is safe.
  `--yes` confirms additions. Conflicting or duplicate mappings and literal
  credentials require manual review. Existing values stay out of previews.
  `--json` returns `registry`, `path`, `token_env`, `additions`, `created`,
  `changed` and `written`. A dry run never sets `written`.
- Missing `formats.npm` returns `CAPABILITY_MISSING` (exit 8). A different
  feed format returns `FEED_FORMAT_MISMATCH` (exit 2). A revoked or expired
  credential returns `AUTH_REQUIRED` (exit 3). Rotate the injected secret
  and rerun diagnostics. Keep `onepack exec` and `package push` for NuGet.
- For private CAs, configure trust for both processes. The CLI's `--ca-cert`
  setting only applies to Onepack requests. For Node, set
  `NODE_EXTRA_CA_CERTS` to the trusted PEM file before starting npm.

The public URL is recorded in lockfiles. Regenerate affected lockfiles after
changing the URL. To withdraw a version, a maintainer can run
`onepack package block --feed js @acme/widgets 1.2.3 --reason "incident"`.
The version stays visible and fresh downloads return HTTP 410. Existing caches
must be cleared separately. Publishing the same version again returns 409.
The `latest` tag can move but cannot be deleted. Login, search, unpublish,
deprecate, and the npm audit service are outside this protocol surface.

## Roles

Permissions are assigned per feed with `grant add` and are cumulative: each role includes the previous one.

| Role | Can | Scope (`doctor --require`) |
|---|---|---|
| `reader` | Search, read metadata, download and restore; `package list` and `inspect`. | `packages:read` (`read`) |
| `publisher` | All of the above, plus publish new versions and `unlist`/`relist`. | `packages:publish` (`publish`) |
| `maintainer` | All of the above, plus block and unblock versions and see why a version is blocked. | `packages:maintain` (`maintain`) |

- `--publish-pattern` limits which ids the principal can publish (and unlist or relist) in that feed: an exact id or a prefix ending in `*` (`Hemia.Payments.*`), case-insensitive. Without patterns it can publish any id in the feed. It does not affect reading.
- **Administrator** (`principal create --admin`) is not a per-feed role: it is global. It manages feeds, quotas, principals, tokens, grants and the audit log, and has `maintainer` access to every feed.
- A feed you cannot read responds exactly like a feed that does not exist (exit 5).

## Common tasks

**Give a CI pipeline access** (full walkthrough in the [guide](guide-zero-to-ci.md)):

```bash
onepack principal create ci-payments --kind service
onepack grant add --principal ci-payments --feed payments --role publisher --publish-pattern 'Hemia.Payments.*'
onepack token create --principal ci-payments --name github-actions --expires-in-days 180
```

**Rotate a token** without downtime: issue the new one, swap it into the pipeline secret, then revoke the old one.

```bash
onepack token list --principal ci-payments          # note the old token's ID
onepack token create --principal ci-payments --name github-actions-2026-10
# … update the pipeline secret and check a build …
onepack token revoke <old-ID> --yes
```

**Offboard a person**: `principal disable` cuts off all of their tokens at once and is permanent. If they should only lose access to one feed, use `grant remove`.

```bash
onepack principal disable ana --yes
onepack audit list --action principal. --limit 20   # check that it was recorded
```

**Leaked credential**: revoke that token (`token revoke`) and issue a new one. The full procedure, including caches and the audit log, is in the [incident drill](runbooks/incident-drill.md).

**Vulnerable version**: block it so it cannot be downloaded. Blocking does not delete copies already downloaded into client caches and CI agents ([security](security.md#version-blocking)).

```bash
onepack package block --feed payments Hemia.Payments 2.3.1 --reason "CVE-2026-1234" --yes
onepack package unblock --feed payments Hemia.Payments 2.3.1 --reason "false positive"
```

**Find out why a restore or a push fails**:

```bash
onepack doctor --feed payments --require publish
```

## NuGet.Config and NuGet credentials

Storing a token in the CLI does not make `dotnet restore` use it ([ADR-016](adr/README.md#adr-016)). There are two pieces:

**`onepack nuget init`** adds each feed to `NuGet.Config` with the key `onepack_<feed>` (`-` becomes `_`) and a `packageSourceMapping` with the given patterns:

```bash
onepack nuget init --feed internal --pattern 'Hemia.*' --dry-run   # shows the diff
onepack nuget init --feed internal --pattern 'Hemia.*' --yes
```

- Keeps everything already there (comments, other sources, other sections); whatever does not change is rewritten byte for byte.
- **Never writes credentials.** It warns if it finds a `ClearTextPassword`.
- If the file had no `packageSourceMapping`, it maps its other sources to `*` so that what already restored keeps working (onepack's patterns are more specific and win). If the file does not start with `<clear />`, it also maps `nuget.org`, which is usually inherited from the user configuration. Any other inherited source must be mapped by hand.
- With an `http://` URL it adds `allowInsecureConnections="true"` and warns: use it only locally.
- `packageSourceMapping` reduces the risk of *dependency confusion*, but does not guarantee that internal ids are never looked up in other sources. Provenance tests must use clean caches.

**`onepack exec`** runs a command with `NuGetPackageSourceCredentials_<key>` set **only in the child process environment**. The token is not written to disk and does not stay in the shell. The exit code is the command's.

Before running it, `exec` checks the credential (`GET /api/v1/whoami`): without that check, NuGet would only say `NU1301: Unable to load the service index`. If the token is invalid (revoked, expired, or belonging to a disabled principal), it fails with exit 3; if it lacks access to one of the feeds, with exit 4 and `AUTH_SCOPE_MISSING`. In both cases the command does not run. If the server does not respond, it warns and runs the command anyway: the local cache may be enough.

```bash
onepack exec --feed internal -- dotnet restore
onepack exec --feed internal --feed customer-a -- dotnet build
```

CI does not need `exec`: set the variable directly from the pipeline secret (see the [guide](guide-zero-to-ci.md)).

## Diagnostics

`onepack doctor --feed F` checks the URL, DNS, TCP, TLS, credential, server
capabilities and permissions. `--require publish` checks the role. Specific
package prefixes are enforced when publishing.

- For PyPI it requests the Simple API using Basic authentication and verifies
  that the index returns v1 JSON. It checks both files in `.onepack-python`
  or the directory selected by `--config DIR`. If both default files are
  absent, it warns. A partial pair, missing explicit files, conflicting
  settings, symlinks or embedded credentials fail the check. The CLI reports
  conflicting environment variable names without exposing their values.
  It checks `PIP_CONFIG_FILE`, `PIP_INDEX_URL`, `PIP_EXTRA_INDEX_URL`,
  `PIP_FIND_LINKS`, `PIP_NO_INDEX`, `PIP_TRUSTED_HOST`, `TWINE_REPOSITORY`
  and `TWINE_REPOSITORY_URL`. It does not inspect the native credential stores,
  global or site configuration, requirements files or command-line overrides.
- For npm it compares both identities and checks the registry and token
  variable in the project `.npmrc`. Use `--scope @acme` to require that mapping.
  A missing implicit file is a warning. A missing explicit file or scope,
  conflicting registry or unsafe credential fails the check. It does not
  evaluate npm's entire configuration hierarchy or contact hosts in the file.
- For NuGet it verifies the service index against the context URL and checks
  `NuGet.Config` in the current directory or its parents for the source,
  cleartext credentials and source mapping.

Each check reports `ok`, `warn`, `fail` or `skip`. A failure includes a code and the action to take. It exits with 10 if any check fails.

## Output contract

- Data goes to **stdout**; diagnostics (warnings, progress, errors) go to **stderr**.
- `--json` writes one JSON document per command. Its shape (keys and types) is pinned by a snapshot in `crates/cli/tests/snapshots/json-schema.json`. An incompatible change requires a major CLI version. Lists are arrays with every page.
- With `--json`, errors go to stderr as `{"error": {"code", "message", "action", "request_id"}}`. Without `--json`:

  ```text
  error: AUTH_SCOPE_MISSING: the credential is valid, but lacks the packages:publish permission on this feed
    action: ask an administrator for a sufficient role: `onepack grant add --principal <principal> --feed <feed> --role <role>`
    request_id: 3f9c0a1b2c3d4e5f
  ```

  The `request_id` also appears in the server log. Messages never include the token.

For `python init --json`, `directory`, `repository_url` and `index_url` identify
the project settings. `additions` lists missing filenames. `changed` indicates
whether any files need creation and `written` records whether the command
created them. A preview always returns `written: false`.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Success. |
| 1 | Unclassified error (local I/O, cancelled operation, …). |
| 2 | Usage error: arguments, invalid input, unknown context, or confirmation required with `--no-input`. |
| 3 | No valid credential: missing, expired or revoked (`401`). |
| 4 | Valid credential without permission (`403`). |
| 5 | Not found (`404`). |
| 6 | Conflict: already exists (`409`), e.g. a version published with different content. |
| 7 | Unavailable and retryable: network, DNS, TLS, timeout, `429` or `5xx`. |
| 8 | Incompatible server: it does not offer a capability the command needs. |
| 9 | No system keychain. |
| 10 | `doctor` found failures. |

`exec` returns the exit code of the command it ran (128 + signal if it was killed by a signal).

## Network and compatibility

- `--timeout SECS` (`ONEPACK_TIMEOUT`): 30 s per request; 600 s for `package push`.
- Only idempotent requests (`GET`, `PUT`, `DELETE`) are retried, up to 3 attempts, on connection errors, timeouts and `429`/`502`/`503`/`504`, honouring `Retry-After`. `package push` and `POST` operations are never retried.
- TLS uses the system trust roots; `--ca-cert` (`ONEPACK_CA_CERT`) adds a custom CA in PEM.
- Before each administrative command the CLI calls `GET /api/v1/capabilities`. If the capability it needs is missing, it fails with `CAPABILITY_MISSING` (exit 8) and reports the server version. A server without that endpoint (older than Phase 6) is treated as having no administrative capabilities. The API is [v1](api.md).
