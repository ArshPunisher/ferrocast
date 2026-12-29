-- Part 1: Sponsor Desk (sponsors, per-session aggregates, crash-safe showings with screenshots).
CREATE TABLE sponsors (
    id            TEXT PRIMARY KEY,
    sort_order    INTEGER NOT NULL DEFAULT 0,
    name          TEXT NOT NULL,
    label         TEXT NOT NULL,
    language      TEXT NOT NULL,
    position      TEXT NOT NULL,
    size          TEXT NOT NULL,
    every_min     INTEGER,
    show_s        INTEGER NOT NULL,
    enabled       INTEGER NOT NULL DEFAULT 1,
    has_image     INTEGER NOT NULL DEFAULT 0,
    image_version INTEGER NOT NULL DEFAULT 0,
    image_mime    TEXT,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE sponsor_sessions (
    session_id       TEXT NOT NULL,
    sponsor_id       TEXT NOT NULL,
    sponsor_name     TEXT NOT NULL,
    sponsor_label    TEXT NOT NULL DEFAULT '',
    sponsor_language TEXT NOT NULL DEFAULT 'en',
    started_at       INTEGER NOT NULL,
    ended_at         INTEGER,
    shown            INTEGER NOT NULL DEFAULT 0,
    planned          INTEGER NOT NULL DEFAULT 0,
    seconds_json     TEXT NOT NULL DEFAULT '{}',
    viewers_json     TEXT NOT NULL DEFAULT '{}',
    dest_names_json  TEXT NOT NULL DEFAULT '{}',
    updated_at       INTEGER NOT NULL,
    PRIMARY KEY (session_id, sponsor_id)
);

CREATE INDEX idx_sponsor_sessions_started ON sponsor_sessions(started_at DESC);

CREATE TABLE sponsor_showings (
    id               TEXT PRIMARY KEY,
    session_id       TEXT NOT NULL,
    sponsor_id       TEXT NOT NULL,
    sponsor_name     TEXT NOT NULL,
    sponsor_label    TEXT NOT NULL,
    sponsor_language TEXT NOT NULL,
    started_at       INTEGER NOT NULL,
    ended_at         INTEGER,
    manual           INTEGER NOT NULL DEFAULT 0,
    planned_s        INTEGER NOT NULL DEFAULT 0,
    seconds_json     TEXT NOT NULL DEFAULT '{}',
    viewers_json     TEXT NOT NULL DEFAULT '{}',
    checkpoint_at    INTEGER NOT NULL,
    finalized        INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (session_id, sponsor_id) REFERENCES sponsor_sessions(session_id, sponsor_id) ON DELETE CASCADE
);

CREATE INDEX idx_sponsor_showings_session ON sponsor_showings(session_id, sponsor_id, started_at ASC);
CREATE INDEX idx_sponsor_showings_open ON sponsor_showings(id) WHERE finalized = 0;

CREATE TABLE sponsor_showing_screenshots (
    showing_id TEXT PRIMARY KEY REFERENCES sponsor_showings(id) ON DELETE CASCADE,
    mime       TEXT NOT NULL,
    blob       BLOB NOT NULL
);
