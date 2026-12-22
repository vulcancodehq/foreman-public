CREATE TABLE build_slots (
    lease_id TEXT PRIMARY KEY,
    slot_kind TEXT NOT NULL CHECK (slot_kind IN ('build')),
    slot_index INTEGER NOT NULL CHECK (slot_index >= 0),
    holder_id TEXT NOT NULL,
    repo TEXT,
    acquired_at TEXT NOT NULL,
    heartbeat_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    UNIQUE (slot_kind, slot_index)
);

CREATE INDEX idx_build_slots_kind_expires
    ON build_slots (slot_kind, expires_at);

CREATE INDEX idx_build_slots_holder
    ON build_slots (holder_id);

CREATE INDEX idx_build_slots_repo
    ON build_slots (repo);

CREATE TABLE port_leases (
    slot INTEGER PRIMARY KEY CHECK (slot >= 0),
    attempt_id TEXT NOT NULL UNIQUE REFERENCES lanes(attempt_id) ON DELETE CASCADE,
    port_base INTEGER NOT NULL CHECK (port_base > 0),
    port_count INTEGER NOT NULL CHECK (port_count > 0),
    leased_at TEXT NOT NULL
);

CREATE TABLE host_pressure_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sampled_at TEXT NOT NULL,
    level TEXT NOT NULL CHECK (level IN ('normal', 'warn', 'critical')),
    total_bytes INTEGER NOT NULL CHECK (total_bytes >= 0),
    available_bytes INTEGER NOT NULL CHECK (available_bytes >= 0),
    swap_used_bytes INTEGER NOT NULL CHECK (swap_used_bytes >= 0),
    raw_level INTEGER NOT NULL
);

CREATE INDEX idx_host_pressure_samples_sampled_at
    ON host_pressure_samples (sampled_at);

CREATE TABLE repo_quotas (
    repo TEXT PRIMARY KEY REFERENCES repos(repo) ON DELETE CASCADE,
    max_lanes INTEGER CHECK (max_lanes IS NULL OR max_lanes >= 0),
    max_builds INTEGER CHECK (max_builds IS NULL OR max_builds >= 0),
    weight INTEGER NOT NULL DEFAULT 1 CHECK (weight >= 1),
    updated_at TEXT NOT NULL
);
