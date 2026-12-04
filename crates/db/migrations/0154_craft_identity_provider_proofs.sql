ALTER TABLE craft_identity_github_proofs RENAME TO craft_identity_provider_proofs;
ALTER INDEX craft_identity_github_proofs_expiry RENAME TO craft_identity_provider_proofs_expiry;

ALTER TABLE craft_identity_provider_proofs
    ADD COLUMN provider text NOT NULL DEFAULT 'github' CHECK (provider IN ('google', 'github')),
    ADD COLUMN nonce text CHECK (nonce IS NULL OR length(nonce) = 43),
    ADD CHECK ((provider = 'google') = (nonce IS NOT NULL));

-- Older gateways can complete a GitHub proof during a rollout or rollback.
CREATE VIEW craft_identity_github_proofs WITH (security_invoker = true) AS
    SELECT state_digest, binding_digest, verifier, expires_at
    FROM craft_identity_provider_proofs
    WHERE provider = 'github'
    WITH LOCAL CHECK OPTION;
