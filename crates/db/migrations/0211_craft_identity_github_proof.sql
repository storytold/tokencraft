ALTER TABLE craft_identity_browser_flows
    DROP CONSTRAINT craft_identity_browser_flows_check1,
    ADD COLUMN local_sso_connection_id text,
    ADD CHECK (num_nonnulls(local_password_version, local_sso_connection_id)
        = CASE WHEN local_user_id IS NULL THEN 0 ELSE 1 END);

-- A provider proof cannot be interpreted as a password proof by an older gateway.
ALTER TABLE craft_identity_confirms
    ALTER COLUMN local_password_version DROP NOT NULL,
    ADD COLUMN local_sso_connection_id text,
    ADD CHECK (num_nonnulls(local_password_version, local_sso_connection_id) = 1);

CREATE TABLE craft_identity_github_proofs (
    state_digest bytea PRIMARY KEY CHECK (octet_length(state_digest) = 32),
    binding_digest bytea NOT NULL CHECK (octet_length(binding_digest) = 32),
    verifier text NOT NULL CHECK (length(verifier) = 43),
    expires_at timestamptz NOT NULL
);
CREATE INDEX craft_identity_github_proofs_expiry ON craft_identity_github_proofs (expires_at);
