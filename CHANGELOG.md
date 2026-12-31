# Changelog

All notable changes to onepack are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/). Before 1.0, minor versions may
include incompatible changes; release notes call them out.

Release notes for a tag are generated from the matching version section by
[`scripts/changelog-notes.sh`](scripts/changelog-notes.sh).

<!-- Maintainers: move Unreleased entries to the version section and replace TBD with the tag date before publishing. -->

## [Unreleased]

### Added

- [Joint registry acceptance](docs/compatibility.md#joint-ci-acceptance) checks ten client combinations, mixed recovery and private dependency resolution on a shared release server. CI records CPU, memory and latency by commit.

- A [mixed registry recovery drill](docs/runbooks/recovery-test.md#mixed-registry-drill)
  verifies the upgrade from a NuGet-only backup, concurrent publication,
  crash recovery, isolation and clean downloads after restoring on Linux.
  The runbook now covers replaying access changes before reopening traffic.

- `onepack python init` prepares a project directory with pip and Twine
  settings without storing credentials. `onepack doctor` now checks the
  private index, both files and conflicting source overrides. See the
  [Python walkthrough](docs/cli.md#private-python-feeds).

- Private Python feeds accept wheels and source distributions from Twine.
  pip can resolve private dependencies through the HTML and JSON Simple API.
  Each distribution has its own SHA-256 digest and immutable filename. This
  adapter uses the existing schema 7. See [Python setup](docs/cli.md#private-python-feeds).

- `onepack npm init` configures a project registry by scope or explicit default.
  It previews additions, preserves existing settings and writes only a token
  variable reference. `onepack doctor` now checks npm identity and project
  configuration. See the [npm walkthrough](docs/cli.md#private-npm-feeds).

- Private npm feeds support scoped and unscoped publication, package metadata,
  dist-tags, tarball downloads, `npm install` and `npm ci`. Use a feed-scoped
  Bearer token in [your npm configuration](docs/cli.md#private-npm-feeds).
- Schema 7 stores tags alongside immutable versions. Back up the data directory
  and run `onepackd migrate` before starting the new server. To roll back,
  restore the pre-upgrade backup with the earlier server.

### Changed

- The API, `onepack` and `onepackd` can create and manage feeds with an
  immutable `nuget`, `npm` or `pypi` format. NuGet remains the default. Use `onepack feed create NAME --format FORMAT`.
- Schema 6 records each feed's format and each version's primary file. Existing
  NuGet packages keep their URLs, permissions and content hashes. Back up the
  data directory before running `onepackd migrate`. Older servers require a
  pre-upgrade backup to roll back.

### Fixed

- Restoring a live backup now releases its temporary maintenance lock on the
  verified copy. Publishers can resume immediately after startup.

- The quick start reads and removes the initial administrative credential with
  `onepackd initial-token`, which works inside the distroless image.
- `install.sh` installs `onepackd` when `ONEPACK_INSTALL_SERVER=1`, verifies its
  own release archive, and fails if the archive or checksum is missing. The
  server is Linux-only.
- The quick start pins the `local` context with `--use`, clears inherited
  `ONEPACK_CONTEXT`/`ONEPACK_URL`, stops before reading the credential if the
  context cannot be saved, and removes the initial credential only when the
  login that just ran succeeds.
- The container runbook installs the CLI and selects the Compose registry before
  login, so a fresh profile no longer fails with `CONTEXT_MISSING` and a failed
  selection cannot send the token to a previous registry.
- `install.sh` validates both archives before replacing either binary, so a
  broken server archive cannot leave a half-updated installation.

## [0.1.0] - TBD

First public release.

### Added

- Private NuGet V3 registry: publish, search, metadata, download, restore,
  unlist, and relist.
- Feeds, users, service accounts, per-feed roles, optional publish patterns,
  expiring tokens, and immediate revocation.
- SQLite metadata, immutable content-addressed blobs, package inspection,
  quotas, version blocking, audit log, and integrity checks.
- CLI administration, credential contexts, `onepack exec`, and `nuget init`.
- Backup, restore, recovery, health checks, Prometheus metrics, systemd and
  container deployment examples.
- Open-source quick start: multi-arch `ghcr.io/khr0x/onepack` image,
  checksum-verifying `install.sh`, and `compose.yaml`.
- Community health files, issue and pull request templates, and Dependabot
  configuration.

### Changed

- Project documentation, code comments, scripts, and test messages are now
  English-only.
- Updated `rustls-webpki`, `webpki-roots`, `webpki-root-certs`, and Tokio.
- Updated `sqlx` to 0.9.1 and `libsqlite3-sys` to 0.39.1.

### Fixed

- RUSTSEC-2026-0381, RUSTSEC-2026-0382, RUSTSEC-2026-0383, and
  RUSTSEC-2026-0386.
- RUSTSEC-2026-0459 (bundled SQLite) via `libsqlite3-sys` 0.39.1.
- RUSTSEC-2026-0592 via the transitive `url` dependency, updated to 2.5.9.
