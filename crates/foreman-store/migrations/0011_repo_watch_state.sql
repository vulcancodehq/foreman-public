CREATE TABLE repo_watch_state (
    repo TEXT PRIMARY KEY NOT NULL,
    state_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
