-- Existing keys, rotations, management keys and workload grants carry no Wallet authority.
-- Creating a new table avoids rewriting or scanning existing project credentials.
CREATE TABLE public.gateway_wallet_key_grants (
    key_id text PRIMARY KEY REFERENCES public.gateway_project_keys(id) ON DELETE CASCADE,
    user_id text NOT NULL,
    linked_subject text NOT NULL,
    authorized_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (216, 215);
