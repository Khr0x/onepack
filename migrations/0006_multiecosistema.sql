-- Keep the v1 feed.format CHECK and all existing foreign keys intact.
-- The authoritative format for new and migrated feeds lives here.
CREATE TABLE feed_format (
    feed_id INTEGER PRIMARY KEY REFERENCES feed (id) ON DELETE CASCADE,
    format  TEXT NOT NULL CHECK (format IN ('nuget', 'npm', 'pypi'))
) STRICT;

INSERT INTO feed_format (feed_id, format)
SELECT id, 'nuget' FROM feed;

-- The primary blob remains on package_version for existing NuGet readers.
CREATE TABLE version_file (
    version_id INTEGER NOT NULL REFERENCES package_version (id),
    filename   TEXT NOT NULL CHECK (length(filename) > 0),
    kind       TEXT NOT NULL CHECK (length(kind) > 0),
    sha256     TEXT NOT NULL REFERENCES blob (sha256),
    size       INTEGER NOT NULL CHECK (size >= 0),
    PRIMARY KEY (version_id, filename)
) STRICT;

CREATE INDEX version_file_blob ON version_file (sha256);

-- All v1 versions are NuGet. Their identity keys already use the flat container's
-- normalized casing and omit build metadata. A missing blob must fail the migration.
INSERT INTO version_file (version_id, filename, kind, sha256, size)
SELECT v.id, v.normalized_package_id || '.' || v.normalized_version || '.nupkg',
       'package', v.blob_sha256, b.size
FROM package_version v LEFT JOIN blob b ON b.sha256 = v.blob_sha256;
