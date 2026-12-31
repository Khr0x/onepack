# Recovery test

> Phase 7 gate: backup on one server, restore on **other infrastructure**, and `dotnet restore` of a project against the restored server ([ADR-017](../adr/README.md#adr-017)).
> Last updated: 2026-12-31

## Automated (CI)

[`scripts/e2e-recovery.sh`](../../scripts/e2e-recovery.sh) splits the two halves, and CI runs them on different machines and operating systems:

| Job | Machine | What it does |
|---|---|---|
| `Recovery (1/2) backup on Linux` | `ubuntu-24.04` | Publishes the fixtures with `dotnet pack` and `onepack package push`, makes the backup **with the server running**, checks that maintenance ends and writes are accepted again, and runs `onepackd check`. Uploads the backup as an artifact. |
| `Recovery (2/2) restore on macOS` | `macos-15` | Downloads the backup and restores it into an empty directory (and checks that it does not restore over existing data). Runs `check`, starts with **a different public URL**, and verifies that the origin's CI token still works. Runs `onepack nuget init` and `onepack exec -- dotnet restore` with empty caches, runs the consumer, and compares the downloaded packages byte for byte with those published at the origin. |

In local mode, `scripts/e2e-recovery.sh` with no arguments runs both halves on the same machine.

## Mixed registry drill

Run [the mixed recovery suite](../../scripts/e2e-mixed-recovery.sh) from a
checkout containing commit `01a4049a205469bdc93c4589af76d12659624771`.
Use Bash, Rust, a local Docker engine with Linux containers, the .NET SDK,
Node with npm and an active [Python test environment](../compatibility.md#python-client-checks)
with requests installed. The script builds the schema 5 binaries from Git.
To reuse a build of that commit set `ONEPACK_V1_BIN_DIR` to the directory
containing both `onepack` and `onepackd`.

```bash
bash scripts/e2e-mixed-recovery.sh
```

The origin and target use disposable data and different loopback ports.
On macOS, Docker Desktop provides a separate Linux VM. The script copies
the backup over stdin to the container's private filesystem. It removes
the container on exit. Docker and Cargo may retain build caches.

- Restore a live v1 NuGet backup into the current schema. Verify the
  original reader, publisher, quota and bytes. Publish `mixed-lib@1.0.0`
  concurrently as a NuGet package, npm tarball, Python wheel and sdist.
  Check identities, quotas, role restrictions and hidden feeds.
- A dedicated test build aborts once between persisting a blob and
  recording the version. Check the orphan, restart with immediate cleanup
  while uploads are idle, and verify all five referenced blobs. Keep
  production GC grace periods longer than the longest upload.
- Block both Python distributions, check the other feeds, then unblock.
  Take a hot backup. Revoke an npm reader token and block the older NuGet
  version after the snapshot. Confirm a copy with a damaged sdist fails
  before restoring the intact backup on Linux.
- [Replay both controls](backup-restore.md#before-reopening-the-registry)
  offline and check the audit trail, HTTP 401 and 410. Repeat the access
  checks and clean dotnet, npm and pip consumption on the new URL. The
  four authorized files must match their originals byte for byte.
  The blocked fifth file remains covered by the integrity check.

## Manual (real infrastructure)

To repeat it with your own servers:

1. **Origin**: with the service running, `onepackd backup --data-dir /var/lib/onepack --output /tmp/onepack-backup` and `tar -czf onepack-backup.tar.gz -C /tmp onepack-backup`.
2. Copy the file to a **different machine** (another host, network, or provider), with onepackd installed ([installation](install.md)).
3. **Destination**: `tar -xzf onepack-backup.tar.gz`, `onepackd restore --from onepack-backup --data-dir /var/lib/onepack`, `onepackd check --data-dir /var/lib/onepack`. Configure `ONEPACK_PUBLIC_URL` with the destination URL and follow the [access checks before reopening](backup-restore.md#before-reopening-the-registry).
4. From a workstation with a project that depends on packages from the registry: `onepack context add destination --url <URL>`, `onepack nuget init --feed <feed> --pattern '<Prefix>.*'`, empty the caches (`dotnet nuget locals all --clear`), and run `onepack exec --feed <feed> -- dotnet restore`.
5. Record the result below.

## Record

| Date | Origin | Destination | Versions / blobs | Backup / restore duration | `dotnet restore` | Owner |
|---|---|---|---|---|---|---|
| 2026-10-04 | macOS (local) | macOS (local, another directory and URL) | 5 / 5 | < 1 s / < 1 s | ✅ | automated |
| | | | | | | |
