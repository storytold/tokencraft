ALTER TABLE craft_identity_provider_proofs
    ADD COLUMN organization text CHECK (organization IS NULL OR char_length(organization) BETWEEN 1 AND 255);
