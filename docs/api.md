# Administrative API `/api/v1`

> Phase 6 ([ADR-011](adr/README.md#adr-011), [ADR-015](adr/README.md#adr-015)).
> Last updated: 2026-12-31

Authentication: `Authorization: Bearer <token>` (Bearer only; the NuGet routes use Basic or `X-NuGet-ApiKey`). The request and response types live in `crates/api-client` and are shared by the server and the CLI.

## Endpoints

| Method and route | Description | Requires |
|---|---|---|
| `GET /capabilities` | Server version, API version and capabilities. | authenticated |
| `GET /whoami` | Principal, token (id and expiry) and grants. | authenticated |
| `GET /feeds` | Visible feeds, with usage and quotas. | authenticated |
| `POST /feeds` `{"name":"js","format":"npm"}` | Creates a feed. The format defaults to `nuget`. Duplicate names return `409 FEED_EXISTS`. | admin |
| `GET /feeds/{feed}` | Details. | read |
| `PATCH /feeds/{feed}` `{"max_storage_bytes", "max_versions"}` | Replaces the quotas (missing or `null`: no limit). | admin |
| `GET /principals` · `POST /principals` `{"name", "kind", "administrator"}` | | admin |
| `POST /principals/{name}/disable` | `409 LAST_ADMIN` for the last active administrator. | admin |
| `GET /tokens?principal=` · `POST /tokens` `{"principal", "name", "expires_in_days"}` | The `POST` response is the only one that includes the secret. | admin |
| `POST /tokens/{id}/revoke` | `404 TOKEN_NOT_FOUND` if there is no active token with that id. | admin |
| `GET /grants?principal=&feed=` | | admin |
| `PUT /feeds/{feed}/grants/{principal}` `{"role", "publish_patterns"}` | Creates or replaces. | admin |
| `DELETE /feeds/{feed}/grants/{principal}` | `204`; `404 GRANT_NOT_FOUND`. | admin |
| `GET /feeds/{feed}/packages` | Packages with their number of versions and the highest one. | read |
| `GET /feeds/{feed}/packages/{id}` | Versions by precedence. | read |
| `GET /feeds/{feed}/packages/{id}/{version}` | State, SHA-256, size; `blocked_reason` only for a Maintainer or an admin. | read |
| `POST /feeds/{feed}/packages/{id}/{version}/unlist` · `/relist` | Same rules as the NuGet protocol. | publish (and patterns) |
| `POST /feeds/{feed}/packages/{id}/{version}/block` · `/unblock` `{"reason"}` | Reason required and audited. | Maintainer |
| `GET /audit?feed=&action=` | Newest first; `action` filters by prefix. | admin |

A feed without read permission responds exactly like a nonexistent one (`404`). Denied attempts are audited.

## Feed formats

Each feed has a globally unique name and one immutable `format`. Create, list and
detail responses include this field. Clients reading older responses should
treat an absent field as `nuget`. An unknown format string returns
`400 INVALID_FEED_FORMAT`. A PATCH containing `format` returns
`409 FEED_FORMAT_IMMUTABLE` even for `null` or the current value. Quotas stay intact.

Check `GET /api/v1/capabilities` before creating a feed. The `formats` capability
enables administration of `nuget`, `npm` and `pypi` feeds, including quotas,
grants and audit records. Older servers can silently ignore the field.
The server advertises `formats.nuget`, `formats.npm` and `formats.pypi` for package operations.
The administrative block and unblock endpoints accept all three formats. Encode
a scoped npm ID as a single path segment, for example `%40acme%2Fwidgets`.
Package listing and version details cover NuGet and Python. The version DTO
reports the first file's SHA-256 and size. Use the Simple API for all files.
Unlist and relist apply only to NuGet. Read npm metadata with [npm view](cli.md#private-npm-feeds).
Authenticated requests
for packages on an unsupported or mismatched protocol return `404 FEED_NOT_FOUND`.

### Python package endpoints

These endpoints are relative to the public server URL. Send HTTP Basic with
the token as password. Bearer and NuGet API keys are rejected.

| Method | Path | Result |
|---|---|---|
| POST | `/pypi/{feed}/` | Twine multipart upload. The path without the final slash is also accepted. |
| GET | `/pypi/{feed}/simple/` | Normalized project names with available files. |
| GET | `/pypi/{feed}/simple/{project}/` | Files with SHA-256 and per-file Requires-Python. |
| GET, HEAD | `/pypi/{feed}/packages/{filename}` | Original bytes or headers. A blocked version returns 410. |

The [Simple API](https://packaging.python.org/en/latest/specifications/simple-repository-api/)
accepts both slash forms. Request `application/vnd.pypi.simple.v1+json` for
JSON or `text/html` for HTML. The default is HTML. Names normalize under
PEP 503. PEP 440 defines ordering, while `1.0` and `1.0.0` keep separate
identities. A new filename adds a file to that version. Uploading the same
filename and bytes returns 200. Changing the bytes returns 409
`VERSION_FILE_CONFLICT`. Files in a blocked version disappear from the
index even for exact pins. The admin API retains the version and its status.
See [upload limits and errors](security.md#python-inspection-and-access).

### Python configuration checks

`onepack python init` requires `formats.pypi` and a visible feed with
`format: pypi`. It requests `GET /pypi/{feed}/simple/` from the configured
server with Basic authentication and the Simple API v1 JSON media type.
It rejects redirects and unexpected response bodies. It never visits URLs
from existing configuration files. `onepack doctor` runs the same index
check using the current credential.

Missing capability returns `CAPABILITY_MISSING` (exit 8) on initialization.
A different feed type returns `FEED_FORMAT_MISMATCH` (exit 2). An invalid
index, missing access or failed authentication stops initialization before
any project files are written. See [diagnostics](cli.md#diagnostics).

### npm configuration checks

`onepack npm init` checks `formats.npm` before reading `GET /api/v1/feeds/{feed}`.
The feed must be visible and have `format: npm`. The CLI compares `principal`
from `GET /api/v1/whoami` with `username` from `GET /npm/{feed}/-/whoami`
using the same Bearer credential and configured base URL. The npm identity
endpoint by itself does not establish feed access. A missing capability,
wrong format or identity mismatch stops configuration before a file is written.

## Pagination

Lists return `{"items": [...], "next_cursor": "..." | null}`. For the next page, repeat the request with `?cursor=<next_cursor>`. `limit` ranges from 1 to 500 (50 by default). The cursor is opaque.

## Errors

```json
{
  "error": {
    "code": "AUTH_SCOPE_MISSING",
    "message": "the credential is valid, but lacks the packages:publish permission on this feed",
    "action": "ask an administrator for a sufficient role: `onepack grant add --principal <principal> --feed <feed> --role <role>`",
    "request_id": "3f9c0a1b2c3d4e5f"
  }
}
```

`code` is stable. Besides those in [security](security.md#errors): `AUTH_REQUIRED`, `AUTH_SCOPE_MISSING`, `AUTH_PREFIX_DENIED`, `AUTH_ADMIN_REQUIRED`, `NOT_FOUND`, `FEED_EXISTS`, `PRINCIPAL_EXISTS`, `PRINCIPAL_NOT_FOUND`, `TOKEN_NOT_FOUND`, `GRANT_NOT_FOUND`, `LAST_ADMIN`, `INVALID_REQUEST`, `INVALID_NAME`, `INVALID_CURSOR` and `INTERNAL`.

Every response, including those on the NuGet routes, carries the `X-Request-Id` header. The same id appears in the server's trace span. The server always generates it; one sent by the client is ignored.

## Compatibility

- New fields are added as optional and nobody rejects unknown fields: CLI N works with server N-1 and vice versa.
- `GET /capabilities` advertises `formats`, `formats.nuget`, `formats.npm`, `formats.pypi`, `feeds`, `feeds.quotas`, `principals`, `tokens`, `grants`, `packages`, `packages.listing`, `packages.availability` and `audit`. `api_version` changes only with incompatible changes.
