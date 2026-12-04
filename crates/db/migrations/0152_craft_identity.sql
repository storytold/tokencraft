CREATE TABLE craft_identity_accounts (
    user_id text PRIMARY KEY,
    linked_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE craft_identity_sessions (
    token_digest bytea PRIMARY KEY CHECK (octet_length(token_digest) = 32),
    session_id text NOT NULL UNIQUE,
    session_version int NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX craft_identity_sessions_expiry ON craft_identity_sessions (expires_at);

CREATE TABLE craft_identity_browser_flows (
    state_digest bytea PRIMARY KEY CHECK (octet_length(state_digest) = 32),
    binding_digest bytea NOT NULL CHECK (octet_length(binding_digest) = 32),
    local_user_id text,
    local_session_version int,
    local_password_version int,
    local_authenticated_at timestamptz,
    expires_at timestamptz NOT NULL,
    CHECK ((local_user_id IS NULL) = (local_session_version IS NULL)),
    CHECK ((local_user_id IS NULL) = (local_password_version IS NULL)),
    CHECK ((local_user_id IS NULL) = (local_authenticated_at IS NULL))
);
CREATE INDEX craft_identity_browser_flows_expiry ON craft_identity_browser_flows (expires_at);

CREATE TABLE craft_identity_confirms (
    sign_in_digest bytea PRIMARY KEY CHECK (octet_length(sign_in_digest) = 32),
    local_user_id text NOT NULL,
    local_session_version int NOT NULL,
    local_password_version int NOT NULL,
    local_authenticated_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX craft_identity_confirms_expiry ON craft_identity_confirms (expires_at);
