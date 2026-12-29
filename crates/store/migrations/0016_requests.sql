-- Paid Menu fulfilled/open requests and out-of-order/partial refund history.
CREATE TABLE IF NOT EXISTS requests (
    provider     TEXT NOT NULL,
    payment_id   TEXT NOT NULL,
    code         TEXT NOT NULL DEFAULT '',
    kind         TEXT NOT NULL DEFAULT '',
    title        TEXT NOT NULL DEFAULT '',
    price        INTEGER NOT NULL DEFAULT 0,
    currency     TEXT NOT NULL DEFAULT '',
    paid         INTEGER NOT NULL DEFAULT 0,
    viewer       TEXT NOT NULL DEFAULT '',
    message      TEXT NOT NULL DEFAULT '',
    state        TEXT NOT NULL DEFAULT 'open' CHECK(state IN ('open', 'done')),
    refund_state TEXT NOT NULL DEFAULT 'none' CHECK(refund_state IN ('none', 'partial', 'refunded', 'disputed')),
    refunded     INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    done_at      INTEGER,
    PRIMARY KEY (provider, payment_id)
);

CREATE INDEX IF NOT EXISTS requests_list_idx
    ON requests(state DESC, created_at DESC, provider DESC, payment_id DESC);

CREATE INDEX IF NOT EXISTS requests_done_prune_idx
    ON requests(done_at) WHERE state = 'done';

CREATE TABLE IF NOT EXISTS request_refund_events (
    provider             TEXT NOT NULL,
    payment_id           TEXT NOT NULL,
    event_key            TEXT NOT NULL,
    kind                 TEXT NOT NULL CHECK(kind IN ('partial', 'refunded', 'disputed')),
    amount_minor         INTEGER,
    total_refunded_minor INTEGER,
    digits               INTEGER,
    currency             TEXT NOT NULL DEFAULT '',
    created_at           INTEGER NOT NULL,
    PRIMARY KEY (provider, payment_id, event_key)
);
