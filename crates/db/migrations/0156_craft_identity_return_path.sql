ALTER TABLE craft_identity_browser_flows
    ADD COLUMN return_to text CHECK (char_length(return_to) BETWEEN 1 AND 2048);

ALTER TABLE craft_identity_provider_proofs
    ADD COLUMN return_to text CHECK (char_length(return_to) BETWEEN 1 AND 2048);

ALTER TABLE craft_identity_provision_attempts
    ADD COLUMN return_to text CHECK (char_length(return_to) BETWEEN 1 AND 2048);
