ALTER TABLE craft_identity_browser_flows
    ADD COLUMN return_to text CHECK (char_length(return_to) BETWEEN 1 AND 2048);

ALTER TABLE craft_identity_provider_proofs
    ADD COLUMN return_to text CHECK (char_length(return_to) BETWEEN 1 AND 2048);

ALTER TABLE craft_identity_provision_attempts
    ADD COLUMN return_to text CHECK (char_length(return_to) BETWEEN 1 AND 2048);

-- All six migrations add tables or change only the tables introduced by this rollout.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (210, 209), (211, 209), (212, 209), (213, 209), (214, 209), (215, 209);
