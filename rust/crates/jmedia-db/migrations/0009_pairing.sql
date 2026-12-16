-- QR pairing claims for TV clients (Models.Settings.PairingClaim / Services.PairingService).
-- Lifecycle: PENDING -> CLAIMED -> REDEEMED, or EXPIRED. Rows are swept opportunistically.

CREATE TABLE IF NOT EXISTS pairing_claim (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    code             TEXT NOT NULL UNIQUE,
    status           TEXT NOT NULL DEFAULT 'PENDING',
    created_at       TEXT,
    expires_at       TEXT,
    target_url       TEXT,
    profile_id       INTEGER,
    device_name      TEXT,
    user_id          TEXT,
    username         TEXT,
    token            TEXT,
    token_expires_at TEXT,
    poll_count       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_pairing_code ON pairing_claim (code);
