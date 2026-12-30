-- A newly provisioned Craft ID account has no legacy ArtCraft SSO row.
-- Record only the subject verified at product-session issuance, never a
-- credential. Do not grant a new login method or mutate any prior link.
CREATE TABLE public.craft_identity_project_subjects (
    user_id text PRIMARY KEY REFERENCES public.craft_identity_accounts(user_id) ON DELETE CASCADE,
    linked_subject text NOT NULL UNIQUE
);

CREATE VIEW public.gateway_wallet_subjects AS
    SELECT user_id, linked_subject FROM public.craft_identity_project_subjects
    UNION ALL
    SELECT legacy.user_id, legacy.provider_user_id
    FROM public.user_sso_connections legacy
    WHERE legacy.provider = 'artcraft' AND NOT EXISTS (
        SELECT 1 FROM public.craft_identity_project_subjects verified
        WHERE verified.user_id = legacy.user_id OR verified.linked_subject = legacy.provider_user_id
    );

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (217, 215);
