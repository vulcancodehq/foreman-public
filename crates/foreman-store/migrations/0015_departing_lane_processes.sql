CREATE TABLE departing_lane_processes (
    attempt_id TEXT NOT NULL REFERENCES lanes(attempt_id) ON DELETE CASCADE,
    port_base INTEGER NOT NULL,
    pid INTEGER NOT NULL,
    start_time_ns INTEGER NOT NULL,
    PRIMARY KEY (attempt_id, port_base)
);
