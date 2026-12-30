-- Lens packages, trust and revocation (P2-16, ADR 0051).
--
-- state_reason says why a lens is not enabled: 'installing' (row written,
-- key not yet), 'failures' (quarantined after five failed runs, ADR 0050),
-- 'revoked:<code>' (on its publisher's signed revocation list),
-- 'user' (disabled in the app). It is a short code, never text from a lens
-- or a publisher.
ALTER TABLE lenses ADD COLUMN state_reason TEXT CHECK (
    state_reason IS NULL OR (
        length(state_reason) BETWEEN 1 AND 64
        AND state_reason NOT GLOB '*[^a-z0-9_:]*'
    )
);

-- Where a publisher's signed revocation list is fetched (only when the user
-- checks for updates, through the egress broker), and the highest sequence
-- number accepted from it, so an older list is never applied again.
ALTER TABLE trusted_publishers ADD COLUMN revocation_url TEXT CHECK (
    revocation_url IS NULL OR (revocation_url GLOB 'https://*' AND length(revocation_url) <= 512)
);
ALTER TABLE trusted_publishers ADD COLUMN revocation_seq INTEGER NOT NULL DEFAULT 0 CHECK (
    revocation_seq >= 0
);
