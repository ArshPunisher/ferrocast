-- The last follower / paid-subscriber totals read from each connected channel (Counter widget),
-- so a counter shows the last number straight after the app starts. One row per platform and
-- metric; Kick's followers are counted by Ferrocast (`since_connected`) and live here too.
CREATE TABLE IF NOT EXISTS channel_totals (
    platform        TEXT NOT NULL,
    metric          TEXT NOT NULL,
    value           INTEGER,
    status          TEXT NOT NULL,
    reason          TEXT,
    rounded         INTEGER NOT NULL DEFAULT 0,
    since_connected INTEGER NOT NULL DEFAULT 0,
    updated_at      INTEGER,
    PRIMARY KEY (platform, metric)
);
