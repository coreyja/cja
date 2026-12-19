-- no-transaction
CREATE INDEX CONCURRENTLY idx_probe_things_tagged ON probe_things (tagged_at);
