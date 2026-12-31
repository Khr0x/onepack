# Verified client matrix

> We do not promise "full compatibility" with NuGet: only what is listed here as verified
> ([ADR-009](adr/README.md#adr-009), [ADR-019](adr/README.md#adr-019)).
>
> Last updated: 2026-12-31

## Joint CI acceptance

The [CI workflow](../.github/workflows/ci.yml) requires the following ten client
jobs, the Rust and operations checks, the two NuGet recovery jobs, mixed
recovery and the [shared-server benchmark](performance.md#mixed-profile).
Each successful client job uploads a `cell-*` artifact containing the tested
checkout SHA. The final job rejects missing cells, failed or skipped jobs,
mismatched commits, missing measurements and metadata request errors.

| Platform | Required checks |
|---|---|
| Ubuntu 24.04 | .NET 8, .NET 10 behind a TLS proxy, each of the three npm and three Python combinations below |
| macOS 15 | .NET 10 and the native keychain |
| Windows 2025 | .NET 8, nuget.exe and the native credential manager |

For a given commit, check the **NuGet, npm and PyPI acceptance** job in its
[CI run](https://github.com/Khr0x/onepack/actions/workflows/ci.yml). It prints
the ten cells and SHA. The `bench-results` artifact identifies the exact mixed
clients, host, resource measurements and commit. On pull requests this is
the checkout of the test merge. SDK 8 and 10 matrix jobs use their latest
available feature bands. The mixed profile pins SDK 8.0.301.

## Mixed registry recovery

The [mixed registry drill](runbooks/recovery-test.md#mixed-registry-drill)
passed locally on 2026-12-31 from macOS arm64 to a Linux arm64 container in
Docker Desktop. The source upgraded a schema 5 NuGet backup to schema 7.
The Linux target restored the mixed snapshot and served byte-identical
packages to .NET SDK 8.0.301, npm 11.15.0 on Node 24.16.0 and pip 26.3.1
on Python 3.14.6. All clients ran on macOS. This result covers one
local configuration. See the CI evidence above for other environments.

## Python client checks

Local conformance runs on macOS arm64 with Python 3.14.6 on 2026-12-31
used the combinations below.

| pip | Twine | Local scenarios |
|---|---|---|
| 24.3.1 | 6.2.0 | F1–F14 passed |
| 25.3 | 6.2.0 | F1–F14 passed |
| 26.3.1 | 7.0.0 | F1–F14 passed |

In a disposable virtual environment, install one pair plus `build==1.6.1`,
`setuptools==84.2.1` and `wheel==0.48.0`. Run [the Python suite](../scripts/e2e-pypi.sh).
The suite runs all four shell blocks from the [Python guide](cli.md#private-python-feeds)
on a dedicated feed. It checks `onepack python init`, `doctor`, the origin
of both downloads in the pip report and rejection of conflicting settings
and revoked credentials. It also builds local fixtures, publishes with Twine and installs from a private
index with fresh targets and caching disabled. Source builds reuse the
preinstalled tools. The suite covers private dependencies, hash pins,
prereleases, duplicate files, permissions, revocation, blocking and restore.

Use a [single private index](cli.md#private-python-feeds) to avoid dependency
confusion. There is no proxy, search endpoint, PyPI JSON API, yank, egg or
ZIP sdist support. Other Python clients remain unverified.

## npm client checks

The following combinations passed locally on macOS arm64 on 2026-12-31.
The [CI matrix](../.github/workflows/ci.yml) runs the same script on Linux.
These results apply to the local schema 7 build.

| Node.js | npm | Local result |
|---|---|---|
| 22.14.0 | 10.9.2 | Passed |
| 24.16.0 | 11.15.0 | Passed |
| 26.15.1 | 11.21.3 | Passed |

Run `./scripts/e2e-npm.sh` with Node, npm, Rust and Python 3 on PATH. The test
uses a temporary loopback server and fresh caches. It configures publisher
and consumer projects with `onepack npm init`, checks them with `onepack doctor`
and checks for leaked credentials in output, npmrc files, lockfiles and logs.
It covers scoped and unscoped publication, metadata, dist-tags, transitive
installation, lockfile integrity, revocation, feed isolation and version blocking.
Yarn and pnpm remain unverified. See [npm setup](cli.md#private-npm-feeds).

## Administrative compatibility

Local checks on 2026-12-31 paired binaries from `01a4049` with the working
schema 6 build. Each row used a separate data directory.

| CLI | Server | Verified behavior |
|---|---|---|
| Schema 5 build | Schema 6 build | Create a NuGet feed by default, read it, change quotas and list feeds with extra fields. |
| Schema 6 build | Schema 5 build | Read a missing format as NuGet, create a feed, update quotas and reject npm and PyPI creation before sending the request. |
| Schema 6 build | Schema 6 build | Manage typed feeds and scoped grants. Only NuGet serves packages. |

The upgrade rehearsal restored five NuGet packages byte for byte. The older
server requires a pre-upgrade backup for rollback. See [feed formats](api.md#feed-formats).

## Protocol resources

| Resource (`@type`) | Route | Notes |
|---|---|---|
| `PackageBaseAddress/3.0.0` | `/nuget/{feed}/v3/flat/` | Includes unlisted and blocked versions; downloading a blocked one responds `410`. |
| `RegistrationsBaseUrl/3.6.0` | `/nuget/{feed}/v3/registration/` | Includes SemVer 2.0.0, unlisted versions (`listed: false`) and blocked ones (with `deprecation`). Pages of 64 versions, inline up to 128. No gzip compression. |
| `SearchQueryService` (and `/3.0.0-beta`, `/3.0.0-rc`, `/3.5.0`) | `/nuget/{feed}/v3/query` | `q`, `skip`, `take`, `prerelease`, `semVerLevel`, `packageType`. Listed versions only. Syntax: free terms, `id:` and `packageid:`. |
| `SearchAutocompleteService` (and `/3.0.0-beta`, `/3.0.0-rc`, `/3.5.0`) | `/nuget/{feed}/v3/autocomplete` | Ids (`q`) and the versions of an id (`id`). |
| `PackagePublish/2.0.0` | `/nuget/{feed}/v2/package` | `PUT` (publish), `DELETE` (unlist), `POST` (relist). Errors carry a stable code at the start of the text (`CODE: message`). |

Not implemented: V2 API (OData), catalog, `ReadmeUriTemplate`, `PackageDetailsUriTemplate`, symbol server, download counts (always 0) and embedded icons (`iconUrl` only if the package declares a URL).

## Clients

Legend: ✅ verified · ⏳ pending · ➖ out of current scope.

Reference CI: run [37185158143](https://github.com/Khr0x/onepack/actions/runs/37185158143) (2026-10-04).

| Client | Version | Platform | Verified operations | How | Status |
|---|---|---|---|---|---|
| `dotnet` CLI | SDK 8.0 (previous LTS) | Linux | push, 409, search (with and without prerelease, exact), restore with a range, delete (unlist) | `scripts/e2e-dotnet.sh` in CI | ✅ [CI](https://github.com/Khr0x/onepack/actions/runs/37185158143) |
| `dotnet` CLI | SDK 10.0 (current LTS) | Linux, behind nginx with TLS | same as above, over HTTPS with a private CA | `ONEPACK_E2E_TLS=1` in CI | ✅ [CI](https://github.com/Khr0x/onepack/actions/runs/37185158143) |
| `dotnet` CLI | SDK 8.0 and 10.0 | macOS | same as above | `scripts/e2e-dotnet.sh` in CI | ✅ [CI](https://github.com/Khr0x/onepack/actions/runs/37185158143) |
| `dotnet` CLI | SDK 8.0 | Windows | restore with credentials in `NuGet.Config`, run | `tests/conformance-dotnet/e2e-windows.ps1` in CI | ✅ [CI](https://github.com/Khr0x/onepack/actions/runs/37185158143) |
| `nuget.exe` | latest from dist.nuget.org | Windows | push, 409, search (with and without prerelease), install with a range | `tests/conformance-dotnet/e2e-windows.ps1` in CI | ✅ [CI](https://github.com/Khr0x/onepack/actions/runs/37185158143) |
| GitHub Actions | — | Linux, macOS, Windows | push and restore with credentials injected through environment variables | the CI jobs themselves | ✅ [CI](https://github.com/Khr0x/onepack/actions/runs/37185158143) |
| Visual Studio | — | Windows | browsing and restore | manual | ⏳ deferred to the pilot (Phase 8) |
| JetBrains Rider | — | Windows / macOS | browsing and restore | manual | ⏳ deferred to the pilot (Phase 8) |
| Azure Pipelines | — | Linux | restore and push | — | ➖ no test environment |

### Manual verification (IDE)

1. Add the feed with credentials (Visual Studio: *Tools → Options → NuGet Package Manager → Package Sources*; Rider: *NuGet → Sources*).
2. Search for `Onepack.Fixture` with and without prerelease and open the details of `Onepack.Fixture.Rich` (title, authors, license, tags).
3. Install `Onepack.Fixture.Ranged` in a project and check that `Onepack.Fixture.Basic` 1.1.0 is restored.
4. Record the IDE version, the date and the result here.

## Client quirks found

| Client | Behavior | How it is handled |
|---|---|---|
| `dotnet nuget push` | Sends the `PUT` to `{PackagePublish}/` with a trailing slash. | Both forms are accepted. |
| `dotnet nuget push` | Queries the service index with Basic (after the `401`) and publishes with `X-NuGet-ApiKey`. | The NuGet routes accept both mechanisms (ADR-011). |
| `dotnet restore` | On a download error it shows the HTTP status and reason phrase, not the body. | Blocked versions respond `410` with the reason phrase `PACKAGE_BLOCKED - version blocked by the registry` ([docs/security.md](security.md)). |
| `dotnet restore` | With a revoked or expired token it only shows `NU1301: Unable to load the service index`, without mentioning the credential. | `onepack exec` checks the credential before running the command and explains the failure ([cli](cli.md#nugetconfig-and-nuget-credentials)); the server log records the reason (`reason="revoked"`). |
| `nuget.exe search` | Does not accept `-ConfigFile` (`push` and `install` do); it reads the `NuGet.Config` in the current directory. | It runs from the directory with the feed configuration. |
