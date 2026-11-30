-- sona-migration-version: 0006_maintenance_sweep_indexes
-- sona-migration-checksum: sha256:210d0c270067ac27856650a46166e016c6649e3e9e8a9ae6434e28850af211b4
CREATE INDEX upload_sessions_active_expiry
ON upload_sessions(expires_at) WHERE state = 'active';

CREATE INDEX shares_open_expiry
ON shares(expires_at) WHERE state IN ('pending', 'active');

DROP INDEX changes_cursor;

INSERT INTO schema_migrations (version, checksum, applied_at)
VALUES ('0006_maintenance_sweep_indexes', 'sha256:210d0c270067ac27856650a46166e016c6649e3e9e8a9ae6434e28850af211b4', unixepoch() * 1000);
