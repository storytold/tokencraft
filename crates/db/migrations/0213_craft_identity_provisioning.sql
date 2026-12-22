ALTER TABLE craft_identity_browser_flows ADD COLUMN invitation_code text;

CREATE TABLE craft_identity_provision_attempts (
    sign_in_digest bytea PRIMARY KEY CHECK (octet_length(sign_in_digest) = 32),
    principal_id uuid NOT NULL,
    verified_email text,
    invitation_code text,
    expires_at timestamptz NOT NULL DEFAULT (statement_timestamp() + interval '5 minutes')
);
CREATE INDEX craft_identity_provision_attempts_expiry ON craft_identity_provision_attempts (expires_at);

CREATE TABLE craft_identity_provisioned (
    principal_id uuid PRIMARY KEY,
    operation_id uuid NOT NULL UNIQUE,
    user_id text NOT NULL UNIQUE,
    redeemed_invitation_code text
);

CREATE TABLE craft_identity_provision_cancellations (
    principal_id uuid PRIMARY KEY,
    operation_id uuid NOT NULL UNIQUE
);
