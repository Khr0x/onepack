-- Tags can move within a package, never across feeds or package identities.
CREATE TABLE package_tag (
    feed_id INTEGER NOT NULL,
    normalized_package_id TEXT NOT NULL,
    tag TEXT NOT NULL CHECK(length(tag) > 0),
    normalized_version TEXT NOT NULL,
    PRIMARY KEY (feed_id, normalized_package_id, tag),
    FOREIGN KEY (feed_id, normalized_package_id)
        REFERENCES package (feed_id, normalized_package_id),
    FOREIGN KEY (feed_id, normalized_package_id, normalized_version)
        REFERENCES package_version (feed_id, normalized_package_id, normalized_version)
) STRICT;
