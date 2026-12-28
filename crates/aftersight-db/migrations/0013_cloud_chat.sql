-- Cloud chat (P2-13, ADR 0047).
--
-- A provider the user marks as a private gateway (an OpenAI-compatible
-- endpoint on a private network) may resolve to a private address; every
-- request to it is marked in the ledger. auth_header is how the key is sent:
-- `bearer` (Authorization: Bearer) or `api_key` (Azure OpenAI's api-key).
ALTER TABLE cloud_providers
    ADD COLUMN private_gateway INTEGER NOT NULL DEFAULT 0 CHECK (private_gateway IN (0, 1));
ALTER TABLE cloud_providers
    ADD COLUMN auth_header TEXT NOT NULL DEFAULT 'bearer' CHECK (auth_header IN ('bearer', 'api_key'));

-- The ledger shows requests that went to a private gateway. The row HMAC
-- covers the mark only when it is set, so older rows verify unchanged.
ALTER TABLE egress_ledger
    ADD COLUMN private_gateway INTEGER NOT NULL DEFAULT 0 CHECK (private_gateway IN (0, 1));

-- Who answers a chat session: `local` (Ollama) or `cloud:<cloud_providers.id>`.
ALTER TABLE chat_sessions
    ADD COLUMN provider TEXT NOT NULL DEFAULT 'local' CHECK (
        provider = 'local'
        OR (provider GLOB 'cloud:[1-9]*' AND substr(provider, 7) NOT GLOB '*[^0-9]*'
            AND length(provider) <= 25)
    );
