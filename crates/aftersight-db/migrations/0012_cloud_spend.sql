-- The monthly cloud budget (P2-12, ADR 0047): estimated spend per calendar
-- month (UTC), in micro-dollars. One row per month; the broker adds to it
-- before a cloud request and refuses when the total would pass
-- cloud.monthly_budget_usd.
CREATE TABLE cloud_spend (
    month INTEGER PRIMARY KEY CHECK (month BETWEEN 197001 AND 999912 AND month % 100 BETWEEN 1 AND 12),
    micro_usd INTEGER NOT NULL DEFAULT 0 CHECK (micro_usd >= 0)
);

-- Grants are looked up by purpose and provider at every use.
CREATE INDEX idx_egress_grants_purpose ON egress_grants (purpose, provider_id);
