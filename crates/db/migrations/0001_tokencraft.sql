-- TokenCraft initial schema for PostgreSQL 17.
-- Apply to an empty database with admin-cli migrate. SQLx owns the migration ledger.
-- Use a new numbered migration for every subsequent change.

-- Entity identifiers

CREATE FUNCTION public.crockford_entity_id(kind text, value uuid) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT
    SET search_path TO 'pg_catalog'
    AS $$
    SELECT kind || '_' || string_agg(
        substr('0123456789abcdefghjkmnpqrstvwxyz',
            1 + substring(bits FROM position FOR 5)::integer, 1),
        '' ORDER BY position)
    FROM (SELECT B'00' || ('x' || replace(value::text, '-', ''))::bit(128) AS bits) input
    CROSS JOIN generate_series(1, 126, 5) AS digit(position)
$$;

CREATE FUNCTION public.mint_entity_id(kind text) RETURNS text
    LANGUAGE plpgsql STRICT
    SET search_path TO 'pg_catalog'
    AS $$
DECLARE
    millis bigint := floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint;
    entropy text := replace(gen_random_uuid()::text, '-', '');
BEGIN
    RETURN public.crockford_entity_id(kind,
        (lpad(to_hex(millis), 12, '0') || left(entropy, 12) || right(entropy, 8))::uuid);
END
$$;

-- Shared sequences

CREATE SEQUENCE public.gateway_cost_alert_sequence;

CREATE SEQUENCE public.gateway_queue_turn_seq;

-- Tables

CREATE TABLE public.account_audit_logs (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('aaudit'::text) NOT NULL,
    account_id text NOT NULL,
    actor_user_id text,
    impersonation_session_id text,
    user_id text,
    event text NOT NULL,
    target_type text,
    target_id text,
    data jsonb,
    ip inet,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.account_balances (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    account_id text NOT NULL,
    balance_micros bigint NOT NULL,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.account_members (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('mem'::text) NOT NULL,
    account_id text NOT NULL,
    user_id text NOT NULL,
    role text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT account_members_role_check CHECK ((role = ANY (ARRAY['owner'::text, 'admin'::text, 'member'::text])))
);

CREATE TABLE public.accounts (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('acct'::text) NOT NULL,
    name text,
    business_name text,
    placeholder_business_name text NOT NULL,
    billing_email text,
    billing_invoice_email text,
    billing_phone text,
    billing_address_line_1 text,
    billing_address_line_2 text,
    billing_country_code text,
    billing_region text,
    billing_city text,
    billing_postal_code text,
    api_version date,
    status text NOT NULL,
    tos_version text,
    tos_accepted_at timestamp with time zone,
    tos_accepted_by_user_id text,
    privacy_version text,
    privacy_accepted_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    deleted_at timestamp with time zone,
    gateway_key_lifetime_days integer,
    gateway_key_lifetime_revision integer DEFAULT 0 NOT NULL,
    gateway_key_network_revision integer DEFAULT 0 NOT NULL,
    gateway_key_networks cidr[] DEFAULT '{}'::cidr[] NOT NULL,
    CONSTRAINT accounts_gateway_key_lifetime_days_check CHECK (((gateway_key_lifetime_days >= 1) AND (gateway_key_lifetime_days <= 365))),
    CONSTRAINT accounts_gateway_key_lifetime_revision_check CHECK ((gateway_key_lifetime_revision >= 0)),
    CONSTRAINT accounts_gateway_key_network_revision_check CHECK ((gateway_key_network_revision >= 0)),
    CONSTRAINT accounts_gateway_key_networks_check CHECK (((cardinality(gateway_key_networks) <= 32) AND (array_position(gateway_key_networks, NULL::cidr) IS NULL))),
    CONSTRAINT accounts_status_check CHECK ((status = ANY (ARRAY['active'::text, 'suspended'::text, 'closed'::text])))
);

CREATE TABLE public.api_keys (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('key'::text) NOT NULL,
    account_id text NOT NULL,
    created_by_user_id text NOT NULL,
    title text NOT NULL,
    description text,
    key_prefix text NOT NULL,
    key_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone,
    expires_at timestamp with time zone,
    revoked_at timestamp with time zone,
    budget_revision integer DEFAULT 0 NOT NULL,
    budget_limit_usd_nanos bigint,
    budget_period text DEFAULT 'monthly'::text NOT NULL
);

CREATE TABLE public.artcraft_oidc_flows (
    state_digest bytea NOT NULL,
    verifier text NOT NULL,
    nonce text NOT NULL,
    return_to text NOT NULL,
    initiating_session_id text,
    expires_at timestamp with time zone NOT NULL
);

CREATE TABLE public.asset_ingests (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('ingest'::text) NOT NULL,
    account_id text NOT NULL,
    file_id text,
    source text NOT NULL,
    source_url text,
    status text NOT NULL,
    reject_reason text,
    media_type text NOT NULL,
    mime text,
    bytes bigint,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    completed_at timestamp with time zone,
    CONSTRAINT asset_ingests_media_type_check CHECK ((media_type = ANY (ARRAY['image'::text, 'video'::text, 'audio'::text, 'mesh'::text, 'splat'::text, 'text'::text]))),
    CONSTRAINT asset_ingests_source_check CHECK ((source = ANY (ARRAY['upload'::text, 'url'::text]))),
    CONSTRAINT asset_ingests_status_check CHECK ((status = ANY (ARRAY['pending'::text, 'fetching'::text, 'stored'::text, 'rejected'::text, 'failed'::text])))
);

CREATE TABLE public.auto_refill_rules (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('refill'::text) NOT NULL,
    account_id text NOT NULL,
    payment_method_id text,
    is_enabled boolean NOT NULL,
    threshold_micros bigint NOT NULL,
    refill_amount_micros bigint NOT NULL,
    daily_max_micros bigint NOT NULL,
    consecutive_failures integer NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_triggered_at timestamp with time zone,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.billing_events (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('bevt'::text) NOT NULL,
    account_id text NOT NULL,
    actor_user_id text,
    impersonation_session_id text,
    job_id text,
    ledger_entry_id text,
    payment_method_id text,
    event text NOT NULL,
    actor_type text NOT NULL,
    data jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT billing_events_actor_type_check CHECK ((actor_type = ANY (ARRAY['user'::text, 'system'::text, 'stripe'::text, 'support'::text])))
);

CREATE TABLE public.content_labels (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('cl'::text) NOT NULL,
    job_id text NOT NULL,
    media_type text NOT NULL,
    content_category text,
    programming_language text,
    natural_language text,
    confidence numeric NOT NULL,
    classifier_model text NOT NULL,
    is_opted_out boolean NOT NULL,
    classified_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.email_changes (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('emailchg'::text) NOT NULL,
    user_id text NOT NULL,
    old_email text NOT NULL,
    old_email_clean text NOT NULL,
    old_email_original text NOT NULL,
    new_email text NOT NULL,
    new_email_clean text NOT NULL,
    new_email_original text NOT NULL,
    change_source text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT email_changes_change_source_check CHECK ((change_source = ANY (ARRAY['user'::text, 'system'::text])))
);

CREATE TABLE public.email_sends (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('mail'::text) NOT NULL,
    user_id text,
    to_email text NOT NULL,
    template text NOT NULL,
    status text NOT NULL,
    provider_message_id text,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT email_sends_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'sent'::text, 'delivered'::text, 'bounced'::text, 'complained'::text, 'failed'::text]))),
    CONSTRAINT email_sends_template_check CHECK ((template = ANY (ARRAY['invite'::text, 'password_reset'::text, 'email_verify'::text, 'autorefill_failed'::text, 'account_suspended'::text])))
);

CREATE TABLE public.email_verifications (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('emailver'::text) NOT NULL,
    user_id text NOT NULL,
    email text NOT NULL,
    token_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    validated_at timestamp with time zone
);

CREATE TABLE public.end_users (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('enduser'::text) NOT NULL,
    account_id text NOT NULL,
    external_id text NOT NULL,
    first_seen_at timestamp with time zone NOT NULL,
    last_seen_at timestamp with time zone NOT NULL,
    metadata jsonb
);

CREATE TABLE public.files (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('file'::text) NOT NULL,
    account_id text NOT NULL,
    purpose text NOT NULL,
    origin text NOT NULL,
    origin_url text,
    bucket_folder text NOT NULL,
    bucket_hash text NOT NULL,
    bucket_prefix text,
    bucket_suffix text,
    bucket_version integer,
    bucket_extension text,
    mime text NOT NULL,
    bytes bigint NOT NULL,
    checksum_sha256 text NOT NULL,
    storage_class text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT files_bucket_folder_check CHECK ((bucket_folder = ANY (ARRAY['generations'::text, 'uploads'::text, 'samples'::text, 'avatars'::text, 'invoices'::text]))),
    CONSTRAINT files_origin_check CHECK ((origin = ANY (ARRAY['upload'::text, 'mirrored_url'::text, 'generated'::text]))),
    CONSTRAINT files_purpose_check CHECK ((purpose = ANY (ARRAY['input'::text, 'output'::text]))),
    CONSTRAINT files_storage_class_check CHECK ((storage_class = ANY (ARRAY['hot'::text, 'cold'::text])))
);

CREATE TABLE public.gateway_adapter_billing_observations (
    request_id text NOT NULL,
    binding_digest text NOT NULL,
    connector_handle text NOT NULL,
    observation_digest text NOT NULL,
    evidence jsonb NOT NULL,
    recorded_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_adapter_billing_observations_binding_digest_check CHECK ((binding_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_adapter_billing_observations_evidence_check CHECK ((jsonb_typeof(evidence) = 'object'::text)),
    CONSTRAINT gateway_adapter_billing_observations_observation_digest_check CHECK ((observation_digest ~ '^[a-f0-9]{64}$'::text))
);

CREATE TABLE public.gateway_admission_control (
    singleton boolean DEFAULT true NOT NULL,
    paused boolean DEFAULT false NOT NULL,
    CONSTRAINT gateway_admission_control_singleton_check CHECK (singleton)
);

CREATE TABLE public.gateway_archives (
    id text DEFAULT public.mint_entity_id('arc'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text,
    export_id text NOT NULL,
    requested_by text NOT NULL,
    after_seq bigint NOT NULL,
    through_seq bigint NOT NULL,
    state text DEFAULT 'queued'::text NOT NULL,
    generation integer DEFAULT 0 NOT NULL,
    tries integer DEFAULT 0 NOT NULL,
    lease_until timestamp with time zone,
    storage_generation integer,
    schema_version integer DEFAULT 1 NOT NULL,
    event_count integer,
    first_event_id text,
    last_event_id text,
    has_more boolean,
    content_sha256 text,
    object_sha256 text,
    error_code text,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    stored_at timestamp with time zone,
    restored_until timestamp with time zone,
    storage_target text DEFAULT 'files'::text NOT NULL,
    retrieve_cold boolean DEFAULT false NOT NULL,
    retrieval_attempted_at timestamp with time zone,
    restore_check_at timestamp with time zone,
    automatic boolean DEFAULT false NOT NULL,
    automatic_retry_at timestamp with time zone,
    retired_at timestamp with time zone,
    retirement_check_at timestamp with time zone,
    retirement_error_code text,
    retrieval_submissions smallint DEFAULT 0 NOT NULL,
    retrieval_confirmed boolean DEFAULT false NOT NULL,
    CONSTRAINT gateway_archives_after_seq_check CHECK ((after_seq >= 0)),
    CONSTRAINT gateway_archives_automatic_coverage_check CHECK (((NOT automatic) OR ((client_ref IS NULL) AND ((stored_at IS NULL) OR ((NOT has_more) AND (event_count = (through_seq - after_seq))))))),
    CONSTRAINT gateway_archives_automatic_retry_check CHECK (((automatic_retry_at IS NULL) OR (automatic AND (state = 'archive_failed'::text)))),
    CONSTRAINT gateway_archives_check CHECK ((through_seq >= after_seq)),
    CONSTRAINT gateway_archives_check1 CHECK (((state = ANY (ARRAY['sealing'::text, 'restoring'::text])) = (lease_until IS NOT NULL))),
    CONSTRAINT gateway_archives_check2 CHECK (((state = ANY (ARRAY['stored'::text, 'restore_queued'::text, 'restoring'::text, 'available'::text, 'restore_failed'::text])) = (stored_at IS NOT NULL))),
    CONSTRAINT gateway_archives_check3 CHECK (((state = 'available'::text) = (restored_until IS NOT NULL))),
    CONSTRAINT gateway_archives_check4 CHECK (((stored_at IS NOT NULL) = ((storage_generation IS NOT NULL) AND (event_count IS NOT NULL) AND (first_event_id IS NOT NULL) AND (last_event_id IS NOT NULL) AND (has_more IS NOT NULL) AND (content_sha256 IS NOT NULL) AND (object_sha256 IS NOT NULL)))),
    CONSTRAINT gateway_archives_check5 CHECK ((((retrieval_submissions = 0) AND (NOT retrieval_confirmed)) OR (retrieval_attempted_at IS NOT NULL))),
    CONSTRAINT gateway_archives_content_sha256_check CHECK ((length(content_sha256) = 64)),
    CONSTRAINT gateway_archives_event_count_check CHECK (((event_count >= 1) AND (event_count <= 1000))),
    CONSTRAINT gateway_archives_generation_check CHECK ((generation >= 0)),
    CONSTRAINT gateway_archives_object_sha256_check CHECK ((length(object_sha256) = 64)),
    CONSTRAINT gateway_archives_restore_check_at_check CHECK (((restore_check_at IS NULL) OR ((state = 'restore_queued'::text) AND (retrieval_attempted_at IS NOT NULL)))),
    CONSTRAINT gateway_archives_retirement_check CHECK (((retired_at IS NULL) OR (automatic AND (stored_at IS NOT NULL) AND (retirement_check_at IS NULL) AND (retirement_error_code IS NULL)))),
    CONSTRAINT gateway_archives_retrieval_submissions_check CHECK (((retrieval_submissions >= 0) AND (retrieval_submissions <= 3))),
    CONSTRAINT gateway_archives_schema_version_check CHECK ((schema_version > 0)),
    CONSTRAINT gateway_archives_state_check CHECK ((state = ANY (ARRAY['queued'::text, 'sealing'::text, 'stored'::text, 'restore_queued'::text, 'restoring'::text, 'available'::text, 'archive_failed'::text, 'restore_failed'::text]))),
    CONSTRAINT gateway_archives_storage_target_check CHECK (((storage_target = 'files'::text) OR (storage_target ~ '^s3_[a-f0-9]{64}$'::text))),
    CONSTRAINT gateway_archives_tries_check CHECK (((tries >= 0) AND (tries <= 3)))
);

CREATE TABLE public.gateway_artifact_namespace (
    singleton boolean DEFAULT true NOT NULL,
    legacy_storage_prefix uuid,
    id text DEFAULT public.mint_entity_id('ans'::text) NOT NULL,
    CONSTRAINT gateway_artifact_namespace_id_format CHECK ((id ~ '^ans_[0-7][0-9a-hjkmnp-tv-z]{25}$'::text)),
    CONSTRAINT gateway_artifact_namespace_singleton_check CHECK (singleton)
);

CREATE TABLE public.gateway_artifact_objects (
    object_key text NOT NULL,
    request_id text NOT NULL,
    target text NOT NULL,
    cleanup_at timestamp with time zone DEFAULT (statement_timestamp() + '00:05:00'::interval),
    deleting boolean DEFAULT false NOT NULL,
    CONSTRAINT gateway_artifact_objects_check CHECK (((NOT deleting) OR (cleanup_at IS NOT NULL))),
    CONSTRAINT gateway_artifact_objects_object_key_check CHECK ((object_key ~ '^[0-9a-f]{32}$'::text)),
    CONSTRAINT gateway_artifact_objects_target_check CHECK ((target ~ '^(s3|sc)_[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_artifacts (
    request_id text NOT NULL,
    slot smallint NOT NULL,
    content_type text NOT NULL,
    byte_length integer NOT NULL,
    sha256 text NOT NULL,
    payload bytea,
    expires_at timestamp with time zone NOT NULL,
    object_key text,
    archive_sha256 text,
    bucket_key text,
    image_width integer,
    image_height integer,
    CONSTRAINT gateway_artifacts_archive_sha256_check CHECK ((archive_sha256 ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_artifacts_check CHECK ((octet_length(payload) = (byte_length + 28))),
    CONSTRAINT gateway_artifacts_image_dimensions CHECK ((((image_width IS NULL) AND (image_height IS NULL)) OR ((image_width IS NOT NULL) AND (image_height IS NOT NULL) AND (image_width > 0) AND (image_height > 0)))),
    CONSTRAINT gateway_artifacts_object_key_check CHECK (((object_key IS NULL) OR (object_key ~ '^[a-f0-9]{32}$'::text))),
    CONSTRAINT gateway_artifacts_sha256_check CHECK ((sha256 ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_artifacts_slot_check CHECK (((slot >= 0) AND (slot <= 7))),
    CONSTRAINT gateway_artifacts_storage_check CHECK ((num_nonnulls(payload, object_key, bucket_key, archive_sha256) = 1))
);

CREATE TABLE public.gateway_assets (
    id text DEFAULT public.mint_entity_id('asset'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text,
    content_type text NOT NULL,
    byte_length integer NOT NULL,
    sha256 text NOT NULL,
    payload bytea,
    expires_at timestamp with time zone NOT NULL,
    image_width integer,
    image_height integer,
    retired_at timestamp with time zone,
    retained_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT statement_timestamp(),
    managed_key text,
    CONSTRAINT gateway_assets_byte_length_check CHECK (((byte_length >= 1) AND (byte_length <= 16777216))),
    CONSTRAINT gateway_assets_check CHECK ((octet_length(payload) = (byte_length + 28))),
    CONSTRAINT gateway_assets_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_assets_content_type_check CHECK (((length(content_type) >= 1) AND (length(content_type) <= 64))),
    CONSTRAINT gateway_assets_image_dimensions CHECK ((((image_width IS NULL) AND (image_height IS NULL)) OR ((image_width IS NOT NULL) AND (image_height IS NOT NULL) AND (image_width > 0) AND (image_height > 0)))),
    CONSTRAINT gateway_assets_sha256_check CHECK ((sha256 ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_assets_storage_check CHECK ((num_nonnulls(payload, managed_key) = 1))
);

CREATE TABLE public.gateway_budget_alerts (
    id text DEFAULT public.mint_entity_id('bal'::text) NOT NULL COLLATE pg_catalog."C",
    account_id text NOT NULL,
    project_id text,
    scope text NOT NULL,
    subject_ref text COLLATE pg_catalog."C",
    period text NOT NULL,
    resets_at timestamp with time zone,
    threshold_percent smallint NOT NULL,
    reserved_usd_nanos bigint NOT NULL,
    limit_usd_nanos bigint NOT NULL,
    recorded_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    budget_revision integer,
    credential_client_ref text COLLATE pg_catalog."C",
    CONSTRAINT gateway_budget_alerts_check1 CHECK (((resets_at IS NULL) = (period = 'lifetime'::text))),
    CONSTRAINT gateway_budget_alerts_check2 CHECK (((reserved_usd_nanos >= 1) AND (reserved_usd_nanos <= limit_usd_nanos))),
    CONSTRAINT gateway_budget_alerts_check3 CHECK ((((reserved_usd_nanos)::numeric * (100)::numeric) >= ((limit_usd_nanos)::numeric * (threshold_percent)::numeric))),
    CONSTRAINT gateway_budget_alerts_limit_usd_nanos_check CHECK (((limit_usd_nanos >= 1) AND (limit_usd_nanos <= '1000000000000000'::bigint))),
    CONSTRAINT gateway_budget_alerts_period_check CHECK ((period = ANY (ARRAY['daily'::text, 'weekly'::text, 'monthly'::text, 'lifetime'::text]))),
    CONSTRAINT gateway_budget_alerts_threshold_percent_check CHECK ((threshold_percent = ANY (ARRAY[80, 100])))
);

CREATE TABLE public.gateway_catalog_rate_conflicts (
    scope_digest text NOT NULL,
    request_id text NOT NULL,
    evidence_revision integer NOT NULL,
    observed_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_catalog_rate_conflicts_evidence_revision_check CHECK ((evidence_revision > 0)),
    CONSTRAINT gateway_catalog_rate_conflicts_scope_digest_check CHECK ((scope_digest ~ '^[a-f0-9]{64}$'::text))
);

CREATE TABLE public.gateway_catalog_rate_verifications (
    scope_digest text NOT NULL,
    revision integer NOT NULL,
    request_id text NOT NULL,
    evidence_revision integer NOT NULL,
    reviewer_id text NOT NULL,
    evidence_ref text NOT NULL,
    note text NOT NULL,
    verified_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    valid_until timestamp with time zone NOT NULL,
    CONSTRAINT gateway_catalog_rate_verifications_check CHECK ((valid_until > verified_at)),
    CONSTRAINT gateway_catalog_rate_verifications_evidence_ref_check CHECK ((evidence_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_catalog_rate_verifications_evidence_revision_check CHECK ((evidence_revision >= 0)),
    CONSTRAINT gateway_catalog_rate_verifications_note_check CHECK (((char_length(note) >= 1) AND (char_length(note) <= 500))),
    CONSTRAINT gateway_catalog_rate_verifications_revision_check CHECK ((revision > 0)),
    CONSTRAINT gateway_catalog_rate_verifications_scope_digest_check CHECK ((scope_digest ~ '^[a-f0-9]{64}$'::text))
);

CREATE TABLE public.gateway_catalog_releases (
    channel text NOT NULL,
    sequence integer NOT NULL,
    previous_sequence integer,
    observed_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    snapshot jsonb NOT NULL,
    changes jsonb,
    CONSTRAINT gateway_catalog_releases_channel_check CHECK ((channel ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_catalog_releases_check CHECK ((previous_sequence < sequence)),
    CONSTRAINT gateway_catalog_releases_check1 CHECK (((changes IS NULL) OR ((jsonb_typeof(changes) = 'object'::text) AND (previous_sequence IS NOT NULL)))),
    CONSTRAINT gateway_catalog_releases_sequence_check CHECK ((sequence > 0)),
    CONSTRAINT gateway_catalog_releases_snapshot_check CHECK ((jsonb_typeof(snapshot) = 'object'::text))
);

CREATE TABLE public.gateway_catalog_watches (
    account_id text NOT NULL,
    project_id text NOT NULL,
    user_id text NOT NULL,
    channel text NOT NULL,
    revision integer DEFAULT 1 NOT NULL,
    added_models boolean NOT NULL,
    alias_promotions boolean NOT NULL,
    read_through integer,
    updated_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_catalog_watches_channel_check CHECK ((channel ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_catalog_watches_revision_check CHECK ((revision > 0))
);

CREATE TABLE public.gateway_chat_deltas (
    request_id text NOT NULL,
    ordinal smallint NOT NULL,
    payload bytea NOT NULL,
    stored_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_chat_deltas_ordinal_check CHECK (((ordinal >= 1) AND (ordinal <= 512)))
);

CREATE TABLE public.gateway_chat_preset_versions (
    account_id text NOT NULL,
    project_id text NOT NULL,
    slug text NOT NULL,
    revision bigint NOT NULL,
    model text NOT NULL,
    system_message text,
    temperature double precision,
    top_p double precision,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    created_by text NOT NULL,
    routed_model text,
    fallback_models text[] DEFAULT '{}'::text[] NOT NULL,
    provider_routing jsonb,
    CONSTRAINT gateway_chat_preset_version_model_check CHECK ((((routed_model IS NULL) AND (model ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text) AND (cardinality(fallback_models) = 0) AND (provider_routing IS NULL)) OR ((routed_model IS NOT NULL) AND (model = ''::text) AND (routed_model ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text) AND ((cardinality(fallback_models) > 0) OR (provider_routing IS NOT NULL))))),
    CONSTRAINT gateway_chat_preset_versions_check CHECK (((cardinality(fallback_models) <= 3) AND (array_position(fallback_models, NULL::text) IS NULL) AND (NOT (COALESCE(routed_model, model) = ANY (fallback_models))))),
    CONSTRAINT gateway_chat_preset_versions_provider_routing_check CHECK (((jsonb_typeof(provider_routing) = 'object'::text) AND ((provider_routing - ARRAY['only'::text, 'ignore'::text, 'order'::text, 'sort'::text, 'quantizations'::text, 'max_price'::text]) = '{}'::jsonb))),
    CONSTRAINT gateway_chat_preset_versions_revision_check CHECK ((revision > 0)),
    CONSTRAINT gateway_chat_preset_versions_slug_check CHECK (((length(slug) <= 48) AND (slug ~ '^[a-z0-9]+(-[a-z0-9]+)*$'::text))),
    CONSTRAINT gateway_chat_preset_versions_system_message_check CHECK (((octet_length(system_message) >= 1) AND (octet_length(system_message) <= 4096))),
    CONSTRAINT gateway_chat_preset_versions_temperature_check CHECK (((temperature >= (0)::double precision) AND (temperature <= (2)::double precision))),
    CONSTRAINT gateway_chat_preset_versions_top_p_check CHECK (((top_p >= (0)::double precision) AND (top_p <= (1)::double precision)))
);

CREATE TABLE public.gateway_chat_response_cache (
    account_id text NOT NULL,
    project_id text NOT NULL,
    credential_id text NOT NULL,
    bucket smallint NOT NULL,
    actor_id text NOT NULL,
    client_ref text,
    app_ref text,
    fingerprint text NOT NULL,
    nonce text NOT NULL,
    admission_digest text NOT NULL,
    catalog_revision text NOT NULL,
    organization_revision integer NOT NULL,
    project_revision integer NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT gateway_chat_response_cache_admission_digest_check CHECK ((admission_digest ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_chat_response_cache_bucket_check CHECK (((bucket >= 0) AND (bucket <= 255))),
    CONSTRAINT gateway_chat_response_cache_fingerprint_check CHECK ((fingerprint ~ '^[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_chat_session_routes (
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text,
    credential_id text NOT NULL,
    session_digest text NOT NULL,
    offer_id text NOT NULL,
    provider text NOT NULL,
    binding_digest text NOT NULL,
    upstream_model text NOT NULL,
    succeeded_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    successful_request_id text,
    CONSTRAINT gateway_chat_session_routes_session_digest_check CHECK ((session_digest ~ '^[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_checkout_events (
    processor text NOT NULL,
    merchant text NOT NULL,
    event_id text NOT NULL,
    order_id text NOT NULL,
    payment_id text,
    retry_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    processed_at timestamp with time zone
);

CREATE TABLE public.gateway_checkout_test_funding (
    singleton boolean NOT NULL,
    CONSTRAINT gateway_checkout_test_funding_singleton_check CHECK (singleton)
);

CREATE TABLE public.gateway_checkout_topups (
    id text DEFAULT public.mint_entity_id('topup'::text) NOT NULL,
    account_id text NOT NULL,
    intent_key text NOT NULL,
    processor text NOT NULL,
    merchant text NOT NULL,
    amount_cents bigint NOT NULL,
    order_id text,
    checkout_url text,
    payment_id text,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    credited_at timestamp with time zone,
    refund_status text,
    refund_id text,
    refund_requested_at timestamp with time zone,
    refund_retry_at timestamp with time zone,
    link_return_url text,
    link_lease_until timestamp with time zone,
    CONSTRAINT gateway_checkout_link_lease_has_return_url CHECK (((link_lease_until IS NULL) OR (link_return_url IS NOT NULL))),
    CONSTRAINT gateway_checkout_topups_amount_cents_check CHECK (((amount_cents >= 1) AND (amount_cents <= 50000))),
    CONSTRAINT gateway_checkout_topups_check CHECK (((credited_at IS NULL) = (payment_id IS NULL))),
    CONSTRAINT gateway_checkout_topups_check1 CHECK (((order_id IS NULL) = (checkout_url IS NULL))),
    CONSTRAINT gateway_checkout_topups_processor_check CHECK ((processor ~ '^[a-z][a-z0-9_]{0,63}$'::text)),
    CONSTRAINT gateway_checkout_topups_refund_status_check CHECK ((refund_status = ANY (ARRAY['pending'::text, 'failed'::text, 'refunded'::text])))
);

CREATE TABLE public.gateway_classification_labels (
    request_id text NOT NULL COLLATE pg_catalog."C",
    labels jsonb NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT gateway_classification_labels_labels_check CHECK ((jsonb_typeof(labels) = 'object'::text))
);

CREATE TABLE public.gateway_classifications (
    account_id text NOT NULL,
    project_id text NOT NULL,
    parent_id text NOT NULL,
    request_id text NOT NULL COLLATE pg_catalog."C",
    slug text NOT NULL COLLATE pg_catalog."C",
    revision integer NOT NULL,
    approving_user_id text NOT NULL,
    approving_session_id text NOT NULL,
    approving_session_version integer NOT NULL,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_classifications_check CHECK ((parent_id <> request_id))
);

CREATE TABLE public.gateway_classifier_versions (
    account_id text NOT NULL,
    project_id text NOT NULL,
    slug text NOT NULL COLLATE pg_catalog."C",
    revision integer NOT NULL,
    enabled boolean NOT NULL,
    model text NOT NULL,
    max_cost_usd_nanos bigint NOT NULL,
    taxonomy jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_classifier_versions_max_cost_usd_nanos_check CHECK (((max_cost_usd_nanos >= 0) AND (max_cost_usd_nanos <= '1000000000000'::bigint))),
    CONSTRAINT gateway_classifier_versions_model_check CHECK (((length(model) >= 1) AND (length(model) <= 64))),
    CONSTRAINT gateway_classifier_versions_revision_check CHECK ((revision > 0)),
    CONSTRAINT gateway_classifier_versions_slug_check CHECK ((slug ~ '^[a-z][a-z0-9_-]{0,39}$'::text)),
    CONSTRAINT gateway_classifier_versions_taxonomy_check CHECK ((jsonb_typeof(taxonomy) = 'object'::text))
);

CREATE TABLE public.gateway_client_budgets (
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text NOT NULL COLLATE pg_catalog."C",
    revision integer NOT NULL,
    limit_usd_nanos bigint,
    daily_limit_usd_nanos bigint,
    weekly_limit_usd_nanos bigint,
    lifetime_limit_usd_nanos bigint,
    CONSTRAINT gateway_client_budgets_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_client_budgets_limit_usd_nanos_check CHECK (((limit_usd_nanos >= 0) AND (limit_usd_nanos <= '1000000000000000'::bigint))),
    CONSTRAINT gateway_client_budgets_revision_check CHECK ((revision > 0))
);

CREATE TABLE public.gateway_connector_completions (
    request_id text NOT NULL,
    received_at timestamp with time zone DEFAULT clock_timestamp(),
    next_lookup_at timestamp with time zone,
    recovered_from timestamp with time zone,
    reconciled_at timestamp with time zone,
    CONSTRAINT gateway_connector_completions_check CHECK (((recovered_from IS NULL) = (reconciled_at IS NULL))),
    CONSTRAINT gateway_connector_recovery_chronology CHECK ((reconciled_at >= recovered_from))
);

CREATE TABLE public.gateway_content_history (
    request_id text NOT NULL,
    target text NOT NULL,
    input bytea,
    archive_at timestamp with time zone,
    expires_at timestamp with time zone,
    digest text,
    retry_at timestamp with time zone,
    purged_at timestamp with time zone,
    purge_requested_at timestamp with time zone,
    archive_uploads smallint DEFAULT 0 NOT NULL,
    fenced_purge_at timestamp with time zone,
    CONSTRAINT gateway_chat_history_check CHECK (((archive_at IS NULL) = (expires_at IS NULL))),
    CONSTRAINT gateway_chat_history_check1 CHECK ((archive_at < expires_at)),
    CONSTRAINT gateway_chat_history_check2 CHECK (((digest IS NULL) OR (input IS NULL))),
    CONSTRAINT gateway_chat_history_digest_check CHECK ((digest ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_content_history_target_check CHECK ((target ~ '^(s3_)?[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_content_restores (
    request_id text NOT NULL,
    slot smallint NOT NULL,
    checksum text NOT NULL,
    byte_limit integer NOT NULL,
    requested_at timestamp with time zone DEFAULT statement_timestamp() NOT NULL,
    check_at timestamp with time zone DEFAULT statement_timestamp() NOT NULL,
    attempted boolean DEFAULT false NOT NULL,
    state text DEFAULT 'pending'::text NOT NULL,
    retrieval_submissions smallint DEFAULT 0 NOT NULL,
    retrieval_confirmed boolean DEFAULT false NOT NULL,
    CONSTRAINT gateway_content_restores_byte_limit_check CHECK (((byte_limit >= 1) AND (byte_limit <= 8388636))),
    CONSTRAINT gateway_content_restores_check CHECK ((((retrieval_submissions = 0) AND (NOT retrieval_confirmed)) OR attempted)),
    CONSTRAINT gateway_content_restores_checksum_check CHECK ((checksum ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_content_restores_retrieval_submissions_check CHECK (((retrieval_submissions >= 0) AND (retrieval_submissions <= 3))),
    CONSTRAINT gateway_content_restores_slot_check CHECK (((slot >= '-1'::integer) AND (slot <= 7))),
    CONSTRAINT gateway_content_restores_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'ready'::text, 'failed'::text])))
);

CREATE TABLE public.gateway_cost_reconciliation (
    request_id text NOT NULL,
    request_sid bigint NOT NULL,
    next_check_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    lease_version bigint DEFAULT 0 NOT NULL,
    state text DEFAULT 'pending'::text NOT NULL,
    revision integer DEFAULT 0 NOT NULL,
    checked_at timestamp with time zone,
    alert_sequence bigint,
    supplier_receipt text,
    receipt_binding_digest text,
    receipt_connector_handle text,
    amount_usd_nanos bigint,
    evidence_digest text,
    evidence jsonb,
    review_status text DEFAULT 'open'::text NOT NULL,
    review_version integer DEFAULT 0 NOT NULL,
    CONSTRAINT gateway_cost_reconciliation_amount_usd_nanos_check CHECK ((amount_usd_nanos >= 0)),
    CONSTRAINT gateway_cost_reconciliation_check CHECK ((num_nonnulls(supplier_receipt, receipt_binding_digest, receipt_connector_handle) = ANY (ARRAY[0, 3]))),
    CONSTRAINT gateway_cost_reconciliation_evidence_check CHECK ((jsonb_typeof(evidence) = 'object'::text)),
    CONSTRAINT gateway_cost_reconciliation_evidence_digest_check CHECK ((evidence_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_cost_reconciliation_receipt_binding_digest_check CHECK ((receipt_binding_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_cost_reconciliation_review_status_check CHECK ((review_status = ANY (ARRAY['open'::text, 'acknowledged'::text, 'price_review'::text, 'closed'::text]))),
    CONSTRAINT gateway_cost_reconciliation_review_version_check CHECK ((review_version >= 0)),
    CONSTRAINT gateway_cost_reconciliation_revision_check CHECK ((revision >= 0)),
    CONSTRAINT gateway_cost_reconciliation_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'matched'::text, 'variance'::text, 'missing_charge'::text, 'missing_handle'::text, 'native_charge_only'::text, 'metered_only'::text, 'aggregate_only'::text, 'source_unavailable'::text, 'source_error'::text, 'ambiguous_charge'::text, 'conflicting_charge'::text]))),
    CONSTRAINT gateway_cost_reconciliation_supplier_receipt_check CHECK ((supplier_receipt ~ '^[A-Za-z0-9_:.-]{1,128}$'::text))
);

CREATE TABLE public.gateway_cost_reconciliation_backfill (
    singleton boolean DEFAULT true NOT NULL,
    after_sid bigint DEFAULT 0 NOT NULL,
    through_sid bigint NOT NULL,
    worker_seen_at timestamp with time zone,
    fal_checked_at timestamp with time zone,
    fal_healthy boolean,
    fal_retry_at timestamp with time zone,
    CONSTRAINT gateway_cost_reconciliation_backfill_check CHECK (((after_sid >= 0) AND (after_sid <= through_sid))),
    CONSTRAINT gateway_cost_reconciliation_backfill_singleton_check CHECK (singleton)
);

CREATE TABLE public.gateway_cost_reconciliation_history (
    request_id text NOT NULL,
    revision integer NOT NULL,
    state text NOT NULL,
    amount_usd_nanos bigint,
    evidence_digest text,
    evidence jsonb,
    recorded_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_cost_reconciliation_history_amount_usd_nanos_check CHECK ((amount_usd_nanos >= 0)),
    CONSTRAINT gateway_cost_reconciliation_history_evidence_check CHECK ((jsonb_typeof(evidence) = 'object'::text)),
    CONSTRAINT gateway_cost_reconciliation_history_evidence_digest_check CHECK ((evidence_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_cost_reconciliation_history_revision_check CHECK ((revision > 0))
);

CREATE TABLE public.gateway_cost_reconciliation_reviews (
    request_id text NOT NULL,
    review_version integer NOT NULL,
    evidence_revision integer NOT NULL,
    actor_id text NOT NULL,
    decision text NOT NULL,
    note text NOT NULL,
    recorded_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_cost_reconciliation_reviews_decision_check CHECK ((decision = ANY (ARRAY['open'::text, 'acknowledged'::text, 'price_review'::text, 'closed'::text]))),
    CONSTRAINT gateway_cost_reconciliation_reviews_evidence_revision_check CHECK ((evidence_revision > 0)),
    CONSTRAINT gateway_cost_reconciliation_reviews_note_check CHECK (((char_length(note) >= 1) AND (char_length(note) <= 500))),
    CONSTRAINT gateway_cost_reconciliation_reviews_review_version_check CHECK ((review_version > 0))
);

CREATE TABLE public.gateway_craft_wallet_jobs (
    request_id text NOT NULL,
    local_user_id text NOT NULL,
    linked_subject text NOT NULL,
    amount_usd_units numeric NOT NULL,
    original_dispatch_after timestamp with time zone NOT NULL,
    state text DEFAULT 'pending'::text NOT NULL,
    updated_at timestamp with time zone DEFAULT statement_timestamp() NOT NULL,
    retry_after timestamp with time zone DEFAULT statement_timestamp() NOT NULL,
    lease bigint DEFAULT 0 NOT NULL,
    CONSTRAINT gateway_craft_wallet_jobs_amount_usd_nanos_check CHECK ((amount_usd_units > (0)::numeric)),
    CONSTRAINT gateway_craft_wallet_jobs_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'held'::text, 'captured'::text, 'released'::text, 'declined'::text]))),
    CONSTRAINT gateway_craft_wallet_whole_usd_units CHECK (((scale(amount_usd_units) = 0) AND (amount_usd_units < '100000000000000000000000000000000000000'::numeric)))
);

CREATE TABLE public.gateway_credit_accounts (
    account_id text NOT NULL,
    posted_usd_nanos bigint DEFAULT 0 NOT NULL,
    reserved_usd_nanos bigint DEFAULT 0 NOT NULL,
    CONSTRAINT gateway_credit_accounts_check CHECK (((reserved_usd_nanos >= 0) AND (reserved_usd_nanos <= posted_usd_nanos))),
    CONSTRAINT gateway_credit_accounts_posted_usd_nanos_check CHECK ((posted_usd_nanos >= 0))
);

CREATE TABLE public.gateway_credit_admission_control (
    singleton boolean NOT NULL,
    paused boolean NOT NULL,
    CONSTRAINT gateway_credit_admission_control_singleton_check CHECK (singleton)
);

CREATE TABLE public.gateway_credit_holds (
    request_id text NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    offer_id text NOT NULL,
    price_revision text NOT NULL,
    currency text NOT NULL,
    amount_usd_nanos bigint NOT NULL,
    status text DEFAULT 'held'::text NOT NULL,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    resolved_at timestamp with time zone,
    CONSTRAINT gateway_credit_holds_amount_usd_nanos_check CHECK ((amount_usd_nanos > 0)),
    CONSTRAINT gateway_credit_holds_check CHECK (((status = 'held'::text) = (resolved_at IS NULL))),
    CONSTRAINT gateway_credit_holds_currency_check CHECK ((currency = 'USD'::text)),
    CONSTRAINT gateway_credit_holds_status_check CHECK ((status = ANY (ARRAY['held'::text, 'captured'::text, 'released'::text])))
);

CREATE TABLE public.gateway_credit_postings (
    account_id text NOT NULL,
    source_ref text NOT NULL,
    request_id text,
    amount_usd_nanos bigint NOT NULL,
    posted_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_credit_posting_direction CHECK ((((request_id IS NULL) AND (amount_usd_nanos > 0)) OR ((request_id IS NOT NULL) AND (amount_usd_nanos < 0)) OR ((request_id IS NULL) AND (amount_usd_nanos < 0) AND (source_ref ~~ 'checkout-refund:%'::text))))
);

CREATE TABLE public.gateway_dispatch_controls (
    account_id text NOT NULL,
    revision integer NOT NULL,
    pause_all boolean NOT NULL,
    paused_providers text[] NOT NULL,
    CONSTRAINT gateway_dispatch_controls_revision_check CHECK ((revision > 0)),
    CONSTRAINT gateway_dispatch_provider_ids CHECK (((cardinality(paused_providers) <= 64) AND (array_position(paused_providers, NULL::text) IS NULL) AND ((cardinality(paused_providers) = 0) OR (array_to_string(paused_providers, ','::text) ~ '^[a-z][a-z0-9_-]{0,63}(,[a-z][a-z0-9_-]{0,63})*$'::text))))
);

CREATE TABLE public.gateway_dispatch_offer_holds (
    account_id text NOT NULL,
    project_id text,
    offer_id text NOT NULL,
    resume_at timestamp with time zone NOT NULL,
    CONSTRAINT gateway_dispatch_offer_holds_offer_id_check CHECK ((offer_id ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text))
);

CREATE TABLE public.gateway_evaluation_batch_bindings (
    batch_id text NOT NULL COLLATE pg_catalog."C",
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_key text NOT NULL,
    slug text NOT NULL,
    revision bigint NOT NULL
);

CREATE TABLE public.gateway_evaluation_suite_versions (
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_key text NOT NULL,
    slug text NOT NULL,
    revision bigint NOT NULL,
    case_count smallint NOT NULL,
    sealed_cases bytea NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    created_by text NOT NULL,
    CONSTRAINT gateway_evaluation_suite_versions_case_count_check CHECK (((case_count >= 1) AND (case_count <= 8))),
    CONSTRAINT gateway_evaluation_suite_versions_client_key_check CHECK (((client_key = ''::text) OR (client_key ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text))),
    CONSTRAINT gateway_evaluation_suite_versions_revision_check CHECK (((revision >= 1) AND (revision <= '9007199254740991'::bigint))),
    CONSTRAINT gateway_evaluation_suite_versions_sealed_cases_check CHECK (((octet_length(sealed_cases) >= 29) AND (octet_length(sealed_cases) <= 65664))),
    CONSTRAINT gateway_evaluation_suite_versions_slug_check CHECK (((length(slug) <= 48) AND (slug ~ '^[a-z0-9]+(-[a-z0-9]+)*$'::text)))
);

CREATE TABLE public.gateway_export_events (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('evt'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    request_id text NOT NULL,
    client_ref text,
    event_type text NOT NULL,
    observation_key text DEFAULT ''::text NOT NULL,
    occurred_at timestamp with time zone NOT NULL,
    data jsonb,
    published_seq bigint,
    archive_id text,
    CONSTRAINT gateway_export_events_archive_payload_check CHECK ((((data IS NULL) = (archive_id IS NOT NULL)) AND ((archive_id IS NULL) OR (published_seq IS NOT NULL)))),
    CONSTRAINT gateway_export_events_data_check CHECK ((jsonb_typeof(data) = 'object'::text)),
    CONSTRAINT gateway_export_events_published_seq_check CHECK ((published_seq > 0))
);

CREATE TABLE public.gateway_export_heads (
    account_id text NOT NULL,
    project_id text NOT NULL,
    watermark bigint NOT NULL,
    CONSTRAINT gateway_export_heads_watermark_check CHECK ((watermark > 0))
);

CREATE TABLE public.gateway_export_snapshots (
    id text DEFAULT public.mint_entity_id('exp'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    requested_by text NOT NULL,
    client_ref text,
    after_event_id text,
    after_seq bigint NOT NULL,
    through_seq bigint NOT NULL,
    pending_at_creation boolean NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone DEFAULT (now() + '24:00:00'::interval) NOT NULL,
    automatic_archive boolean DEFAULT false NOT NULL,
    creation_key_digest bytea,
    CONSTRAINT gateway_export_snapshots_after_seq_check CHECK ((after_seq >= 0)),
    CONSTRAINT gateway_export_snapshots_check CHECK ((through_seq >= after_seq)),
    CONSTRAINT gateway_export_snapshots_check1 CHECK ((expires_at > created_at)),
    CONSTRAINT gateway_export_snapshots_creation_key_digest_check CHECK ((octet_length(creation_key_digest) = 32))
);

CREATE TABLE public.gateway_fal_callbacks (
    request_id text NOT NULL,
    binding_digest text NOT NULL,
    upstream_handle text NOT NULL,
    body_sha256 text NOT NULL,
    received_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    recovered_from timestamp with time zone,
    CONSTRAINT gateway_fal_callbacks_body_sha256_check CHECK ((body_sha256 ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_fal_callbacks_check CHECK (((recovered_from IS NULL) OR (recovered_from <= received_at)))
);

CREATE TABLE public.gateway_inference_apps (
    principal_id text NOT NULL COLLATE pg_catalog."C",
    account_id text NOT NULL,
    project_id text NOT NULL,
    redirect_uri text NOT NULL,
    key_ttl_hours smallint NOT NULL,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_inference_apps_key_ttl_hours_check CHECK (((key_ttl_hours >= 1) AND (key_ttl_hours <= 720))),
    CONSTRAINT gateway_inference_apps_redirect_uri_check CHECK (((length(redirect_uri) >= 12) AND (length(redirect_uri) <= 1024)))
);

CREATE TABLE public.gateway_inference_authorizations (
    ticket_hash text NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    principal_id text NOT NULL COLLATE pg_catalog."C",
    user_id text NOT NULL,
    session_id text NOT NULL,
    session_version integer NOT NULL,
    challenge text NOT NULL,
    code_hash text,
    decided_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    expires_at timestamp with time zone DEFAULT (clock_timestamp() + '00:05:00'::interval) NOT NULL,
    consumed_at timestamp with time zone,
    CONSTRAINT gateway_inference_authorizations_challenge_check CHECK ((challenge ~ '^[A-Za-z0-9_-]{43}$'::text)),
    CONSTRAINT gateway_inference_authorizations_check CHECK (((consumed_at IS NULL) OR (code_hash IS NOT NULL))),
    CONSTRAINT gateway_inference_authorizations_code_hash_check CHECK ((code_hash ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_inference_authorizations_ticket_hash_check CHECK ((ticket_hash ~ '^[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_inference_batch_items (
    batch_id text NOT NULL,
    ordinal smallint NOT NULL,
    request_id text,
    error_code text,
    CONSTRAINT gateway_inference_batch_items_check CHECK (((request_id IS NULL) <> (error_code IS NULL))),
    CONSTRAINT gateway_inference_batch_items_ordinal_check CHECK (((ordinal >= 0) AND (ordinal <= 31)))
);

CREATE TABLE public.gateway_inference_batches (
    id text DEFAULT public.mint_entity_id('batch'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    actor_id text NOT NULL,
    client_ref text,
    key_digest text NOT NULL,
    intent_digest text NOT NULL,
    item_count smallint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    closed_at timestamp with time zone,
    driver_id text,
    driver_until timestamp with time zone,
    kind text DEFAULT 'connector'::text NOT NULL,
    custom_ids text[],
    CONSTRAINT gateway_inference_batch_kind_metadata CHECK ((((kind = 'connector'::text) AND (custom_ids IS NULL)) OR ((kind = 'chat'::text) AND (custom_ids IS NOT NULL) AND (cardinality(custom_ids) = item_count) AND (array_position(custom_ids, NULL::text) IS NULL)))),
    CONSTRAINT gateway_inference_batches_check CHECK (((driver_id IS NULL) = (driver_until IS NULL))),
    CONSTRAINT gateway_inference_batches_check1 CHECK (((closed_at IS NULL) OR (driver_id IS NULL))),
    CONSTRAINT gateway_inference_batches_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_inference_batches_intent_digest_check CHECK ((intent_digest ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_inference_batches_item_count_check CHECK (((item_count >= 1) AND (item_count <= 32))),
    CONSTRAINT gateway_inference_batches_key_digest_check CHECK ((key_digest ~ '^[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_managed_files (
    object_key text NOT NULL,
    target text NOT NULL,
    cleanup_at timestamp with time zone DEFAULT (statement_timestamp() + '00:05:00'::interval),
    deleting boolean DEFAULT false NOT NULL,
    CONSTRAINT gateway_managed_files_check CHECK (((NOT deleting) OR (cleanup_at IS NOT NULL))),
    CONSTRAINT gateway_managed_files_object_key_check CHECK ((object_key ~ '^[0-9a-f]{32}$'::text)),
    CONSTRAINT gateway_managed_files_target_check CHECK ((target ~ '^sc_[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_management_key_receipts (
    account_id text NOT NULL,
    project_id text NOT NULL,
    management_key_id text NOT NULL COLLATE pg_catalog."C",
    idempotency_digest text NOT NULL,
    intent_digest text NOT NULL,
    issued_key_id text NOT NULL,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_management_key_receipts_idempotency_digest_check CHECK ((idempotency_digest ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_management_key_receipts_intent_digest_check CHECK ((intent_digest ~ '^[0-9a-f]{64}$'::text))
);

CREATE TABLE public.gateway_management_keys (
    id text DEFAULT public.mint_entity_id('mkey'::text) NOT NULL COLLATE pg_catalog."C",
    account_id text NOT NULL,
    project_id text NOT NULL,
    name text NOT NULL,
    access text NOT NULL,
    client_ref text,
    allowed_scopes text[] NOT NULL,
    key_prefix text NOT NULL,
    key_hash text NOT NULL,
    created_by_user_id text NOT NULL,
    idempotency_digest text NOT NULL,
    intent_digest text NOT NULL,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    purpose text DEFAULT 'inference_credentials'::text NOT NULL,
    last_used_at timestamp with time zone,
    CONSTRAINT gateway_management_keys_access_check CHECK ((access = ANY (ARRAY['read_only'::text, 'read_write'::text]))),
    CONSTRAINT gateway_management_keys_check1 CHECK (((expires_at > created_at) AND (expires_at <= (created_at + '365 days'::interval)))),
    CONSTRAINT gateway_management_keys_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_management_keys_id_check CHECK ((id ~ '^mkey_[0-9a-hjkmnp-tv-z]{26}$'::text)),
    CONSTRAINT gateway_management_keys_idempotency_digest_check CHECK ((idempotency_digest ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_management_keys_intent_digest_check CHECK ((intent_digest ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_management_keys_key_hash_check CHECK ((key_hash ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_management_keys_key_prefix_check CHECK ((key_prefix ~ '^tc_mgmt_[0-9a-f]{8}$'::text)),
    CONSTRAINT gateway_management_keys_name_check CHECK (((length(name) >= 1) AND (length(name) <= 80))),
    CONSTRAINT gateway_management_keys_purpose_scope_check CHECK ((((purpose = 'inference_credentials'::text) AND (array_position(allowed_scopes, NULL::text) IS NULL) AND (allowed_scopes <@ ARRAY['requests:submit'::text, 'requests:read'::text, 'requests:cancel'::text, 'usage:read'::text]) AND (((access = 'read_only'::text) AND (cardinality(allowed_scopes) = 0)) OR ((access = 'read_write'::text) AND ((cardinality(allowed_scopes) >= 1) AND (cardinality(allowed_scopes) <= 4))))) OR ((purpose = 'chat_presets'::text) AND (client_ref IS NULL) AND (cardinality(allowed_scopes) = 0))))
);

CREATE TABLE public.gateway_mcp_grants (
    id text DEFAULT public.mint_entity_id('mcpgrant'::text) NOT NULL,
    user_id text NOT NULL,
    session_version integer NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text,
    oauth_client_id text NOT NULL,
    redirect_uri text NOT NULL,
    resource text NOT NULL,
    scopes text[] NOT NULL,
    code_challenge text NOT NULL,
    code_hash text,
    code_expires_at timestamp with time zone DEFAULT (now() + '00:05:00'::interval) NOT NULL,
    access_hash text,
    access_expires_at timestamp with time zone,
    refresh_hash text,
    expires_at timestamp with time zone DEFAULT (now() + '30 days'::interval) NOT NULL,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT gateway_mcp_grants_scopes_check CHECK ((scopes <@ ARRAY['requests:read'::text, 'requests:submit'::text, 'requests:cancel'::text, 'usage:read'::text]))
);

CREATE TABLE public.gateway_project_grants (
    account_id text NOT NULL,
    project_id text NOT NULL,
    membership_id text NOT NULL,
    role text NOT NULL,
    client_ref text,
    CONSTRAINT gateway_project_grants_check CHECK (((role = 'client_viewer'::text) = (client_ref IS NOT NULL))),
    CONSTRAINT gateway_project_grants_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_project_grants_role_check CHECK ((role = ANY (ARRAY['developer'::text, 'billing_viewer'::text, 'client_viewer'::text])))
);

CREATE TABLE public.gateway_project_keys (
    id text DEFAULT public.mint_entity_id('pkey'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    principal_id text NOT NULL,
    key_prefix text NOT NULL,
    key_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    workload_binding text,
    budget_revision integer DEFAULT 0 NOT NULL,
    budget_limit_usd_nanos bigint,
    budget_period text DEFAULT 'monthly'::text NOT NULL,
    CONSTRAINT gateway_project_keys_check CHECK ((expires_at > created_at)),
    CONSTRAINT gateway_project_keys_key_hash_check CHECK ((length(key_hash) = 64))
);

CREATE TABLE public.gateway_projects (
    id text DEFAULT public.mint_entity_id('proj'::text) NOT NULL,
    account_id text NOT NULL,
    name text NOT NULL,
    is_default boolean DEFAULT false NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    attached_principal_id text,
    CONSTRAINT gateway_projects_name_check CHECK (((length(name) >= 1) AND (length(name) <= 80)))
);

CREATE TABLE public.gateway_provider_attempts (
    account_id text NOT NULL,
    request_id text NOT NULL,
    attempt_number smallint NOT NULL,
    provider_handle text NOT NULL,
    submitted_at timestamp with time zone NOT NULL,
    complete_after timestamp with time zone NOT NULL,
    completed_at timestamp with time zone,
    reported_usd_nanos bigint,
    canceled_at timestamp with time zone,
    CONSTRAINT gateway_provider_attempts_attempt_number_check CHECK ((attempt_number > 0)),
    CONSTRAINT gateway_provider_attempts_check CHECK (((completed_at IS NULL) = (reported_usd_nanos IS NULL))),
    CONSTRAINT gateway_provider_attempts_check1 CHECK ((complete_after >= submitted_at)),
    CONSTRAINT gateway_provider_attempts_check2 CHECK (((completed_at IS NULL) OR (completed_at >= complete_after))),
    CONSTRAINT gateway_provider_attempts_reported_usd_nanos_check CHECK ((reported_usd_nanos >= 0)),
    CONSTRAINT gateway_provider_attempts_single_terminal_state CHECK (((canceled_at IS NULL) OR (completed_at IS NULL)))
);

CREATE TABLE public.gateway_provider_credentials (
    account_id text NOT NULL,
    project_id text,
    adapter text NOT NULL,
    version integer NOT NULL,
    binding_digest text NOT NULL,
    encrypted_key bytea,
    created_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    retired_at timestamp with time zone,
    revoked_at timestamp with time zone,
    scope_id text GENERATED ALWAYS AS (COALESCE(project_id, account_id)) STORED NOT NULL,
    inherits_organization boolean DEFAULT false NOT NULL,
    binding_slot text DEFAULT 'primary'::text NOT NULL,
    allowed_models text[],
    CONSTRAINT gateway_provider_credentials_adapter_check CHECK ((adapter = ANY (ARRAY['openrouter_chat'::text, 'kinovi_queue'::text, 'fal_queue'::text, 'openai_compatible_chat'::text, 'connector_queue'::text]))),
    CONSTRAINT gateway_provider_credentials_allowed_models_check CHECK (((allowed_models IS NULL) OR ((NOT inherits_organization) AND ((cardinality(allowed_models) >= 1) AND (cardinality(allowed_models) <= 64)) AND (array_ndims(allowed_models) = 1) AND (array_position(allowed_models, NULL::text) IS NULL)))),
    CONSTRAINT gateway_provider_credentials_binding_digest_check CHECK ((binding_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_provider_credentials_check CHECK (((revoked_at IS NULL) OR (encrypted_key IS NULL))),
    CONSTRAINT gateway_provider_credentials_check1 CHECK (((project_id IS NULL) OR (project_id <> account_id))),
    CONSTRAINT gateway_provider_credentials_check2 CHECK (((encrypted_key IS NOT NULL) OR (retired_at IS NOT NULL) OR (revoked_at IS NOT NULL) OR inherits_organization)),
    CONSTRAINT gateway_provider_credentials_check3 CHECK (((NOT inherits_organization) OR ((project_id IS NOT NULL) AND (encrypted_key IS NULL) AND (revoked_at IS NULL)))),
    CONSTRAINT gateway_provider_credentials_key_size_check CHECK (((octet_length(encrypted_key) >= 37) AND (octet_length(encrypted_key) <=
CASE
    WHEN (adapter = ANY (ARRAY['openrouter_chat'::text, 'openai_compatible_chat'::text, 'connector_queue'::text])) THEN 156
    ELSE 92
END))),
    CONSTRAINT gateway_provider_credentials_slot_check CHECK ((((adapter = ANY (ARRAY['openai_compatible_chat'::text, 'connector_queue'::text])) AND (binding_slot ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)) OR ((adapter <> ALL (ARRAY['openai_compatible_chat'::text, 'connector_queue'::text])) AND ((binding_slot = 'primary'::text) OR ((binding_slot = 'secondary'::text) AND (adapter = 'fal_queue'::text)))))),
    CONSTRAINT gateway_provider_credentials_version_check CHECK ((version > 0))
);

CREATE TABLE public.gateway_provider_dispatch_evidence (
    id text DEFAULT public.mint_entity_id('dsp'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    request_id text NOT NULL,
    client_ref text,
    provider text NOT NULL,
    offer_id text NOT NULL,
    model text NOT NULL,
    authorized_at timestamp with time zone NOT NULL
);

CREATE TABLE public.gateway_provider_runs (
    request_id text NOT NULL,
    binding_digest text NOT NULL,
    upstream_model text NOT NULL,
    request_payload bytea,
    response_payload bytea,
    result_expires_at timestamp with time zone,
    lease_until timestamp with time zone,
    upstream_handle text,
    reported_model text,
    reported_provider text,
    finish_reason text,
    error_code text,
    accepted_at timestamp with time zone,
    poll_after timestamp with time zone,
    poll_deadline timestamp with time zone,
    queue_state text,
    stream_started_at timestamp with time zone,
    stream_detached_at timestamp with time zone,
    route_retries jsonb DEFAULT '[]'::jsonb NOT NULL,
    recheck_requested_at timestamp with time zone,
    recheck_unconfirmed_at timestamp with time zone,
    result_observed_at timestamp with time zone,
    compute_attempts jsonb DEFAULT '[]'::jsonb NOT NULL,
    connector_recovery_enabled boolean DEFAULT false NOT NULL,
    publication_retry_step smallint DEFAULT 0 NOT NULL,
    poll_retry_after timestamp with time zone,
    receipt_lookup_anchor timestamp with time zone,
    stream_cleanup_at timestamp with time zone,
    approved_fallback_targets jsonb,
    chat_session_digest text,
    response_healing text,
    tool_quality_cohort text,
    tool_quality_outcome text,
    CONSTRAINT gateway_provider_runs_approved_fallback_targets_check CHECK ((jsonb_typeof(approved_fallback_targets) = 'object'::text)),
    CONSTRAINT gateway_provider_runs_binding_digest_check CHECK ((length(binding_digest) = 64)),
    CONSTRAINT gateway_provider_runs_check1 CHECK (((poll_after IS NULL) OR ((accepted_at IS NOT NULL) AND (upstream_handle IS NOT NULL) AND (poll_deadline IS NOT NULL)))),
    CONSTRAINT gateway_provider_runs_check2 CHECK ((((recheck_requested_at IS NULL) AND (recheck_unconfirmed_at IS NULL)) OR ((recheck_requested_at IS NOT NULL) AND (recheck_unconfirmed_at IS NOT NULL) AND (accepted_at IS NOT NULL) AND (upstream_handle IS NOT NULL) AND (recheck_requested_at >= recheck_unconfirmed_at)))),
    CONSTRAINT gateway_provider_runs_check3 CHECK (((result_observed_at IS NULL) OR ((accepted_at IS NOT NULL) AND (upstream_handle IS NOT NULL)))),
    CONSTRAINT gateway_provider_runs_check4 CHECK (((publication_retry_step = 0) OR (result_observed_at IS NOT NULL))),
    CONSTRAINT gateway_provider_runs_compute_attempts_check CHECK (((jsonb_typeof(compute_attempts) = 'array'::text) AND (jsonb_array_length(compute_attempts) <= 4))),
    CONSTRAINT gateway_provider_runs_publication_retry_step_check CHECK (((publication_retry_step >= 0) AND (publication_retry_step <= 4))),
    CONSTRAINT gateway_provider_runs_queue_state_check CHECK ((queue_state = ANY (ARRAY['in_queue'::text, 'in_progress'::text, 'completed'::text]))),
    CONSTRAINT gateway_provider_runs_upstream_model_check CHECK (((length(upstream_model) >= 1) AND (length(upstream_model) <= 160)))
);

CREATE TABLE public.gateway_provider_workflow_frames (
    request_id text NOT NULL,
    encrypted_png bytea NOT NULL,
    CONSTRAINT gateway_provider_workflow_frames_attachment_size CHECK (((octet_length(encrypted_png) >= 29) AND (octet_length(encrypted_png) <= 22400000)))
);

CREATE TABLE public.gateway_queue_cooldowns (
    account_id text NOT NULL,
    project_id text NOT NULL,
    binding_digest text NOT NULL,
    upstream_model text NOT NULL,
    available_after timestamp with time zone NOT NULL,
    CONSTRAINT gateway_queue_cooldowns_binding_digest_check CHECK ((binding_digest ~ '^[a-f0-9]{64}$'::text))
);

CREATE TABLE public.gateway_queue_turns (
    project_id text NOT NULL,
    lane text NOT NULL,
    turn bigint NOT NULL,
    CONSTRAINT gateway_queue_turns_lane_check CHECK ((lane = ANY (ARRAY['provider_submit'::text, 'provider_poll'::text, 'mock_submit'::text, 'provider_submit_0'::text, 'provider_submit_1'::text, 'provider_submit_2'::text, 'provider_submit_3'::text])))
);

CREATE TABLE public.gateway_request_metadata (
    request_id text NOT NULL,
    payload bytea NOT NULL,
    expires_at timestamp with time zone DEFAULT (statement_timestamp() + '01:00:00'::interval) NOT NULL,
    CONSTRAINT gateway_request_metadata_payload_check CHECK (((octet_length(payload) >= 1) AND (octet_length(payload) <= 16448)))
);

CREATE TABLE public.gateway_requests (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('req'::text) NOT NULL,
    account_id text NOT NULL,
    actor_id text NOT NULL,
    idempotency_digest text NOT NULL,
    intent_digest text NOT NULL,
    client_ref text,
    model text NOT NULL,
    offer_id text NOT NULL,
    provider text NOT NULL,
    quote jsonb NOT NULL,
    adapter text NOT NULL,
    mock_latency_ms integer,
    estimated_usd_nanos bigint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    dispatch_after timestamp with time zone DEFAULT now() NOT NULL,
    dispatched_at timestamp with time zone,
    succeeded_at timestamp with time zone,
    canceled_at timestamp with time zone,
    project_id text NOT NULL,
    webhook_subscription_id text,
    failed_at timestamp with time zone,
    uncertain_at timestamp with time zone,
    provider_credential_version integer,
    budget_reserved_usd_nanos bigint,
    content_removed_at timestamp with time zone,
    app_ref text,
    provider_credential_scope_id text,
    provider_credential_binding_slot text,
    trace_id text,
    admission_span_id text,
    caller_trace_id text,
    caller_span_id text,
    client_budget_revision integer,
    client_budget_limit_usd_nanos bigint,
    billable_dispatch_at timestamp with time zone,
    guarded_dispatch_at timestamp with time zone,
    connector_submit_started_at timestamp with time zone,
    workflow_budget_month_start timestamp with time zone,
    workflow_app_id text,
    provider_submit_started_at timestamp with time zone,
    chat_submission_pending boolean DEFAULT false NOT NULL,
    admitting_key_id text,
    routing_decision_us bigint,
    routing_decision_source text,
    chat_session_group_id text,
    CONSTRAINT gateway_requests_adapter_check CHECK ((adapter = ANY (ARRAY['mock'::text, 'openrouter_chat'::text, 'fal_queue'::text, 'openai_compatible_chat'::text, 'kinovi_queue'::text, 'connector_queue'::text]))),
    CONSTRAINT gateway_requests_app_ref_check CHECK ((app_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_requests_budget_reserved_usd_nanos_check CHECK ((budget_reserved_usd_nanos >= 0)),
    CONSTRAINT gateway_requests_chat_session_group_id_check CHECK ((chat_session_group_id ~ '^ses_[0-9a-f]{64}$'::text)),
    CONSTRAINT gateway_requests_check CHECK (((adapter = 'mock'::text) = (mock_latency_ms IS NOT NULL))),
    CONSTRAINT gateway_requests_check1 CHECK ((num_nonnulls(succeeded_at, canceled_at, failed_at, uncertain_at) <= 1)),
    CONSTRAINT gateway_requests_check2 CHECK (((content_removed_at IS NULL) OR ((adapter <> 'mock'::text) AND (num_nonnulls(succeeded_at, failed_at, canceled_at) = 1)))),
    CONSTRAINT gateway_requests_check3 CHECK (((provider_credential_scope_id IS NULL) = (provider_credential_version IS NULL))),
    CONSTRAINT gateway_requests_check4 CHECK (((provider_credential_scope_id IS NULL) OR ((provider_credential_scope_id = account_id) OR (provider_credential_scope_id = project_id)))),
    CONSTRAINT gateway_requests_check5 CHECK (((provider_credential_binding_slot IS NULL) = (provider_credential_version IS NULL))),
    CONSTRAINT gateway_requests_check6 CHECK ((((trace_id IS NULL) AND (admission_span_id IS NULL)) OR ((trace_id IS NOT NULL) AND (trace_id ~ '^[0-9a-f]{32}$'::text) AND (trace_id <> repeat('0'::text, 32)) AND (admission_span_id IS NOT NULL) AND (admission_span_id ~ '^[0-9a-f]{16}$'::text) AND (admission_span_id <> repeat('0'::text, 16))))),
    CONSTRAINT gateway_requests_check7 CHECK ((((caller_trace_id IS NULL) AND (caller_span_id IS NULL)) OR ((trace_id IS NOT NULL) AND (caller_trace_id IS NOT NULL) AND (caller_trace_id ~ '^[0-9a-f]{32}$'::text) AND (caller_trace_id <> repeat('0'::text, 32)) AND (caller_span_id IS NOT NULL) AND (caller_span_id ~ '^[0-9a-f]{16}$'::text) AND (caller_span_id <> repeat('0'::text, 16))))),
    CONSTRAINT gateway_requests_check8 CHECK ((((client_budget_revision IS NULL) AND (client_budget_limit_usd_nanos IS NULL)) OR ((client_budget_revision IS NOT NULL) AND (client_budget_revision > 0) AND (client_ref IS NOT NULL) AND (client_budget_limit_usd_nanos IS NOT NULL) AND ((client_budget_limit_usd_nanos >= 0) AND (client_budget_limit_usd_nanos <= '1000000000000000'::bigint))))),
    CONSTRAINT gateway_requests_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_requests_estimated_usd_nanos_check CHECK ((estimated_usd_nanos >= 0)),
    CONSTRAINT gateway_requests_idempotency_digest_check CHECK ((length(idempotency_digest) = 64)),
    CONSTRAINT gateway_requests_intent_digest_check CHECK ((length(intent_digest) = 64)),
    CONSTRAINT gateway_requests_mock_latency_ms_check CHECK (((mock_latency_ms >= 100) AND (mock_latency_ms <= 30000))),
    CONSTRAINT gateway_requests_quote_check CHECK ((jsonb_typeof(quote) = 'object'::text)),
    CONSTRAINT gateway_requests_single_terminal_state CHECK (((succeeded_at IS NULL) OR ((canceled_at IS NULL) AND (dispatched_at IS NOT NULL))))
);

CREATE TABLE public.gateway_response_cache_activity (
    account_id text NOT NULL COLLATE pg_catalog."C",
    project_id text NOT NULL COLLATE pg_catalog."C",
    day date NOT NULL,
    credential_id text NOT NULL COLLATE pg_catalog."C",
    actor_id text NOT NULL COLLATE pg_catalog."C",
    client_ref text NOT NULL COLLATE pg_catalog."C",
    app_ref text NOT NULL COLLATE pg_catalog."C",
    provider text NOT NULL COLLATE pg_catalog."C",
    model text NOT NULL COLLATE pg_catalog."C",
    shard smallint NOT NULL,
    hits bigint NOT NULL,
    coalesced bigint NOT NULL,
    CONSTRAINT gateway_response_cache_activity_actor_id_check CHECK ((length(actor_id) <= 64)),
    CONSTRAINT gateway_response_cache_activity_app_ref_check CHECK ((length(app_ref) <= 64)),
    CONSTRAINT gateway_response_cache_activity_client_ref_check CHECK ((length(client_ref) <= 64)),
    CONSTRAINT gateway_response_cache_activity_coalesced_check CHECK ((coalesced >= 0)),
    CONSTRAINT gateway_response_cache_activity_credential_id_check CHECK ((length(credential_id) <= 64)),
    CONSTRAINT gateway_response_cache_activity_hits_check CHECK ((hits >= 0)),
    CONSTRAINT gateway_response_cache_activity_model_check CHECK ((length(model) <= 256)),
    CONSTRAINT gateway_response_cache_activity_provider_check CHECK ((length(provider) <= 64)),
    CONSTRAINT gateway_response_cache_activity_shard_check CHECK (((shard >= 0) AND (shard <= 7)))
);

CREATE TABLE public.gateway_response_context (
    request_id text NOT NULL,
    parent_request_id text,
    input_payload bytea NOT NULL,
    expires_at timestamp with time zone DEFAULT (statement_timestamp() + '01:00:00'::interval) NOT NULL,
    CONSTRAINT gateway_response_context_check CHECK ((parent_request_id IS DISTINCT FROM request_id)),
    CONSTRAINT gateway_response_context_input_payload_check CHECK (((octet_length(input_payload) >= 1) AND (octet_length(input_payload) <= 6048)))
);

CREATE TABLE public.gateway_routing_policies (
    account_id text NOT NULL,
    project_id text,
    revision integer NOT NULL,
    policy jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    created_by text NOT NULL,
    CONSTRAINT gateway_routing_policies_policy_check CHECK ((jsonb_typeof(policy) = 'object'::text)),
    CONSTRAINT gateway_routing_policies_revision_check CHECK ((revision > 0))
);

CREATE TABLE public.gateway_saved_usage_reports (
    account_id text NOT NULL,
    project_id text NOT NULL,
    id text DEFAULT public.mint_entity_id('report'::text) NOT NULL COLLATE pg_catalog."C",
    owner_user_id text NOT NULL,
    client_ref text COLLATE pg_catalog."C",
    visibility text NOT NULL,
    label text NOT NULL,
    spec jsonb,
    revision integer NOT NULL,
    updated_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    retired_at timestamp with time zone,
    CONSTRAINT gateway_saved_usage_reports_check CHECK (((visibility <> 'project'::text) OR (client_ref IS NULL))),
    CONSTRAINT gateway_saved_usage_reports_check1 CHECK ((((retired_at IS NULL) AND ((octet_length(label) >= 1) AND (octet_length(label) <= 80)) AND (spec IS NOT NULL) AND (jsonb_typeof(spec) = 'object'::text) AND (octet_length((spec)::text) <= 4096)) OR ((retired_at IS NOT NULL) AND (label = ''::text) AND (spec IS NULL)))),
    CONSTRAINT gateway_saved_usage_reports_revision_check CHECK ((revision > 0)),
    CONSTRAINT gateway_saved_usage_reports_visibility_check CHECK ((visibility = ANY (ARRAY['private'::text, 'project'::text])))
);

CREATE TABLE public.gateway_schema_compatibility (
    migration_version bigint NOT NULL,
    oldest_gateway_schema bigint NOT NULL,
    CONSTRAINT gateway_schema_compatibility_check CHECK (((oldest_gateway_schema >= 1) AND (oldest_gateway_schema <= migration_version)))
);

CREATE TABLE public.gateway_service_principals (
    id text DEFAULT public.mint_entity_id('svc'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    name text NOT NULL,
    scopes text[] NOT NULL,
    client_ref text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    revoked_at timestamp with time zone,
    budget_revision integer DEFAULT 0 NOT NULL,
    monthly_budget_limit_usd_nanos bigint,
    budget_period text DEFAULT 'monthly'::text NOT NULL,
    CONSTRAINT gateway_service_principals_budget_revision_check CHECK ((budget_revision >= 0)),
    CONSTRAINT gateway_service_principals_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_service_principals_monthly_budget_limit_usd_nanos_check CHECK (((monthly_budget_limit_usd_nanos >= 0) AND (monthly_budget_limit_usd_nanos <= '1000000000000000'::bigint))),
    CONSTRAINT gateway_service_principals_name_check CHECK (((length(name) >= 1) AND (length(name) <= 80))),
    CONSTRAINT gateway_service_principals_scopes_check CHECK (((cardinality(scopes) BETWEEN 1 AND 5) AND (scopes <@ ARRAY['requests:submit'::text, 'requests:read'::text, 'requests:cancel'::text, 'usage:read'::text, 'exports:read'::text])))
);

CREATE TABLE public.gateway_submission_limit_increases (
    account_id text NOT NULL,
    approved_at timestamp with time zone NOT NULL,
    approved_for_user_id text NOT NULL,
    previous_requests_per_minute integer NOT NULL,
    requests_per_minute integer NOT NULL,
    CONSTRAINT gateway_submission_limit_increases_check CHECK ((requests_per_minute > previous_requests_per_minute))
);

CREATE TABLE public.gateway_submission_limits (
    account_id text NOT NULL,
    requests_per_minute integer DEFAULT 120 NOT NULL,
    operator_locked boolean DEFAULT false NOT NULL,
    credit bigint DEFAULT 1200000000 NOT NULL,
    refilled_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    last_increase_at timestamp with time zone,
    CONSTRAINT gateway_submission_limits_credit_check CHECK (((credit >= 0) AND (credit <= '600000000000'::bigint))),
    CONSTRAINT gateway_submission_limits_requests_per_minute_check CHECK (((requests_per_minute >= 6) AND (requests_per_minute <= 60000)))
);

CREATE TABLE public.gateway_supplier_settlements (
    request_id text NOT NULL,
    revision integer NOT NULL,
    amount_usd_nanos bigint NOT NULL,
    delta_usd_nanos bigint NOT NULL,
    evidence_ref text NOT NULL,
    idempotency_digest text NOT NULL,
    recorded_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT gateway_supplier_settlements_amount_usd_nanos_check CHECK ((amount_usd_nanos >= 0)),
    CONSTRAINT gateway_supplier_settlements_evidence_ref_check CHECK ((evidence_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_supplier_settlements_idempotency_digest_check CHECK ((idempotency_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_supplier_settlements_revision_check CHECK ((revision > 0))
);

CREATE TABLE public.gateway_usage_observations (
    account_id text NOT NULL,
    request_id text NOT NULL,
    attempt_number smallint NOT NULL,
    source text NOT NULL,
    amount_usd_nanos bigint,
    output_count smallint NOT NULL,
    reported_at timestamp with time zone NOT NULL,
    input_tokens integer,
    output_tokens integer,
    charge_unit text,
    charge_quantity numeric,
    cached_input_tokens integer,
    cache_write_input_tokens integer,
    reasoning_tokens integer,
    input_image_tokens integer,
    input_text_tokens integer,
    CONSTRAINT gateway_usage_observations_amount_usd_nanos_check CHECK ((amount_usd_nanos >= 0)),
    CONSTRAINT gateway_usage_observations_attempt_number_check CHECK ((attempt_number > 0)),
    CONSTRAINT gateway_usage_observations_charge_check CHECK (
CASE
    WHEN (source = 'connector_charge'::text) THEN ((charge_unit IS NOT NULL) AND (charge_unit ~ '^[a-z][a-z0-9_]{0,31}$'::text) AND (charge_quantity IS NOT NULL) AND (charge_quantity >= (0)::numeric) AND (charge_quantity < ('1000000000000000'::bigint)::numeric) AND (scale(charge_quantity) <= 9) AND (num_nonnulls(amount_usd_nanos, input_tokens, output_tokens) = 0))
    ELSE ((charge_unit IS NULL) AND (charge_quantity IS NULL))
END),
    CONSTRAINT gateway_usage_observations_check CHECK (((source <> 'mock_provider'::text) OR (amount_usd_nanos IS NOT NULL))),
    CONSTRAINT gateway_usage_observations_input_tokens_check CHECK ((input_tokens >= 0)),
    CONSTRAINT gateway_usage_observations_output_tokens_check CHECK ((output_tokens >= 0)),
    CONSTRAINT gateway_usage_observations_source_check CHECK ((source = ANY (ARRAY['mock_provider'::text, 'openrouter_report'::text, 'openrouter_stream_partial'::text, 'fal_result'::text, 'local_chat_report'::text, 'local_chat_stream_partial'::text, 'kinovi_result'::text, 'connector_result'::text, 'connector_charge'::text])))
);

CREATE TABLE public.gateway_webhook_attempts (
    delivery_id text NOT NULL,
    number integer NOT NULL,
    started_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    finished_at timestamp with time zone,
    outcome text,
    http_status smallint,
    signing_version integer,
    signed_with_previous boolean,
    CONSTRAINT gateway_webhook_attempts_check CHECK (((finished_at IS NULL) = (outcome IS NULL))),
    CONSTRAINT gateway_webhook_attempts_http_status_check CHECK (((http_status >= 100) AND (http_status <= 999))),
    CONSTRAINT gateway_webhook_attempts_number_check CHECK ((number > 0)),
    CONSTRAINT gateway_webhook_attempts_signing_version_check CHECK ((signing_version > 0))
);

CREATE TABLE public.gateway_webhook_cooldowns (
    receiver_digest bytea NOT NULL,
    available_after timestamp with time zone NOT NULL,
    CONSTRAINT gateway_webhook_cooldowns_receiver_digest_check CHECK ((octet_length(receiver_digest) = 32))
);

CREATE TABLE public.gateway_webhook_deliveries (
    id text DEFAULT public.mint_entity_id('whd'::text) NOT NULL,
    request_id text,
    event_type text NOT NULL,
    occurred_at timestamp with time zone NOT NULL,
    payload text NOT NULL,
    state text DEFAULT 'pending'::text NOT NULL,
    available_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    deadline_at timestamp with time zone DEFAULT (clock_timestamp() + '00:15:00'::interval) NOT NULL,
    attempt_count integer DEFAULT 0 NOT NULL,
    attempt_baseline integer DEFAULT 0 NOT NULL,
    finished_at timestamp with time zone,
    last_error text,
    workflow_run_id text,
    redrive_version integer DEFAULT 0 NOT NULL,
    redrive_receipt_digest bytea,
    project_id text NOT NULL,
    subscription_id text,
    format text DEFAULT 'event'::text NOT NULL,
    budget_alert_id text COLLATE pg_catalog."C",
    is_test boolean DEFAULT false NOT NULL,
    test_receipt_digest bytea,
    test_signing_version integer,
    catalog_channel text,
    catalog_sequence integer,
    CONSTRAINT gateway_webhook_deliveries_attempt_count_check CHECK ((attempt_count >= 0)),
    CONSTRAINT gateway_webhook_deliveries_check CHECK (((attempt_baseline >= 0) AND (attempt_baseline <= attempt_count))),
    CONSTRAINT gateway_webhook_deliveries_check1 CHECK (((state = ANY (ARRAY['delivered'::text, 'dead'::text])) = (finished_at IS NOT NULL))),
    CONSTRAINT gateway_webhook_deliveries_redrive_receipt_digest_check CHECK ((octet_length(redrive_receipt_digest) = 32)),
    CONSTRAINT gateway_webhook_deliveries_redrive_version_check CHECK ((redrive_version >= 0)),
    CONSTRAINT gateway_webhook_deliveries_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'sending'::text, 'delivered'::text, 'dead'::text])))
);

CREATE TABLE public.gateway_webhook_subscriptions (
    id text DEFAULT public.mint_entity_id('whs'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    name text NOT NULL,
    destination_id text NOT NULL,
    destination_url text NOT NULL,
    client_ref text,
    signing_version integer DEFAULT 1 NOT NULL,
    signing_rotated_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    revoked_at timestamp with time zone,
    workflow_app_id text,
    rotation_receipt_digest text,
    creation_receipt_digest bytea,
    format text DEFAULT 'event'::text NOT NULL,
    sampling_basis_points integer DEFAULT 10000 NOT NULL,
    catalog_channel text,
    catalog_cursor integer,
    CONSTRAINT gateway_webhook_subscriptions_check CHECK (((workflow_app_id IS NULL) OR (client_ref IS NULL))),
    CONSTRAINT gateway_webhook_subscriptions_check1 CHECK (((format = 'event'::text) OR (workflow_app_id IS NULL))),
    CONSTRAINT gateway_webhook_subscriptions_check2 CHECK (((sampling_basis_points BETWEEN 0 AND 10000) AND ((format = 'otlp'::text) OR (sampling_basis_points = 10000)))),
    CONSTRAINT gateway_webhook_subscriptions_client_ref_check CHECK ((client_ref ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT gateway_webhook_subscriptions_creation_receipt_digest_check CHECK ((octet_length(creation_receipt_digest) = 32)),
    CONSTRAINT gateway_webhook_subscriptions_name_check CHECK (((length(name) >= 1) AND (length(name) <= 80))),
    CONSTRAINT gateway_webhook_subscriptions_rotation_receipt_digest_check CHECK ((rotation_receipt_digest ~ '^[a-f0-9]{64}$'::text)),
    CONSTRAINT gateway_webhook_subscriptions_signing_version_check CHECK ((signing_version > 0))
);

CREATE TABLE public.idempotency_keys (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('idem'::text) NOT NULL,
    account_id text NOT NULL,
    key text NOT NULL,
    request_hash text NOT NULL,
    response_snapshot jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL
);

CREATE TABLE public.impersonation_audit_logs (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('impaudit'::text) NOT NULL,
    session_id text,
    impersonator_user_id text NOT NULL,
    target_user_id text NOT NULL,
    account_id text,
    action text NOT NULL,
    reason text,
    ip inet,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT impersonation_audit_logs_action_check CHECK ((action = ANY (ARRAY['started'::text, 'ended'::text])))
);

CREATE TABLE public.inbound_webhooks (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('iwh'::text) NOT NULL,
    provider text NOT NULL,
    event_id text,
    event_type text,
    object_id text,
    is_signature_valid boolean NOT NULL,
    provider_call_id text,
    job_id text,
    job_slice_id text,
    outcome text NOT NULL,
    payload jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT inbound_webhooks_outcome_check CHECK ((outcome = ANY (ARRAY['processed'::text, 'unmatched'::text, 'duplicate'::text, 'ignored'::text, 'signature_failed'::text, 'not_configured'::text, 'error'::text])))
)
PARTITION BY RANGE (created_at);

CREATE TABLE public.inbound_webhooks_default (
    sid bigint NOT NULL,
    id text DEFAULT public.mint_entity_id('iwh'::text) NOT NULL,
    provider text NOT NULL,
    event_id text,
    event_type text,
    object_id text,
    is_signature_valid boolean NOT NULL,
    provider_call_id text,
    job_id text,
    job_slice_id text,
    outcome text NOT NULL,
    payload jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT inbound_webhooks_outcome_check CHECK ((outcome = ANY (ARRAY['processed'::text, 'unmatched'::text, 'duplicate'::text, 'ignored'::text, 'signature_failed'::text, 'not_configured'::text, 'error'::text])))
);

CREATE TABLE public.invitations (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('inv'::text) NOT NULL,
    account_id text NOT NULL,
    invited_by_user_id text NOT NULL,
    accepted_by_user_id text,
    email text NOT NULL,
    role text NOT NULL,
    code text NOT NULL,
    token_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    accepted_at timestamp with time zone,
    revoked_at timestamp with time zone,
    CONSTRAINT invitations_role_check CHECK ((role = ANY (ARRAY['admin'::text, 'member'::text])))
);

CREATE TABLE public.invoice_counters (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    scope text NOT NULL,
    next_number bigint NOT NULL,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.invoices (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('invoice'::text) NOT NULL,
    account_id text NOT NULL,
    pdf_file_id text,
    period_start timestamp with time zone NOT NULL,
    period_end timestamp with time zone NOT NULL,
    number text NOT NULL,
    currency text NOT NULL,
    opening_micros bigint NOT NULL,
    topups_micros bigint NOT NULL,
    spend_micros bigint NOT NULL,
    closing_micros bigint NOT NULL,
    status text NOT NULL,
    issued_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT invoices_status_check CHECK ((status = ANY (ARRAY['generating'::text, 'issued'::text, 'mailed'::text, 'void'::text])))
);

CREATE TABLE public.job_events (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('jevt'::text) NOT NULL,
    job_id text NOT NULL,
    event_type text NOT NULL,
    data jsonb,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT job_events_event_type_check CHECK ((event_type = ANY (ARRAY['created'::text, 'charged'::text, 'dispatch_attempted'::text, 'provider_accepted'::text, 'poll_tick'::text, 'provider_completed'::text, 'output_ingested'::text, 'webhook_sent'::text, 'refunded'::text, 'failed'::text, 'canceled'::text, 'expired'::text])))
);

CREATE TABLE public.job_slices (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('slice'::text) NOT NULL,
    job_id text NOT NULL,
    slice_index integer NOT NULL,
    status text NOT NULL,
    provider_job_id text,
    failure_code text,
    failure_message text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    dispatched_at timestamp with time zone,
    completed_at timestamp with time zone,
    CONSTRAINT job_slices_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'running'::text, 'succeeded'::text, 'failed'::text, 'canceled'::text])))
);

CREATE TABLE public.jobs (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('job'::text) NOT NULL,
    account_id text NOT NULL,
    api_key_id text,
    user_id text,
    end_user_id text,
    source text NOT NULL,
    media_type text NOT NULL,
    model text NOT NULL,
    modality text NOT NULL,
    api_shape text NOT NULL,
    api_version date NOT NULL,
    request_params jsonb NOT NULL,
    param_adjustments jsonb NOT NULL,
    is_dry_run boolean DEFAULT false NOT NULL,
    retry_policy jsonb,
    status text NOT NULL,
    queue_stage text,
    dispatch_attempts integer NOT NULL,
    failure_code text,
    failure_message text,
    canceled_by text,
    provider text,
    provider_account text,
    provider_job_id text,
    billing_mode text NOT NULL,
    billing_state text NOT NULL,
    price_unit text NOT NULL,
    unit_amount_nanos bigint NOT NULL,
    quantity numeric,
    charged_micros bigint,
    estimated_max_micros bigint,
    refunded_micros bigint NOT NULL,
    webhook_url text,
    webhook_events text[],
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    next_dispatch_at timestamp with time zone,
    dispatched_at timestamp with time zone,
    started_at timestamp with time zone,
    completed_at timestamp with time zone,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT jobs_api_shape_check CHECK ((api_shape = ANY (ARRAY['granular'::text, 'unified'::text, 'any'::text, 'chat'::text]))),
    CONSTRAINT jobs_billing_mode_check CHECK ((billing_mode = ANY (ARRAY['fixed'::text, 'metered'::text]))),
    CONSTRAINT jobs_billing_state_check CHECK ((billing_state = ANY (ARRAY['pending_charge'::text, 'charged'::text, 'refunded_partial'::text, 'refunded_full'::text, 'not_charged'::text]))),
    CONSTRAINT jobs_canceled_by_check CHECK ((canceled_by = ANY (ARRAY['user'::text, 'system'::text, 'provider'::text]))),
    CONSTRAINT jobs_media_type_check CHECK ((media_type = ANY (ARRAY['image'::text, 'video'::text, 'audio'::text, 'mesh'::text, 'splat'::text, 'text'::text]))),
    CONSTRAINT jobs_price_unit_check CHECK ((price_unit = ANY (ARRAY['per_call'::text, 'per_image'::text, 'per_video_second'::text, 'per_audio_second'::text, 'per_megapixel'::text, 'per_second_compute'::text, 'per_million_tokens_in'::text, 'per_million_tokens_out'::text, 'per_mesh'::text, 'per_splat'::text]))),
    CONSTRAINT jobs_queue_stage_check CHECK ((queue_stage = ANY (ARRAY['at_our_gateway'::text, 'at_provider'::text]))),
    CONSTRAINT jobs_source_check CHECK ((source = ANY (ARRAY['api_key'::text, 'dashboard'::text, 'mcp'::text]))),
    CONSTRAINT jobs_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'running'::text, 'succeeded'::text, 'failed'::text, 'canceled'::text, 'expired'::text])))
);

CREATE TABLE public.ledger_entries (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('txn'::text) NOT NULL,
    account_id text NOT NULL,
    job_id text,
    amount_micros bigint NOT NULL,
    entry_type text NOT NULL,
    stripe_payment_intent_id text,
    balance_after_micros bigint NOT NULL,
    memo text,
    idempotency_key text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT ledger_entries_entry_type_check CHECK ((entry_type = ANY (ARRAY['topup'::text, 'job_charge'::text, 'job_refund'::text, 'adjustment'::text, 'promo'::text, 'auto_refill'::text, 'chargeback'::text, 'chargeback_reversal'::text])))
);

CREATE TABLE public.legal_acceptances (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('legal'::text) NOT NULL,
    user_id text NOT NULL,
    account_id text,
    document text NOT NULL,
    version text NOT NULL,
    ip inet,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT legal_acceptances_document_check CHECK ((document = ANY (ARRAY['tos'::text, 'privacy'::text])))
);

CREATE TABLE public.model_review_briefs (
    model text NOT NULL,
    revision bigint DEFAULT 1 NOT NULL,
    published_revision bigint DEFAULT 0 NOT NULL,
    refresh_after timestamp with time zone DEFAULT now() NOT NULL,
    refreshed_at timestamp with time zone,
    rating_count bigint DEFAULT 0 NOT NULL,
    rating_total bigint DEFAULT 0 NOT NULL,
    written_reviews_sampled integer DEFAULT 0 NOT NULL,
    strengths text[] DEFAULT '{}'::text[] NOT NULL,
    weaknesses text[] DEFAULT '{}'::text[] NOT NULL,
    baseline jsonb,
    community jsonb,
    review_sample jsonb DEFAULT '[]'::jsonb NOT NULL,
    CONSTRAINT model_review_briefs_baseline_check CHECK ((jsonb_typeof(baseline) = 'object'::text)),
    CONSTRAINT model_review_briefs_check CHECK (((published_revision >= 0) AND (published_revision <= revision))),
    CONSTRAINT model_review_briefs_community_check CHECK ((jsonb_typeof(community) = 'array'::text)),
    CONSTRAINT model_review_briefs_model_check CHECK ((model ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT model_review_briefs_rating_count_check CHECK ((rating_count >= 0)),
    CONSTRAINT model_review_briefs_rating_total_check CHECK ((rating_total >= 0)),
    CONSTRAINT model_review_briefs_review_sample_check CHECK ((jsonb_typeof(review_sample) = 'array'::text)),
    CONSTRAINT model_review_briefs_revision_check CHECK ((revision > 0)),
    CONSTRAINT model_review_briefs_strengths_check CHECK ((cardinality(strengths) <= 2)),
    CONSTRAINT model_review_briefs_weaknesses_check CHECK ((cardinality(weaknesses) <= 2)),
    CONSTRAINT model_review_briefs_written_reviews_sampled_check CHECK (((written_reviews_sampled >= 0) AND (written_reviews_sampled <= 16)))
);

CREATE TABLE public.model_reviews (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    model text NOT NULL,
    user_id text NOT NULL,
    rating smallint NOT NULL,
    review_text text,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    text_revision bigint DEFAULT 1 NOT NULL,
    CONSTRAINT model_reviews_model_check CHECK ((model ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$'::text)),
    CONSTRAINT model_reviews_rating_check CHECK (((rating >= 1) AND (rating <= 10))),
    CONSTRAINT model_reviews_review_text_check CHECK (((octet_length(review_text) >= 1) AND (octet_length(review_text) <= 1200))),
    CONSTRAINT model_reviews_text_revision_check CHECK ((text_revision > 0))
);

CREATE TABLE public.model_usage_summary (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('sum'::text) NOT NULL,
    model text NOT NULL,
    media_type text NOT NULL,
    model_owner text NOT NULL,
    window_days integer NOT NULL,
    generations bigint NOT NULL,
    output_units numeric NOT NULL,
    list_value_micros bigint NOT NULL,
    wow_generations numeric NOT NULL,
    rank_generations integer NOT NULL,
    rank_output integer NOT NULL,
    rank_value integer NOT NULL,
    sparkline integer[] NOT NULL,
    success_rate numeric,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.outputs (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('out'::text) NOT NULL,
    job_id text NOT NULL,
    file_id text,
    output_index integer NOT NULL,
    kind text NOT NULL,
    width integer,
    height integer,
    duration_ms integer,
    text_content text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT outputs_check CHECK (((file_id IS NOT NULL) OR (text_content IS NOT NULL))),
    CONSTRAINT outputs_kind_check CHECK ((kind = ANY (ARRAY['image'::text, 'video'::text, 'audio'::text, 'mesh'::text, 'splat'::text, 'text'::text])))
);

CREATE TABLE public.password_resets (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('pwreset'::text) NOT NULL,
    user_id text NOT NULL,
    token_hash text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    used_at timestamp with time zone,
    identity_generation bigint
);

CREATE TABLE public.payment_methods (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('pm'::text) NOT NULL,
    account_id text NOT NULL,
    stripe_payment_method_id text NOT NULL,
    brand text,
    last4 text,
    exp_month integer,
    exp_year integer,
    is_default boolean NOT NULL,
    status text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT payment_methods_status_check CHECK ((status = ANY (ARRAY['active'::text, 'detached'::text])))
);

CREATE TABLE public.provider_calls (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('pcall'::text) NOT NULL,
    job_id text NOT NULL,
    job_slice_id text,
    provider text NOT NULL,
    direction text NOT NULL,
    is_dry_run boolean DEFAULT false NOT NULL,
    provider_job_id text,
    url text,
    request_headers jsonb,
    request_body jsonb,
    is_request_truncated boolean NOT NULL,
    request_body_bytes bigint,
    response_status integer,
    response_body jsonb,
    is_response_truncated boolean NOT NULL,
    response_body_bytes bigint,
    latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT provider_calls_direction_check CHECK ((direction = ANY (ARRAY['request'::text, 'response'::text, 'poll_request'::text, 'poll_response'::text, 'callback_in'::text])))
)
PARTITION BY RANGE (created_at);

CREATE TABLE public.provider_calls_default (
    sid bigint NOT NULL,
    id text DEFAULT public.mint_entity_id('pcall'::text) NOT NULL,
    job_id text NOT NULL,
    job_slice_id text,
    provider text NOT NULL,
    direction text NOT NULL,
    is_dry_run boolean DEFAULT false NOT NULL,
    provider_job_id text,
    url text,
    request_headers jsonb,
    request_body jsonb,
    is_request_truncated boolean NOT NULL,
    request_body_bytes bigint,
    response_status integer,
    response_body jsonb,
    is_response_truncated boolean NOT NULL,
    response_body_bytes bigint,
    latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT provider_calls_direction_check CHECK ((direction = ANY (ARRAY['request'::text, 'response'::text, 'poll_request'::text, 'poll_response'::text, 'callback_in'::text])))
);

CREATE TABLE public.queue_tasks (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('task'::text) NOT NULL,
    task_type text NOT NULL,
    payload jsonb NOT NULL,
    priority integer NOT NULL,
    attempts integer NOT NULL,
    max_attempts integer NOT NULL,
    locked_by text,
    status text NOT NULL,
    last_error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    run_at timestamp with time zone NOT NULL,
    locked_at timestamp with time zone,
    CONSTRAINT queue_tasks_status_check CHECK ((status = ANY (ARRAY['pending'::text, 'running'::text, 'done'::text, 'dead'::text]))),
    CONSTRAINT queue_tasks_task_type_check CHECK ((task_type = ANY (ARRAY['dispatch_job'::text, 'poll_provider'::text, 'ingest_outputs'::text, 'deliver_webhook'::text, 'settle_refund'::text, 'auto_refill'::text, 'rollup_usage'::text, 'process_stripe_event'::text, 'fetch_asset'::text, 'send_email'::text, 'generate_invoice'::text])))
)
WITH (fillfactor='80');

CREATE TABLE public.request_logs (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('rlog'::text) NOT NULL,
    account_id text,
    api_key_id text,
    session_id text,
    job_id text,
    end_user_id text,
    source text NOT NULL,
    method text NOT NULL,
    path text NOT NULL,
    api_version date,
    ip inet,
    user_agent text,
    request_headers jsonb,
    request_body jsonb,
    is_request_truncated boolean NOT NULL,
    request_body_bytes bigint,
    response_status integer,
    response_body jsonb,
    is_response_truncated boolean NOT NULL,
    response_body_bytes bigint,
    latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT request_logs_source_check CHECK ((source = ANY (ARRAY['api_key'::text, 'dashboard'::text, 'mcp'::text])))
)
PARTITION BY RANGE (created_at);

CREATE TABLE public.request_logs_default (
    sid bigint NOT NULL,
    id text DEFAULT public.mint_entity_id('rlog'::text) NOT NULL,
    account_id text,
    api_key_id text,
    session_id text,
    job_id text,
    end_user_id text,
    source text NOT NULL,
    method text NOT NULL,
    path text NOT NULL,
    api_version date,
    ip inet,
    user_agent text,
    request_headers jsonb,
    request_body jsonb,
    is_request_truncated boolean NOT NULL,
    request_body_bytes bigint,
    response_status integer,
    response_body jsonb,
    is_response_truncated boolean NOT NULL,
    response_body_bytes bigint,
    latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT request_logs_source_check CHECK ((source = ANY (ARRAY['api_key'::text, 'dashboard'::text, 'mcp'::text])))
);

CREATE TABLE public.sessions (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('sess'::text) NOT NULL,
    user_id text NOT NULL,
    impersonator_user_id text,
    ip inet,
    user_agent text,
    device text,
    created_via text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    CONSTRAINT sessions_created_via_check CHECK ((created_via = ANY (ARRAY['signup'::text, 'invited_signup'::text, 'login'::text, 'sso_login'::text, 'sso_signup'::text, 'impersonation'::text])))
);

CREATE TABLE public.spend_limits (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('limit'::text) NOT NULL,
    account_id text NOT NULL,
    created_by_user_id text NOT NULL,
    "window" text NOT NULL,
    limit_micros bigint NOT NULL,
    behavior text NOT NULL,
    period_start timestamp with time zone NOT NULL,
    spent_micros bigint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT spend_limits_behavior_check CHECK ((behavior = 'block'::text)),
    CONSTRAINT spend_limits_window_check CHECK (("window" = ANY (ARRAY['weekly'::text, 'monthly'::text])))
);

CREATE TABLE public.storage_craft_asset_imports (
    session_id text NOT NULL,
    state_digest bytea NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    client_ref text,
    sealed_verifier bytea NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT storage_craft_asset_imports_client_ref_check CHECK (((char_length(client_ref) >= 1) AND (char_length(client_ref) <= 64))),
    CONSTRAINT storage_craft_asset_imports_sealed_verifier_check CHECK ((octet_length(sealed_verifier) = 71)),
    CONSTRAINT storage_craft_asset_imports_state_digest_check CHECK ((octet_length(state_digest) = 32))
);

CREATE TABLE public.stripe_customers (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('cust'::text) NOT NULL,
    account_id text NOT NULL,
    stripe_customer_id text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.stripe_events (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('sevt'::text) NOT NULL,
    stripe_event_id text NOT NULL,
    event_type text NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    processed_at timestamp with time zone,
    error text
);

CREATE TABLE public.usage_rollups (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('roll'::text) NOT NULL,
    grain text NOT NULL,
    period_start timestamp with time zone NOT NULL,
    media_type text NOT NULL,
    model text NOT NULL,
    model_owner text NOT NULL,
    modality text NOT NULL,
    provider text NOT NULL,
    source text NOT NULL,
    jobs_total bigint NOT NULL,
    jobs_succeeded bigint NOT NULL,
    jobs_failed bigint NOT NULL,
    output_units numeric NOT NULL,
    tokens_in bigint,
    tokens_out bigint,
    distinct_accounts integer NOT NULL,
    spend_micros bigint NOT NULL,
    p50_latency_ms integer,
    p95_latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT usage_rollups_grain_check CHECK ((grain = ANY (ARRAY['hour'::text, 'day'::text, 'week'::text, 'month'::text]))),
    CONSTRAINT usage_rollups_media_type_check CHECK ((media_type = ANY (ARRAY['image'::text, 'video'::text, 'audio'::text, 'mesh'::text, 'splat'::text, 'text'::text])))
);

CREATE TABLE public.usage_rollups_app (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('rolla'::text) NOT NULL,
    grain text NOT NULL,
    period_start timestamp with time zone NOT NULL,
    media_type text NOT NULL,
    model text NOT NULL,
    app_id text NOT NULL,
    jobs_total bigint NOT NULL,
    output_units numeric NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT usage_rollups_app_grain_check CHECK ((grain = ANY (ARRAY['hour'::text, 'day'::text, 'week'::text, 'month'::text])))
);

CREATE TABLE public.usage_rollups_category (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('rollc'::text) NOT NULL,
    grain text NOT NULL,
    period_start timestamp with time zone NOT NULL,
    media_type text NOT NULL,
    model text NOT NULL,
    model_owner text NOT NULL,
    content_category text NOT NULL,
    jobs_classified bigint NOT NULL,
    jobs_succeeded bigint NOT NULL,
    output_units numeric NOT NULL,
    distinct_accounts integer NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT usage_rollups_category_grain_check CHECK ((grain = ANY (ARRAY['hour'::text, 'day'::text, 'week'::text, 'month'::text])))
);

CREATE TABLE public.usage_rollups_language (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('rolll'::text) NOT NULL,
    grain text NOT NULL,
    period_start timestamp with time zone NOT NULL,
    media_type text NOT NULL,
    model text NOT NULL,
    model_owner text NOT NULL,
    language_kind text NOT NULL,
    language text NOT NULL,
    jobs_classified bigint NOT NULL,
    output_units numeric NOT NULL,
    distinct_accounts integer NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT usage_rollups_language_grain_check CHECK ((grain = ANY (ARRAY['hour'::text, 'day'::text, 'week'::text, 'month'::text]))),
    CONSTRAINT usage_rollups_language_language_kind_check CHECK ((language_kind = ANY (ARRAY['programming'::text, 'natural'::text]))),
    CONSTRAINT usage_rollups_language_media_type_check CHECK ((media_type = ANY (ARRAY['text'::text, 'audio'::text])))
);

CREATE TABLE public.user_audit_logs (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('uaudit'::text) NOT NULL,
    user_id text NOT NULL,
    actor_user_id text,
    impersonation_session_id text,
    event text NOT NULL,
    target_type text,
    target_id text,
    data jsonb,
    is_org_visible boolean NOT NULL,
    ip inet,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.user_avatar_files (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('uaf'::text) NOT NULL,
    user_id text NOT NULL,
    original_user_avatar_file_id text,
    avatar_source text NOT NULL,
    bucket_hash text NOT NULL,
    content_hash text NOT NULL,
    bucket_suffix text,
    bucket_extension text NOT NULL,
    width integer,
    height integer,
    bytes bigint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT user_avatar_files_avatar_source_check CHECK ((avatar_source = ANY (ARRAY['custom_upload'::text, 'gravatar_mirror'::text])))
);

CREATE TABLE public.user_avatars (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('avatar'::text) NOT NULL,
    user_id text NOT NULL,
    custom_file_id text,
    gravatar_file_id text,
    preferred_source text DEFAULT 'not_yet_set'::text NOT NULL,
    monogram_gradient text,
    gravatar_hash text,
    gravatar_checked_at timestamp with time zone,
    generated_seed text NOT NULL,
    email_first_letter text,
    email_last_letter text,
    person_name_first_letter text,
    person_name_last_letter text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT user_avatars_monogram_gradient_check CHECK ((monogram_gradient = ANY (ARRAY['brand'::text, 'ocean'::text, 'sunset'::text, 'forest'::text, 'berry'::text, 'gold'::text, 'slate'::text, 'rose'::text]))),
    CONSTRAINT user_avatars_preferred_source_check CHECK ((preferred_source = ANY (ARRAY['not_yet_set'::text, 'custom'::text, 'gravatar'::text, 'letter'::text, 'generated'::text])))
);

CREATE TABLE public.user_sso_connections (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('sso'::text) NOT NULL,
    user_id text NOT NULL,
    provider text NOT NULL,
    provider_user_id text NOT NULL,
    provider_email text NOT NULL,
    provider_user_display_name text,
    provider_user_first_name text,
    provider_user_last_name text,
    provider_username text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone NOT NULL
);

CREATE TABLE public.user_sso_disconnections (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('ssodisc'::text) NOT NULL,
    user_id text NOT NULL,
    provider text NOT NULL,
    provider_user_id text NOT NULL,
    provider_email text NOT NULL,
    provider_user_display_name text,
    provider_user_first_name text,
    provider_user_last_name text,
    provider_username text,
    connected_at timestamp with time zone NOT NULL,
    disconnected_at timestamp with time zone NOT NULL,
    CONSTRAINT user_sso_disconnections_provider_check CHECK ((provider = ANY (ARRAY['google'::text, 'github'::text])))
);

CREATE TABLE public.users (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('user'::text) NOT NULL,
    email text NOT NULL,
    email_clean text NOT NULL,
    email_original text NOT NULL,
    email_verified_at timestamp with time zone,
    password_hash text,
    password_version integer DEFAULT 0 NOT NULL,
    session_version integer DEFAULT 0 NOT NULL,
    display_name text,
    totp_secret text,
    is_staff boolean DEFAULT false NOT NULL,
    tos_version text,
    tos_accepted_at timestamp with time zone,
    privacy_version text,
    privacy_accepted_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    deleted_at timestamp with time zone,
    password_reset_generation bigint DEFAULT 0 NOT NULL
);

CREATE TABLE public.webhook_deliveries (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('hook_delivery'::text) NOT NULL,
    job_id text NOT NULL,
    account_id text NOT NULL,
    url text NOT NULL,
    event_type text NOT NULL,
    payload jsonb NOT NULL,
    attempt integer NOT NULL,
    response_status integer,
    response_body text,
    is_truncated boolean NOT NULL,
    latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    next_retry_at timestamp with time zone,
    delivered_at timestamp with time zone,
    gave_up_at timestamp with time zone,
    CONSTRAINT webhook_deliveries_event_type_check CHECK ((event_type = ANY (ARRAY['job_completed'::text, 'job_failed'::text])))
)
PARTITION BY RANGE (created_at);

CREATE TABLE public.webhook_deliveries_default (
    sid bigint NOT NULL,
    id text DEFAULT public.mint_entity_id('hook_delivery'::text) NOT NULL,
    job_id text NOT NULL,
    account_id text NOT NULL,
    url text NOT NULL,
    event_type text NOT NULL,
    payload jsonb NOT NULL,
    attempt integer NOT NULL,
    response_status integer,
    response_body text,
    is_truncated boolean NOT NULL,
    latency_ms integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    next_retry_at timestamp with time zone,
    delivered_at timestamp with time zone,
    gave_up_at timestamp with time zone,
    CONSTRAINT webhook_deliveries_event_type_check CHECK ((event_type = ANY (ARRAY['job_completed'::text, 'job_failed'::text])))
);

CREATE TABLE public.webhook_secrets (
    sid bigint GENERATED ALWAYS AS IDENTITY,
    id text DEFAULT public.mint_entity_id('webhook_secret'::text) NOT NULL,
    account_id text NOT NULL,
    secret text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    revoked_at timestamp with time zone
);

CREATE TABLE public.workflow_apps (
    id text DEFAULT public.mint_entity_id('wfa'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    workflow_id text NOT NULL,
    name text NOT NULL,
    scopes text[] NOT NULL,
    created_by text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workflow_apps_name_check CHECK (((length(name) >= 1) AND (length(name) <= 80))),
    CONSTRAINT workflow_apps_scopes_check CHECK (((cardinality(scopes) BETWEEN 1 AND 4) AND (scopes <@ ARRAY['runs:submit'::text, 'runs:read'::text, 'runs:cancel'::text, 'outputs:read'::text])))
);

CREATE TABLE public.workflow_keys (
    id text DEFAULT public.mint_entity_id('wfk'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    workflow_id text NOT NULL,
    app_id text NOT NULL,
    key_hash text NOT NULL,
    prefix text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    created_by text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workflow_keys_key_hash_check CHECK ((length(key_hash) = 64))
);

CREATE TABLE public.workflow_run_review_decisions (
    run_id text NOT NULL,
    node_id text NOT NULL,
    run_revision bigint NOT NULL,
    approved boolean NOT NULL,
    decided_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    reviewed_by text NOT NULL,
    CONSTRAINT workflow_run_review_decisions_run_revision_check CHECK ((run_revision > 0))
);

CREATE TABLE public.workflow_run_review_requests (
    run_id text NOT NULL,
    node_id text NOT NULL,
    run_revision bigint NOT NULL,
    requested_at timestamp with time zone DEFAULT clock_timestamp() NOT NULL,
    CONSTRAINT workflow_run_review_requests_node_id_check CHECK ((node_id ~ '^[a-z][a-z0-9_]{0,47}$'::text)),
    CONSTRAINT workflow_run_review_requests_run_revision_check CHECK ((run_revision > 0))
);

CREATE TABLE public.workflow_runs (
    id text DEFAULT public.mint_entity_id('wfr'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    workflow_id text NOT NULL,
    actor_id text NOT NULL,
    version integer,
    draft_revision bigint NOT NULL,
    idempotency_digest text NOT NULL,
    intent_digest text NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL,
    revision bigint DEFAULT 1 NOT NULL,
    lease bigint DEFAULT 0 NOT NULL,
    graph jsonb NOT NULL,
    content bytea,
    next_at timestamp with time zone DEFAULT now() NOT NULL,
    deadline timestamp with time zone DEFAULT (now() + '00:30:00'::interval) NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    webhook_subscription_id text,
    budget_month_start timestamp with time zone,
    budget_reserved_usd_nanos bigint DEFAULT 0 NOT NULL,
    budget_remaining_usd_nanos bigint DEFAULT 0 NOT NULL,
    client_ref text,
    CONSTRAINT workflow_runs_check CHECK (((webhook_subscription_id IS NULL) OR (version IS NOT NULL))),
    CONSTRAINT workflow_runs_check1 CHECK (((budget_remaining_usd_nanos >= 0) AND (budget_remaining_usd_nanos <= budget_reserved_usd_nanos))),
    CONSTRAINT workflow_runs_check2 CHECK (((budget_month_start IS NOT NULL) OR (budget_reserved_usd_nanos = 0))),
    CONSTRAINT workflow_runs_client_ref_format CHECK (((client_ref IS NULL) OR (client_ref ~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,63}$'::text))),
    CONSTRAINT workflow_runs_draft_revision_check CHECK ((draft_revision > 0)),
    CONSTRAINT workflow_runs_idempotency_digest_check CHECK ((length(idempotency_digest) = 64)),
    CONSTRAINT workflow_runs_intent_digest_check CHECK ((length(intent_digest) = 64)),
    CONSTRAINT workflow_runs_status_check CHECK ((status = ANY (ARRAY['queued'::text, 'running'::text, 'reconciling'::text, 'succeeded'::text, 'failed'::text, 'canceled'::text, 'expired'::text]))),
    CONSTRAINT workflow_runs_version_check CHECK ((version > 0))
);

CREATE TABLE public.workflow_tool_artifacts (
    run_id text NOT NULL,
    node text NOT NULL,
    content_type text NOT NULL,
    sha256 text NOT NULL,
    ciphertext bytea,
    managed_key text,
    managed_size integer,
    CONSTRAINT workflow_tool_artifacts_ciphertext_check CHECK (((octet_length(ciphertext) >= 29) AND (octet_length(ciphertext) <= 33554460))),
    CONSTRAINT workflow_tool_artifacts_content_type_check CHECK (((length(content_type) >= 1) AND (length(content_type) <= 128))),
    CONSTRAINT workflow_tool_artifacts_managed_size_check CHECK (((managed_size >= 29) AND (managed_size <= 33554460))),
    CONSTRAINT workflow_tool_artifacts_node_check CHECK (((length(node) >= 1) AND (length(node) <= 48))),
    CONSTRAINT workflow_tool_artifacts_sha256_check CHECK ((sha256 ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT workflow_tool_artifacts_storage_check CHECK (((num_nonnulls(ciphertext, managed_key) = 1) AND ((managed_size IS NULL) = (managed_key IS NULL))))
);

CREATE TABLE public.workflow_uploads (
    id text DEFAULT public.mint_entity_id('wfu'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    workflow_id text NOT NULL,
    actor_id text NOT NULL,
    content_type text NOT NULL,
    sha256 text NOT NULL,
    size_bytes integer NOT NULL,
    ciphertext bytea NOT NULL,
    expires_at timestamp with time zone DEFAULT (now() + '01:00:00'::interval) NOT NULL,
    CONSTRAINT workflow_uploads_check CHECK ((octet_length(ciphertext) = (size_bytes + 28))),
    CONSTRAINT workflow_uploads_content_type_check CHECK (((length(content_type) >= 1) AND (length(content_type) <= 128))),
    CONSTRAINT workflow_uploads_sha256_check CHECK ((sha256 ~ '^[0-9a-f]{64}$'::text)),
    CONSTRAINT workflow_uploads_size_bytes_check CHECK (((size_bytes >= 1) AND (size_bytes <= 33554432)))
);

CREATE TABLE public.workflow_versions (
    account_id text NOT NULL,
    project_id text NOT NULL,
    workflow_id text NOT NULL,
    version integer NOT NULL,
    draft_revision bigint NOT NULL,
    graph jsonb NOT NULL,
    published_by text NOT NULL,
    published_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workflow_versions_draft_revision_check CHECK ((draft_revision > 0)),
    CONSTRAINT workflow_versions_version_check CHECK ((version > 0))
);

CREATE TABLE public.workflows (
    id text DEFAULT public.mint_entity_id('wf'::text) NOT NULL,
    account_id text NOT NULL,
    project_id text NOT NULL,
    title text NOT NULL,
    draft jsonb NOT NULL,
    revision bigint DEFAULT 1 NOT NULL,
    active_version integer,
    paused boolean DEFAULT false NOT NULL,
    created_by text NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT workflows_active_version_check CHECK ((active_version > 0)),
    CONSTRAINT workflows_revision_check CHECK ((revision > 0)),
    CONSTRAINT workflows_title_check CHECK (((length(title) >= 1) AND (length(title) <= 100)))
);

-- Partitions and sequence ownership

ALTER TABLE ONLY public.inbound_webhooks ATTACH PARTITION public.inbound_webhooks_default DEFAULT;

ALTER TABLE ONLY public.provider_calls ATTACH PARTITION public.provider_calls_default DEFAULT;

ALTER TABLE ONLY public.request_logs ATTACH PARTITION public.request_logs_default DEFAULT;

ALTER TABLE ONLY public.webhook_deliveries ATTACH PARTITION public.webhook_deliveries_default DEFAULT;

ALTER SEQUENCE public.gateway_queue_turn_seq OWNED BY public.gateway_queue_turns.turn;

ALTER TABLE ONLY public.gateway_queue_turns ALTER COLUMN turn SET DEFAULT nextval('public.gateway_queue_turn_seq'::regclass);

-- Gateway and account functions

CREATE FUNCTION public.advance_password_reset_generation() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog'
    AS $$
BEGIN
  NEW.password_reset_generation := OLD.password_reset_generation + 1;
  RETURN NEW;
END;
$$;

CREATE FUNCTION public.capture_gateway_content_removal() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO gateway_export_events
        (account_id, project_id, request_id, client_ref, event_type, occurred_at, data)
    VALUES
        (NEW.account_id, NEW.project_id, NEW.id, NEW.client_ref,
         'request.content_removed', NEW.content_removed_at, '{}'::jsonb)
    ON CONFLICT (request_id, event_type, observation_key) DO NOTHING;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.capture_gateway_request_export(request public.gateway_requests, kind text, happened_at timestamp with time zone) RETURNS void
    LANGUAGE sql
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
    INSERT INTO public.gateway_export_events
        (account_id, project_id, request_id, client_ref, event_type, observation_key, occurred_at, data)
    VALUES (
        request.account_id, request.project_id, request.id, request.client_ref, kind,
        CASE
            WHEN kind = 'request.requeued'
              OR (kind = 'request.dispatched' AND happened_at = request.provider_submit_started_at)
                THEN extract(epoch FROM happened_at)::text
            -- Keep the original first-event key for unconfirmed outcomes, including archived history.
            WHEN kind = 'request.outcome_unconfirmed' AND EXISTS (
                SELECT 1 FROM public.gateway_export_events first_event
                WHERE first_event.request_id = request.id AND first_event.event_type = kind
                  AND first_event.observation_key = '' AND first_event.occurred_at <> happened_at
            ) THEN extract(epoch FROM happened_at)::text
            ELSE ''
        END,
        happened_at,
        jsonb_build_object(
            'model', request.model, 'provider', request.provider, 'offer_id', request.offer_id,
            'adapter', request.adapter, 'estimated_usd_nanos', request.estimated_usd_nanos::text
        ) || CASE kind
            WHEN 'request.dispatched' THEN jsonb_build_object('dispatch_evidence', CASE
                WHEN request.adapter = 'mock' THEN 'mock_dispatch'
                WHEN happened_at = request.provider_submit_started_at THEN 'submission_authorized'
                ELSE 'legacy_dispatch'
            END)
            WHEN 'request.requeued' THEN jsonb_build_object('dispatch_after', request.dispatch_after)
            ELSE '{}'::jsonb
        END
    )
    ON CONFLICT (request_id, event_type, observation_key) DO NOTHING;
$$;

CREATE FUNCTION public.capture_gateway_request_export_trigger() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.accepted', NEW.created_at);
        RETURN NULL;
    END IF;
    IF NEW.provider_submit_started_at IS NOT NULL
        AND NEW.provider_submit_started_at IS DISTINCT FROM OLD.provider_submit_started_at THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.dispatched', NEW.provider_submit_started_at);
    ELSIF OLD.dispatched_at IS NULL AND NEW.dispatched_at IS NOT NULL AND (
        NEW.adapter = 'mock' OR (NEW.guarded_dispatch_at IS DISTINCT FROM NEW.dispatched_at
            AND num_nonnulls(NEW.provider_submit_started_at, NEW.connector_submit_started_at, NEW.billable_dispatch_at) = 0)
    ) THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.dispatched', NEW.dispatched_at);
    END IF;
    IF OLD.dispatched_at IS NOT NULL AND NEW.dispatched_at IS NULL
        AND num_nonnulls(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.uncertain_at) = 0
        AND (OLD.provider_submit_started_at >= OLD.dispatched_at
            OR (OLD.provider_submit_started_at IS NULL AND EXISTS (
                SELECT 1 FROM public.gateway_export_events e
                WHERE e.request_id = NEW.id AND e.event_type = 'request.dispatched' AND e.observation_key = ''
            ))) THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.requeued', clock_timestamp());
    END IF;
    IF OLD.succeeded_at IS NULL AND NEW.succeeded_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.succeeded', NEW.succeeded_at);
    END IF;
    IF OLD.canceled_at IS NULL AND NEW.canceled_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.canceled', NEW.canceled_at);
    END IF;
    IF OLD.failed_at IS NULL AND NEW.failed_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.failed', NEW.failed_at);
    END IF;
    IF OLD.uncertain_at IS NULL AND NEW.uncertain_at IS NOT NULL THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.outcome_unconfirmed', NEW.uncertain_at);
    ELSIF OLD.uncertain_at IS NOT NULL AND NEW.uncertain_at IS NULL
        AND NEW.dispatched_at IS NOT NULL
        AND num_nonnulls(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.content_removed_at) = 0 THEN
        PERFORM public.capture_gateway_request_export(NEW, 'request.recovered', clock_timestamp());
    END IF;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.capture_gateway_supplier_settlement() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO gateway_export_events (account_id, project_id, request_id, client_ref, event_type,
                                       observation_key, occurred_at, data)
    SELECT r.account_id, r.project_id, r.id, r.client_ref, 'usage.supplier_settled',
        NEW.revision::text, NEW.recorded_at, jsonb_build_object(
            'revision', NEW.revision,
            'amount_usd_nanos', NEW.amount_usd_nanos::text,
            'delta_usd_nanos', NEW.delta_usd_nanos::text,
            'provider', r.provider,
            'model', r.model
        )
    FROM gateway_requests r WHERE r.id = NEW.request_id;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.capture_gateway_usage_export(observation public.gateway_usage_observations) RETURNS void
    LANGUAGE sql
    AS $$
    INSERT INTO gateway_export_events
        (account_id, project_id, request_id, client_ref, event_type, observation_key, occurred_at, data)
    SELECT r.account_id, r.project_id, r.id, r.client_ref, 'usage.observed',
        observation.attempt_number::text || ':' || observation.source, observation.reported_at,
        jsonb_build_object(
            'attempt_number', observation.attempt_number,
            'source', observation.source,
            'amount_usd_nanos', observation.amount_usd_nanos::text,
            'output_count', observation.output_count,
            'input_tokens', observation.input_tokens,
            'output_tokens', observation.output_tokens,
            'model', r.model,
            'provider', r.provider,
            'upstream_handle', coalesce(p.upstream_handle, a.provider_handle),
            'reported_model', p.reported_model,
            'reported_provider', p.reported_provider
        ) || CASE WHEN observation.charge_unit IS NOT NULL THEN jsonb_build_object(
            'provider_charge', jsonb_build_object('unit', observation.charge_unit, 'quantity', observation.charge_quantity::text)
        ) ELSE '{}'::jsonb END
    FROM gateway_requests r
    LEFT JOIN gateway_provider_runs p ON p.request_id = r.id
    LEFT JOIN gateway_provider_attempts a ON a.account_id = r.account_id AND a.request_id = r.id
         AND a.attempt_number = observation.attempt_number
    WHERE r.account_id = observation.account_id AND r.id = observation.request_id
    ON CONFLICT (request_id, event_type, observation_key) DO NOTHING;
$$;

CREATE FUNCTION public.capture_gateway_usage_export_trigger() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM capture_gateway_usage_export(NEW);
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.enqueue_gateway_cost_reconciliation() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    changed boolean := false;
BEGIN
    IF NOT public.gateway_cost_trackable(NEW) THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        changed := ROW(OLD.succeeded_at, OLD.failed_at, OLD.canceled_at, OLD.uncertain_at,
                       OLD.provider_submit_started_at, OLD.billable_dispatch_at)
            IS DISTINCT FROM
                   ROW(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.uncertain_at,
                       NEW.provider_submit_started_at, NEW.billable_dispatch_at);
    END IF;

    INSERT INTO public.gateway_cost_reconciliation AS existing (request_id, request_sid)
        VALUES (NEW.id, NEW.sid)
    ON CONFLICT (request_id) DO UPDATE
        SET next_check_at = least(existing.next_check_at, excluded.next_check_at),
            lease_version = existing.lease_version + 1
        WHERE changed;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.enqueue_gateway_trace_broadcast() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog'
    AS $$
DECLARE
    terminal_time timestamptz := coalesce(NEW.succeeded_at, NEW.canceled_at, NEW.failed_at);
    terminal_type text := CASE
        WHEN NEW.succeeded_at IS NOT NULL THEN 'request.succeeded'
        WHEN NEW.canceled_at IS NOT NULL THEN 'request.canceled'
        ELSE 'request.failed'
    END;
BEGIN
    -- Select before writing the outbox so every terminal writer applies the same decision.
    INSERT INTO public.gateway_webhook_deliveries (id, request_id, subscription_id, format, event_type, occurred_at, payload)
    SELECT 'whd_' || substr(NEW.id, 5, 10) || suffix.value, NEW.id, s.id, 'otlp', terminal_type, terminal_time, ''
    FROM public.gateway_webhook_subscriptions s
    CROSS JOIN LATERAL (
        SELECT ('x' || substr(encode(sha256(convert_to(NEW.id || ':' || s.id, 'UTF8')), 'hex'), 1, 20))::bit(80) AS bits
    ) digest
    CROSS JOIN LATERAL (
        SELECT string_agg(substr('0123456789abcdefghjkmnpqrstvwxyz',
                   1 + substring(digest.bits from offset_bit for 5)::integer, 1), '' ORDER BY offset_bit) AS value
        FROM generate_series(1, 76, 5) AS indexes(offset_bit)
    ) suffix
    WHERE s.account_id = NEW.account_id AND s.project_id = NEW.project_id
      AND s.format = 'otlp' AND s.revoked_at IS NULL
      AND (s.client_ref IS NULL OR s.client_ref = NEW.client_ref)
      AND CASE s.sampling_basis_points
          WHEN 0 THEN false
          WHEN 10000 THEN true
          ELSE ('x' || substr(encode(sha256(convert_to(jsonb_build_array(
              'tokencraft-otlp-sampling-v1', s.id, NEW.account_id, NEW.project_id, NEW.client_ref,
              CASE WHEN NEW.chat_session_group_id IS NOT NULL THEN 'chat'
                   WHEN NEW.caller_trace_id IS NOT NULL THEN 'trace'
                   ELSE 'receipt' END,
              coalesce(NEW.chat_session_group_id, NEW.caller_trace_id, NEW.id)
          )::text, 'UTF8')), 'hex'), 1, 15))::bit(60)::bigint % 10000 < s.sampling_basis_points
      END
    ON CONFLICT (request_id, subscription_id) DO NOTHING;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.enqueue_gateway_webhook() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    event_id text := 'whd_' || substr(NEW.id, 5);
    terminal_time timestamptz := coalesce(NEW.succeeded_at, NEW.canceled_at, NEW.failed_at);
    terminal_status text := CASE
        WHEN NEW.succeeded_at IS NOT NULL THEN 'succeeded'
        WHEN NEW.canceled_at IS NOT NULL THEN 'canceled'
        ELSE 'failed'
    END;
    event_type text := 'request.' || terminal_status;
    terminal_sequence integer := CASE
        WHEN NEW.dispatched_at IS NULL THEN 2
        WHEN EXISTS (
            SELECT 1 FROM public.gateway_provider_callback_receipts c
            WHERE c.request_id = NEW.id AND c.recovered_from IS NOT NULL
        ) THEN 5
        ELSE 3
    END;
BEGIN
    INSERT INTO public.gateway_webhook_deliveries (id, request_id, event_type, occurred_at, payload)
    VALUES (event_id, NEW.id, event_type, terminal_time, jsonb_build_object(
        'id', event_id,
        'type', event_type,
        'schema_version', 1,
        'occurred_at', to_char(terminal_time AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
        'sequence', terminal_sequence,
        'data', jsonb_build_object(
            'request_id', NEW.id,
            'project_id', NEW.project_id,
            'status', terminal_status,
            'fetch_url', '/v1/requests/' || NEW.id
        ) || CASE WHEN NEW.client_ref IS NULL THEN '{}'::jsonb
                  ELSE jsonb_build_object('client_ref', NEW.client_ref) END
    )::text);
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.enqueue_workflow_webhook() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    event_id text := 'whd_' || substr(NEW.id, 5);
    event_type text := 'workflow.run.' || NEW.status;
BEGIN
    INSERT INTO gateway_webhook_deliveries (id, workflow_run_id, event_type, occurred_at, payload)
    VALUES (event_id, NEW.id, event_type, NEW.updated_at, jsonb_build_object(
        'id', event_id,
        'type', event_type,
        'schema_version', 1,
        'occurred_at', to_char(NEW.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
        'sequence', NEW.revision,
        'data', jsonb_build_object(
            'run_id', NEW.id,
            'workflow_id', NEW.workflow_id,
            'project_id', NEW.project_id,
            'workflow_version', NEW.version,
            'status', NEW.status,
            'fetch_url', format('/v1/projects/%s/workflow-endpoints/%s/runs/%s',
                NEW.project_id, NEW.workflow_id, NEW.id)
        ) || CASE WHEN NEW.client_ref IS NULL THEN '{}'::jsonb
                  ELSE jsonb_build_object('client_ref', NEW.client_ref) END
    )::text);
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.fail_pending_content_restore_objects() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    UPDATE public.gateway_content_restores
    SET state = 'failed'
    WHERE request_id = NEW.request_id AND state = 'pending';
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.forget_provider_workflow_frame() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM gateway_provider_workflow_frames WHERE request_id = NEW.request_id;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.gateway_admit_workflow_run(p_account text, p_project text, p_workflow text, p_id text, p_actor text, p_version integer, p_revision bigint, p_key text, p_intent text, p_graph jsonb, p_content bytea, p_app text, p_budget bigint, p_client_ref text, p_workflow_cap bigint, p_app_cap bigint) RETURNS TABLE(outcome text, receipt_id text, receipt_version integer, receipt_intent text, retry_after bigint)
    LANGUAGE plpgsql
    AS $$
DECLARE
    current_workflow record;
    prior_run record;
BEGIN
    -- Admission only reads configuration. Keep writers and other admissions
    -- serialized, while permitting foreign-key checks by existing runs.
    SELECT revision, active_version, paused INTO current_workflow FROM workflows
    WHERE account_id = p_account AND project_id = p_project AND id = p_workflow
    FOR NO KEY UPDATE;
    IF NOT FOUND THEN
        RETURN QUERY SELECT 'missing'::text, NULL::text, NULL::integer, NULL::text, NULL::bigint;
        RETURN;
    END IF;

    -- A separate statement observes a request that committed while we waited.
    SELECT id, version, intent_digest INTO prior_run FROM workflow_runs
    WHERE account_id = p_account AND project_id = p_project AND workflow_id = p_workflow
      AND actor_id = p_actor AND idempotency_digest = p_key;
    IF FOUND THEN
        RETURN QUERY SELECT 'replayed'::text, prior_run.id, prior_run.version, prior_run.intent_digest, NULL::bigint;
        RETURN;
    END IF;

    IF p_version IS NULL AND current_workflow.revision <> p_revision THEN
        outcome := 'draft_changed';
    ELSIF p_version IS NOT NULL AND current_workflow.paused THEN
        outcome := 'paused';
    ELSIF p_version IS NOT NULL AND current_workflow.active_version IS DISTINCT FROM p_version THEN
        outcome := 'release_changed';
    ELSE
        WITH capacity AS (
            SELECT count(*) AS workflow, count(*) FILTER (WHERE version IS NOT NULL AND actor_id = p_app) AS app
            FROM (
                SELECT version, actor_id FROM workflow_runs
                WHERE account_id = p_account AND project_id = p_project AND workflow_id = p_workflow
                  AND status IN ('queued', 'running', 'reconciling')
                LIMIT p_workflow_cap
            ) AS active
        )
        INSERT INTO workflow_runs (account_id, project_id, workflow_id, id, actor_id, version, draft_revision,
            idempotency_digest, intent_digest, graph, content, webhook_subscription_id,
            budget_month_start, budget_reserved_usd_nanos, budget_remaining_usd_nanos, client_ref)
        SELECT p_account, p_project, p_workflow, p_id, p_actor, p_version, p_revision, p_key, p_intent, p_graph,
            p_content, (SELECT id FROM gateway_webhook_subscriptions
                WHERE account_id = p_account AND project_id = p_project AND workflow_app_id = p_app
                  AND revoked_at IS NULL FOR SHARE),
            date_trunc('month', now(), 'UTC'), p_budget, p_budget, p_client_ref
        FROM capacity WHERE workflow < p_workflow_cap AND app < p_app_cap;
        IF FOUND THEN
            outcome := 'admitted';
            -- For billed runs the budget reservation must run before consuming
            -- quota, so the coordinator still performs that debit.
            IF p_budget = 0 THEN
                retry_after := gateway_consume_submission_credit(p_account);
            END IF;
        ELSE
            outcome := 'capacity';
        END IF;
    END IF;
    RETURN NEXT;
END;
$$;

CREATE FUNCTION public.gateway_admit_workflow_run_with_key(p_account text, p_project text, p_workflow text, p_id text, p_actor text, p_version integer, p_revision bigint, p_key text, p_intent text, p_graph jsonb, p_content bytea, p_app text, p_budget bigint, p_client_ref text, p_workflow_cap bigint, p_app_cap bigint, p_credential text, p_source text) RETURNS TABLE(outcome text, receipt_id text, receipt_version integer, receipt_intent text, retry_after bigint, key_expires_at timestamp with time zone, key_scopes text[], key_source_allowed boolean)
    LANGUAGE plpgsql
    AS $$
BEGIN
    SELECT admitted.outcome, admitted.receipt_id, admitted.receipt_version, admitted.receipt_intent,
           admitted.retry_after
    INTO STRICT outcome, receipt_id, receipt_version, receipt_intent, retry_after
    FROM gateway_admit_workflow_run(
        p_account, p_project, p_workflow, p_id, p_actor, p_version, p_revision, p_key, p_intent,
        p_graph, p_content, p_app, p_budget, p_client_ref, p_workflow_cap, p_app_cap
    ) AS admitted;

    IF outcome = 'admitted' AND p_budget = 0 AND p_credential IS NOT NULL THEN
        SELECT expires_at, scopes, source_allowed INTO key_expires_at, key_scopes, key_source_allowed
        FROM gateway_lock_workflow_credential(p_account, p_project, p_workflow, p_app, p_credential, p_source);
    END IF;
    RETURN NEXT;
END;
$$;

CREATE FUNCTION public.gateway_chat_content_availability(p_account text, p_project text, p_client text, p_request text) RETURNS text
    LANGUAGE sql STABLE
    AS $$
    SELECT CASE
        WHEN r.content_removed_at IS NOT NULL THEN 'removed'
        WHEN CASE WHEN r.succeeded_at IS NOT NULL THEN
            p.response_payload IS NULL OR p.result_expires_at IS NULL
                OR p.result_expires_at <= clock_timestamp()
        ELSE
            coalesce(r.failed_at, r.uncertain_at, r.canceled_at, 'infinity'::timestamptz)
                <= clock_timestamp() - interval '1 hour'
        END THEN 'expired'
        ELSE 'available'
    END
    FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
    WHERE r.id = p_request AND r.account_id = p_account AND r.project_id = p_project
      AND (p_client IS NULL OR r.client_ref = p_client)
      AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')
$$;

CREATE FUNCTION public.gateway_checkout_capture(p_topup text, p_processor text, p_merchant text, p_order text, p_payment text, p_cents bigint) RETURNS boolean
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $_$
DECLARE
    topup gateway_checkout_topups%ROWTYPE;
BEGIN
    SELECT * INTO STRICT topup FROM gateway_checkout_topups WHERE id = p_topup FOR UPDATE;
    IF topup.processor IS DISTINCT FROM p_processor OR topup.merchant IS DISTINCT FROM p_merchant
       OR topup.order_id IS NULL OR topup.order_id IS DISTINCT FROM p_order
       OR topup.amount_cents IS DISTINCT FROM p_cents OR p_payment IS NULL OR length(p_payment) NOT BETWEEN 1 AND 192 THEN
        RAISE EXCEPTION 'Payment evidence does not match the checkout';
    END IF;
    IF topup.credited_at IS NOT NULL THEN
        IF topup.payment_id IS DISTINCT FROM p_payment THEN
            RAISE EXCEPTION 'A different payment already funded the checkout';
        END IF;
        RETURN false;
    END IF;
    IF topup.processor = 'stripe_live' THEN
        IF p_order !~ '^cs_live_[a-zA-Z0-9_-]+$' OR p_payment !~ '^pi_[a-zA-Z0-9_-]+$'
           OR EXISTS (SELECT 1 FROM gateway_checkout_test_funding) THEN
            RAISE EXCEPTION 'Live Stripe settlement requires live evidence and a production journal';
        END IF;
    ELSE
        INSERT INTO gateway_checkout_test_funding VALUES (true) ON CONFLICT DO NOTHING;
    END IF;
    UPDATE gateway_checkout_topups
        SET payment_id = p_payment, credited_at = clock_timestamp() WHERE id = p_topup;
    PERFORM gateway_credit_grant(topup.account_id, 'checkout:' || topup.id, topup.amount_cents * 10000000);
    RETURN true;
END;
$_$;

CREATE FUNCTION public.gateway_checkout_hold_refund(p_topup text, p_account text) RETURNS text
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE
    topup gateway_checkout_topups%ROWTYPE;
    amount bigint;
BEGIN
    SELECT * INTO STRICT topup FROM gateway_checkout_topups
        WHERE id = p_topup AND account_id = p_account FOR UPDATE;
    IF topup.credited_at IS NULL THEN
        RETURN 'unpaid';
    END IF;
    IF topup.refund_status IS NOT NULL THEN
        RETURN topup.refund_status;
    END IF;
    amount := topup.amount_cents * 10000000;
    UPDATE gateway_credit_accounts SET reserved_usd_nanos = reserved_usd_nanos + amount
        WHERE account_id = topup.account_id AND posted_usd_nanos - reserved_usd_nanos >= amount;
    IF NOT FOUND THEN
        RETURN 'insufficient';
    END IF;
    UPDATE gateway_checkout_topups
        SET refund_status = 'pending', refund_requested_at = clock_timestamp(),
            refund_retry_at = clock_timestamp() + interval '15 seconds' WHERE id = p_topup;
    RETURN 'pending';
END;
$$;

CREATE FUNCTION public.gateway_checkout_lock_owner(p_account text, p_project text, p_user text, p_session text, p_version integer) RETURNS text
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    subject text;
    member_role text;
    expiration timestamptz;
BEGIN
    subject := public.gateway_checkout_lock_subject(p_account, p_user, p_version, false);
    IF subject <> 'authorized' THEN
        RETURN subject;
    END IF;
    SELECT role INTO member_role FROM public.account_members
        WHERE account_id = p_account AND user_id = p_user FOR SHARE;
    IF NOT FOUND THEN
        RETURN 'not_found';
    END IF;
    SELECT expires_at INTO expiration FROM public.sessions
        WHERE id = p_session AND user_id = p_user AND revoked_at IS NULL AND impersonator_user_id IS NULL
        FOR SHARE;
    IF expiration IS NULL OR expiration <= clock_timestamp() THEN
        RETURN 'unauthorized';
    END IF;
    IF member_role <> 'owner' OR
       NOT EXISTS (SELECT 1 FROM public.gateway_projects
           WHERE id = p_project AND account_id = p_account AND is_default) OR
       EXISTS (SELECT 1 FROM public.account_members WHERE account_id = p_account AND user_id <> p_user) THEN
        RETURN 'forbidden';
    END IF;
    RETURN 'authorized';
END;
$$;

CREATE FUNCTION public.gateway_checkout_lock_subject(p_account text, p_user text, p_version integer, p_write boolean) RETURNS text
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    version integer;
BEGIN
    SELECT session_version INTO version FROM public.users
        WHERE id = p_user AND deleted_at IS NULL FOR SHARE;
    IF version IS NULL OR version IS DISTINCT FROM p_version THEN
        RETURN 'unauthorized';
    END IF;
    IF p_write THEN
        -- Serialize purchase and refund admission with membership acceptance.
        PERFORM 1 FROM public.accounts
            WHERE id = p_account AND status = 'active' AND deleted_at IS NULL FOR NO KEY UPDATE;
    ELSE
        PERFORM 1 FROM public.accounts
            WHERE id = p_account AND status = 'active' AND deleted_at IS NULL FOR SHARE;
    END IF;
    IF NOT FOUND THEN
        RETURN 'not_found';
    END IF;
    RETURN 'authorized';
END;
$$;

CREATE FUNCTION public.gateway_checkout_observe_refund(p_topup text, p_refund text, p_status text) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE
    topup gateway_checkout_topups%ROWTYPE;
    amount bigint;
BEGIN
    SELECT * INTO STRICT topup FROM gateway_checkout_topups WHERE id = p_topup FOR UPDATE;
    IF topup.refund_status IS NULL OR p_refund IS NULL OR length(p_refund) NOT BETWEEN 1 AND 192
       OR p_status IS NULL OR p_status NOT IN ('pending', 'refunded', 'failed')
       OR (topup.refund_id IS NOT NULL AND topup.refund_id <> p_refund) THEN
        RAISE EXCEPTION 'Refund evidence does not match an open refund';
    END IF;
    IF topup.refund_status <> 'pending' THEN
        RETURN;
    END IF;
    IF p_status <> 'pending' THEN
        amount := topup.amount_cents * 10000000;
        UPDATE gateway_credit_accounts SET
            reserved_usd_nanos = reserved_usd_nanos - amount,
            posted_usd_nanos = posted_usd_nanos - CASE WHEN p_status = 'refunded' THEN amount ELSE 0 END
            WHERE account_id = topup.account_id;
        IF p_status = 'refunded' THEN
            INSERT INTO gateway_credit_postings (account_id, source_ref, amount_usd_nanos)
                VALUES (topup.account_id, 'checkout-refund:' || topup.id, -amount);
        END IF;
    END IF;
    UPDATE gateway_checkout_topups SET refund_id = p_refund, refund_status = p_status WHERE id = p_topup;
END;
$$;

CREATE FUNCTION public.gateway_claim_provider_runs(p_chat text[], p_connectors text[], p_recovery text[], p_limit integer) RETURNS TABLE(request_id text, adapter text, binding_digest text, upstream_model text, account_id text, project_id text, client_ref text, provider text, actor_id text, model text, admitting_key_id text, offer_id text, service_tier text, reasoning_effort text, reasoning_max_tokens text, chat_workload jsonb, effective_cost_max_estimate_usd_nanos bigint, zero_rated boolean, auto_code_max_estimate_usd_nanos bigint, auto_code_coding_benchmark jsonb, provider_batch_max_estimate_usd_nanos bigint, data_requirements jsonb, trace_id text, admission_span_id text, request_payload bytea, lease timestamp with time zone, fallback_requested boolean, credential_version integer)
    LANGUAGE plpgsql
    AS $$
DECLARE
    first_shard integer := floor(random() * 4)::integer;
    dispatch_shard integer;
    turn_lane text;
    candidate record;
    deferred_requests text[];
    deferred_scopes bigint[];
    deferred_projects text[];
    scan_at timestamptz;
    claim_at timestamptz;
    claimed boolean;
    leased integer := 0;
BEGIN
    IF NOT pg_try_advisory_xact_lock_shared(hashtext('gateway_queue_claim'), hashtext('provider_submit')) THEN
        RETURN;
    END IF;

    -- Search other partitions when the first is empty or contended. Keep
    -- batches in one partition to avoid holding turns across partitions.
    FOR shard_offset IN 0..3 LOOP
        dispatch_shard := (first_shard + shard_offset) % 4;
        turn_lane := 'provider_submit_' || dispatch_shard;
        FOR batch IN 1..least(coalesce(p_limit, 0), 4) LOOP
            deferred_requests := ARRAY[]::text[];
            deferred_scopes := ARRAY[]::bigint[];
            deferred_projects := ARRAY[]::text[];
            claimed := false;
            FOR probe IN 1..8 LOOP
                scan_at := clock_timestamp();
                WITH ready AS MATERIALIZED (
                    SELECT r.id, r.project_id, p.binding_digest, p.upstream_model,
                           scope.lock_key, coalesce(q.turn, 0) AS turn
                    FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
                    LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane = turn_lane
                    CROSS JOIN LATERAL (
                        SELECT CASE WHEN r.adapter = 'connector_queue' THEN
                            hashtextextended('gateway_queue_cooldown:' || jsonb_build_array(
                                r.account_id, r.project_id, p.binding_digest, p.upstream_model
                            )::text, 0)
                        END AS lock_key
                    ) scope
                    WHERE r.sid % 4 = dispatch_shard
                      AND r.adapter IN ('openai_compatible_chat', 'connector_queue')
                      AND ((r.adapter = 'openai_compatible_chat' AND p.binding_digest = ANY(p_chat::text[]))
                        OR (r.adapter = 'connector_queue' AND p.binding_digest = ANY(p_connectors::text[])))
                      AND r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
                      AND r.dispatch_after <= scan_at
                      AND r.dispatch_after > scan_at - interval '15 minutes'
                      AND r.created_at > scan_at - interval '15 minutes'
                      AND p.request_payload IS NOT NULL AND r.succeeded_at IS NULL AND r.uncertain_at IS NULL
                      AND (p.lease_until IS NULL OR p.lease_until <= scan_at)
                      AND r.id <> ALL(deferred_requests)
                      AND (cardinality(deferred_scopes::bigint[]) = 0 OR scope.lock_key IS NULL OR scope.lock_key <> ALL(deferred_scopes))
                      AND r.project_id <> ALL(deferred_projects::text[])
                      AND NOT EXISTS (
                        SELECT 1 FROM gateway_dispatch_controls control WHERE control.account_id = r.account_id
                          AND (control.pause_all OR r.provider = ANY(control.paused_providers))
                      )
                      AND NOT EXISTS (
                        SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = r.account_id
                          AND h.offer_id = coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id)
                          AND (h.project_id IS NULL OR h.project_id = r.project_id)
                          AND h.resume_at > scan_at
                      )
                      AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
                        SELECT 1 FROM gateway_queue_cooldowns c
                        WHERE c.account_id = r.account_id AND c.project_id = r.project_id
                          AND c.binding_digest = p.binding_digest AND c.upstream_model = p.upstream_model
                          AND c.available_after > scan_at
                      ))
                    ORDER BY coalesce(q.turn, 0), r.dispatch_after, r.sid
                    LIMIT 1
                  ), locked AS MATERIALIZED (
                    SELECT *, pg_try_advisory_xact_lock(
                      hashtextextended('gateway_provider_claim:' || turn_lane || ':' || ready.project_id, 0)) AS has_project
                    FROM ready
                  )
                  SELECT locked.*,
                      CASE WHEN has_project THEN
                          CASE WHEN lock_key IS NULL THEN true ELSE pg_try_advisory_xact_lock_shared(lock_key) END
                      ELSE false END AS unblocked
                  INTO candidate FROM locked;
                IF NOT FOUND THEN
                    EXIT;
                END IF;
                IF candidate.unblocked THEN
                    claim_at := clock_timestamp();
                    -- Lock the exact rows only after winning the project turn. Recheck the
                    -- live receipt and binding because an older claim or cancellation can race.
                    RETURN QUERY WITH reserved AS MATERIALIZED (
                        SELECT r.id
                        FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
                        WHERE r.id = candidate.id AND r.project_id = candidate.project_id
                          AND r.dispatched_at IS NULL
                          AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at) = 0
                          AND p.binding_digest = candidate.binding_digest AND p.upstream_model = candidate.upstream_model
                          AND (p.lease_until IS NULL OR p.lease_until <= claim_at)
                          AND r.dispatch_after <= claim_at
                        FOR UPDATE OF r, p SKIP LOCKED
                      ), started AS (
                        UPDATE gateway_requests r SET dispatched_at = claim_at,
                                                       guarded_dispatch_at = claim_at,
                                                       chat_submission_pending = (r.adapter = 'openai_compatible_chat')
                        FROM reserved, gateway_provider_runs p
                        WHERE r.id = reserved.id AND p.request_id = r.id AND p.request_payload IS NOT NULL
                          AND r.dispatch_after > claim_at - interval '15 minutes'
                          AND r.created_at > claim_at - interval '15 minutes'
                          AND coalesce((SELECT turn FROM gateway_queue_turns q
                                       WHERE q.project_id = r.project_id AND q.lane = turn_lane), 0) = candidate.turn
                          AND NOT EXISTS (
                            SELECT 1 FROM gateway_dispatch_controls control WHERE control.account_id = r.account_id
                              AND (control.pause_all OR r.provider = ANY(control.paused_providers))
                          )
                          AND NOT EXISTS (
                            SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = r.account_id
                              AND h.offer_id = coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id)
                              AND (h.project_id IS NULL OR h.project_id = r.project_id)
                              AND h.resume_at > claim_at
                          )
                          AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
                            SELECT 1 FROM gateway_queue_cooldowns c
                            WHERE c.account_id = r.account_id AND c.project_id = r.project_id
                              AND c.binding_digest = p.binding_digest AND c.upstream_model = p.upstream_model
                              AND c.available_after > claim_at
                          ))
                        RETURNING r.id, r.account_id, r.project_id, r.client_ref, r.provider, r.adapter, r.provider_credential_version,
                                  r.trace_id, r.admission_span_id, r.offer_id, r.actor_id, r.admitting_key_id, r.model,
                                  r.quote #>> '{input,service_tier}' AS service_tier,
                                  r.quote #>> '{input,reasoning_effort}' AS reasoning_effort,
                                  r.quote #>> '{input,reasoning_max_tokens}' AS reasoning_max_tokens,
                                  CASE WHEN r.adapter = 'openai_compatible_chat' THEN r.quote #> '{input,workload}' END AS chat_workload,
                                  CASE WHEN r.quote #>> '{provider_routing,sort}' = 'effective_cost'
                                      THEN r.estimated_usd_nanos END AS effective_cost_max_estimate_usd_nanos,
                                  coalesce(r.quote #>> '{input,model}' = 'zero-rated', false) AS zero_rated,
                                  CASE WHEN r.quote #>> '{input,model}' = 'auto-code'
                                      THEN r.estimated_usd_nanos END AS auto_code_max_estimate_usd_nanos,
                                  r.quote #> '{input,coding_benchmark}' AS auto_code_coding_benchmark,
                                  CASE WHEN r.quote #>> '{input,workload,operation}' = 'chat_batch'
                                      THEN r.estimated_usd_nanos END AS provider_batch_max_estimate_usd_nanos,
                                  coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false) AS fallback_requested,
                                  r.quote #> '{routing,data_requirements}' AS data_requirements
                      ), served AS (
                        INSERT INTO gateway_queue_turns (project_id, lane)
                        SELECT started.project_id, turn_lane FROM started
                        ON CONFLICT ON CONSTRAINT gateway_queue_turns_pkey DO UPDATE SET turn = excluded.turn
                      )
                      UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '40 seconds',
                          connector_recovery_enabled = started.adapter = 'connector_queue'
                              AND p.binding_digest = ANY(p_recovery::text[])
                      FROM started WHERE p.request_id = started.id
                      RETURNING p.request_id, started.adapter, p.binding_digest, p.upstream_model,
                                started.account_id, started.project_id,
                                started.client_ref,
                                started.provider,
                                started.actor_id, started.model,
                                started.admitting_key_id,
                                coalesce(p.route_retries->-1->'decision'->>'next_offer_id', started.offer_id),
                                started.service_tier,
                                started.reasoning_effort,
                                started.reasoning_max_tokens,
                                started.chat_workload,
                                started.effective_cost_max_estimate_usd_nanos,
                                started.zero_rated,
                                started.auto_code_max_estimate_usd_nanos,
                                started.auto_code_coding_benchmark,
                                started.provider_batch_max_estimate_usd_nanos,
                                started.data_requirements,
                                started.trace_id, started.admission_span_id,
                                p.request_payload, p.lease_until,
                                started.fallback_requested,
                                started.provider_credential_version;
                    IF FOUND THEN
                        leased := leased + 1;
                        claimed := true;
                        EXIT;
                    END IF;
                    deferred_requests := array_append(deferred_requests, candidate.id);
                ELSIF candidate.has_project AND candidate.lock_key IS NOT NULL THEN
                    deferred_scopes := array_append(deferred_scopes, candidate.lock_key);
                ELSE
                    deferred_projects := array_append(deferred_projects, candidate.project_id);
                END IF;
            END LOOP;
            IF NOT claimed THEN
                EXIT;
            END IF;
        END LOOP;
        IF leased > 0 THEN
            RETURN;
        END IF;
    END LOOP;
END;
$$;

CREATE FUNCTION public.gateway_consume_submission_credit(p_account_id text) RETURNS bigint
    LANGUAGE plpgsql
    AS $$
DECLARE
    bucket gateway_submission_limits%ROWTYPE;
    observed timestamptz;
    available bigint;
BEGIN
    INSERT INTO gateway_submission_limits (account_id) VALUES (p_account_id)
        ON CONFLICT DO NOTHING;
    SELECT * INTO STRICT bucket FROM gateway_submission_limits
        WHERE account_id = p_account_id FOR UPDATE;
    observed := greatest(clock_timestamp(), bucket.refilled_at);
    available := gateway_submission_credit(bucket.credit, bucket.requests_per_minute, observed - bucket.refilled_at);
    IF available < 60000000 THEN
        RETURN ceil((60000000 - available)::numeric / (bucket.requests_per_minute::bigint * 1000000))::bigint;
    END IF;

    UPDATE gateway_submission_limits SET credit = available - 60000000, refilled_at = observed
        WHERE account_id = p_account_id;
    RETURN 0;
END;
$$;

CREATE FUNCTION public.gateway_cost_recheck_after_settlement() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE public.gateway_cost_reconciliation
        SET next_check_at = least(next_check_at, clock_timestamp()),
            lease_version = lease_version + 1
        WHERE request_id = NEW.request_id;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.gateway_cost_trackable(request public.gateway_requests) RETURNS boolean
    LANGUAGE sql STABLE
    AS $_$
    SELECT ($1).adapter <> 'mock'
        AND num_nonnulls(($1).succeeded_at, ($1).failed_at, ($1).canceled_at, ($1).uncertain_at) > 0
        AND (
            ($1).provider_submit_started_at IS NOT NULL
            OR ($1).billable_dispatch_at IS NOT NULL
            OR (($1).dispatched_at IS NOT NULL
                AND ($1).guarded_dispatch_at IS DISTINCT FROM ($1).dispatched_at)
            OR EXISTS (SELECT 1 FROM public.gateway_provider_runs
                WHERE request_id = ($1).id AND accepted_at IS NOT NULL)
        );
$_$;

CREATE FUNCTION public.gateway_craft_wallet_guard_claim() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM gateway_craft_wallet_jobs WHERE request_id = NEW.id
        AND (state <> 'held' OR amount_usd_units IS DISTINCT FROM
            public.gateway_craft_wallet_quote_units(NEW.quote, NEW.estimated_usd_nanos))) THEN
        RAISE EXCEPTION 'Shared wallet dispatch requires a confirmed funding hold';
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.gateway_craft_wallet_quote_units(quote jsonb, estimate_nanos bigint) RETURNS numeric
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    SET search_path TO 'pg_catalog'
    AS $_$
    SELECT CASE
        WHEN quote #> '{funding,managed_wallet_amount_usd_units}' IS NULL
            THEN estimate_nanos::numeric * 1000000000000000
        WHEN jsonb_typeof(quote #> '{funding,managed_wallet_amount_usd_units}') = 'string'
            AND (quote #>> '{funding,managed_wallet_amount_usd_units}') ~ '^[1-9][0-9]{0,37}$'
            THEN (quote #>> '{funding,managed_wallet_amount_usd_units}')::numeric
    END
$_$;

CREATE FUNCTION public.gateway_credit_grant(p_account text, p_source text, p_amount bigint) RETURNS boolean
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE
    existing gateway_credit_postings%ROWTYPE;
BEGIN
    IF p_amount IS NULL OR p_amount <= 0 OR p_source IS NULL OR length(p_source) NOT BETWEEN 1 AND 128
        OR p_source LIKE 'inference:%' OR NOT EXISTS (
            SELECT 1 FROM accounts WHERE id = p_account AND deleted_at IS NULL AND status = 'active'
        ) THEN
        RAISE EXCEPTION 'Invalid credit grant';
    END IF;
    INSERT INTO gateway_credit_accounts (account_id) VALUES (p_account) ON CONFLICT DO NOTHING;
    PERFORM 1 FROM gateway_credit_accounts WHERE account_id = p_account FOR UPDATE;
    INSERT INTO gateway_credit_postings (account_id, source_ref, amount_usd_nanos)
        VALUES (p_account, p_source, p_amount)
        ON CONFLICT (source_ref) DO NOTHING;
    IF NOT FOUND THEN
        SELECT * INTO STRICT existing FROM gateway_credit_postings WHERE source_ref = p_source;
        IF existing.account_id <> p_account OR existing.amount_usd_nanos <> p_amount THEN
            RAISE EXCEPTION 'Credit grant reference already has a different account or amount';
        END IF;
        RETURN false;
    END IF;
    UPDATE gateway_credit_accounts SET posted_usd_nanos = posted_usd_nanos + p_amount
        WHERE account_id = p_account;
    RETURN true;
END;
$$;

CREATE FUNCTION public.gateway_credit_guard_provider_send() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM gateway_craft_wallet_jobs WHERE request_id = NEW.id) THEN
        IF NOT EXISTS (
            SELECT 1 FROM gateway_craft_wallet_jobs
            WHERE request_id = NEW.id AND state = 'held' AND amount_usd_units = public.gateway_craft_wallet_quote_units(NEW.quote, NEW.estimated_usd_nanos)
                AND (NEW.quote ->> 'currency') = 'USD'
        ) THEN
            RAISE EXCEPTION 'Shared wallet dispatch requires a confirmed funding hold';
        END IF;
    ELSIF NOT EXISTS (
        SELECT 1 FROM gateway_credit_holds h
        WHERE h.request_id = NEW.id AND h.account_id = NEW.account_id AND h.project_id = NEW.project_id
          AND h.offer_id = NEW.offer_id AND h.price_revision = (NEW.quote ->> 'catalog_revision')
          AND h.currency = (NEW.quote ->> 'currency')
          AND h.amount_usd_nanos = NEW.estimated_usd_nanos AND h.status = 'held'
    ) THEN
        RAISE EXCEPTION 'Managed provider send requires an active credit hold';
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.gateway_credit_reserve(p_request text) RETURNS text
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE
    intent gateway_requests%ROWTYPE;
    amount bigint;
BEGIN
    IF (SELECT paused FROM gateway_credit_admission_control WHERE singleton FOR SHARE) IS DISTINCT FROM false THEN
        RETURN 'paused';
    END IF;
    SELECT * INTO STRICT intent FROM gateway_requests WHERE id = p_request FOR UPDATE;
    amount := (intent.quote #>> '{funding,managed_wallet_estimate_usd_nanos}')::bigint;
    IF intent.quote #>> '{funding,mode}' IS DISTINCT FROM 'managed_credits'
        OR intent.quote ->> 'currency' IS DISTINCT FROM 'USD'
        OR amount IS NULL OR amount <= 0 OR amount <> intent.estimated_usd_nanos
        OR intent.dispatched_at IS NOT NULL
        OR num_nonnulls(intent.succeeded_at, intent.failed_at, intent.canceled_at, intent.uncertain_at) > 0 THEN
        RAISE EXCEPTION 'Invalid managed credit reservation';
    END IF;
    UPDATE gateway_credit_accounts SET reserved_usd_nanos = reserved_usd_nanos + amount
        WHERE account_id = intent.account_id AND posted_usd_nanos - reserved_usd_nanos >= amount;
    IF NOT FOUND THEN
        RETURN 'insufficient';
    END IF;
    INSERT INTO gateway_credit_holds (request_id, account_id, project_id, offer_id, price_revision, currency, amount_usd_nanos)
        VALUES (intent.id, intent.account_id, intent.project_id, intent.offer_id,
            intent.quote ->> 'catalog_revision', 'USD', amount);
    RETURN 'reserved';
END;
$$;

CREATE FUNCTION public.gateway_credit_settle_terminal() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE
    held gateway_credit_holds%ROWTYPE;
    charged bigint;
BEGIN
    UPDATE gateway_credit_holds
        SET status = CASE WHEN NEW.succeeded_at IS NULL THEN 'released' ELSE 'captured' END,
            resolved_at = clock_timestamp()
        WHERE request_id = NEW.id AND status = 'held'
        RETURNING * INTO held;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    -- This fixed-price offer bills for a durable successful result. Both the
    -- result and the debit roll back if the worker's transaction fails.
    charged := CASE WHEN NEW.succeeded_at IS NOT NULL THEN held.amount_usd_nanos ELSE 0 END;
    UPDATE gateway_credit_accounts
        SET reserved_usd_nanos = reserved_usd_nanos - held.amount_usd_nanos,
            posted_usd_nanos = posted_usd_nanos - charged
        WHERE account_id = held.account_id;
    IF charged > 0 THEN
        INSERT INTO gateway_credit_postings (account_id, source_ref, request_id, amount_usd_nanos)
            VALUES (held.account_id, 'inference:' || held.request_id, held.request_id, -charged);
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.gateway_increase_submission_limit(p_account_id text, p_user_id text, p_expected integer, p_requested integer) RETURNS text
    LANGUAGE plpgsql
    AS $$
DECLARE
    bucket gateway_submission_limits%ROWTYPE;
    observed timestamptz;
    next_rpm integer;
BEGIN
    next_rpm := gateway_next_submission_limit(p_expected);
    IF next_rpm IS NULL OR p_requested IS DISTINCT FROM next_rpm THEN
        RETURN 'invalid_tier';
    END IF;
    INSERT INTO gateway_submission_limits (account_id) VALUES (p_account_id)
        ON CONFLICT DO NOTHING;
    SELECT * INTO STRICT bucket FROM gateway_submission_limits
        WHERE account_id = p_account_id FOR UPDATE;
    IF bucket.operator_locked THEN
        RETURN 'operator_managed';
    END IF;
    IF bucket.requests_per_minute = p_requested AND EXISTS (
        SELECT 1 FROM gateway_submission_limit_increases
        WHERE account_id = p_account_id AND approved_at = bucket.last_increase_at
          AND previous_requests_per_minute = p_expected AND requests_per_minute = p_requested
    ) THEN
        RETURN 'approved';
    END IF;
    IF bucket.requests_per_minute <> p_expected THEN
        RETURN 'stale';
    END IF;
    observed := greatest(clock_timestamp(), bucket.refilled_at);
    IF bucket.last_increase_at + interval '24 hours' > observed THEN
        RETURN 'cooldown';
    END IF;

    UPDATE gateway_submission_limits
        SET credit = gateway_submission_credit(bucket.credit, bucket.requests_per_minute, observed - bucket.refilled_at),
            refilled_at = observed, requests_per_minute = p_requested, last_increase_at = observed
        WHERE account_id = p_account_id;
    INSERT INTO gateway_submission_limit_increases
        VALUES (p_account_id, observed, p_user_id, p_expected, p_requested);
    RETURN 'approved';
END;
$$;

CREATE FUNCTION public.gateway_key_lifetime_permits(maximum_days integer, issued_at timestamp with time zone, expires_at timestamp with time zone) RETURNS boolean
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    SET search_path TO 'pg_catalog'
    AS $$
    SELECT maximum_days IS NULL
        OR (expires_at IS NOT NULL AND expires_at - issued_at <= maximum_days * interval '24 hours')
$$;

CREATE FUNCTION public.gateway_limit_new_key_lifetime() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog'
    AS $$
DECLARE
    maximum_days integer;
BEGIN
    SELECT gateway_key_lifetime_days INTO maximum_days
    FROM public.accounts WHERE id = NEW.account_id FOR SHARE;
    IF maximum_days IS NOT NULL THEN
        NEW.expires_at := least(NEW.expires_at, NEW.created_at + maximum_days * interval '24 hours');
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.gateway_lock_project_credential(p_key text, p_account text, p_project text, p_principal text, p_client text, p_permission text, p_source text, p_consume boolean) RETURNS TABLE(expires_at timestamp with time zone, source_allowed boolean, retry_after bigint)
    LANGUAGE plpgsql
    AS $$
DECLARE
    delay_seconds bigint;
BEGIN
    IF p_consume THEN
        delay_seconds := gateway_consume_submission_credit(p_account);
    END IF;
    RETURN QUERY
        SELECT k.expires_at,
               cardinality(a.gateway_key_networks) = 0 OR
                   coalesce(p_source::inet <<= ANY(a.gateway_key_networks), false),
               delay_seconds
        FROM gateway_project_keys k JOIN gateway_service_principals p
          ON (p.account_id, p.project_id, p.id) = (k.account_id, k.project_id, k.principal_id)
        JOIN accounts a ON a.id = k.account_id
        WHERE k.id = p_key AND k.account_id = p_account AND k.project_id = p_project
          AND k.principal_id = p_principal AND k.revoked_at IS NULL AND p.revoked_at IS NULL
          AND public.gateway_key_lifetime_permits(a.gateway_key_lifetime_days, k.created_at, k.expires_at)
          AND p_permission = ANY(p.scopes) AND p.client_ref IS NOT DISTINCT FROM p_client
        FOR SHARE OF k, p;
END;
$$;

CREATE FUNCTION public.gateway_lock_workflow_credential(p_account text, p_project text, p_workflow text, p_app text, p_key text, p_source text) RETURNS TABLE(expires_at timestamp with time zone, scopes text[], source_allowed boolean)
    LANGUAGE sql
    AS $$
    SELECT k.expires_at, a.scopes,
           cardinality(ac.gateway_key_networks) = 0 OR
               coalesce(p_source::inet <<= ANY(ac.gateway_key_networks), false)
    FROM workflow_keys k JOIN workflow_apps a ON (a.account_id, a.project_id, a.workflow_id, a.id)
      = (k.account_id, k.project_id, k.workflow_id, k.app_id)
    JOIN accounts ac ON ac.id = k.account_id
    WHERE k.account_id = p_account AND k.project_id = p_project AND k.workflow_id = p_workflow
      AND k.app_id = p_app AND k.id = p_key AND k.revoked_at IS NULL
    FOR SHARE OF k, a
$$;

CREATE FUNCTION public.gateway_next_submission_limit(rpm integer) RETURNS integer
    LANGUAGE sql IMMUTABLE STRICT
    AS $$
    SELECT CASE rpm WHEN 120 THEN 240 WHEN 240 THEN 480 WHEN 480 THEN 600 END
$$;

CREATE FUNCTION public.gateway_prepare_project_request(p_account text, p_project text, p_actor text, p_digest text, p_client text) RETURNS TABLE(account_active boolean, paused boolean, receipt_id text, receipt_intent text, receipt_trace_id text, receipt_model text, receipt_compression jsonb, receipt_clipping jsonb)
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended(
        'gateway_request_admission:' || jsonb_build_array(p_account, p_project, p_actor, p_digest)::text, 0));
    PERFORM 1 FROM public.accounts
    WHERE id = p_account AND status = 'active' AND deleted_at IS NULL FOR SHARE;
    account_active := FOUND;
    IF NOT account_active THEN
        RETURN NEXT;
        RETURN;
    END IF;

    SELECT r.id, r.intent_digest, r.trace_id, r.quote->>'resolved_model',
           r.quote->'context_compression', r.quote->'tool_result_clipping'
    INTO receipt_id, receipt_intent, receipt_trace_id, receipt_model, receipt_compression, receipt_clipping
    FROM public.gateway_requests r
    WHERE (r.account_id, r.project_id, r.actor_id, r.idempotency_digest) = (p_account, p_project, p_actor, p_digest)
      AND (p_client IS NULL OR r.client_ref = p_client);
    IF NOT FOUND THEN
        LOCK TABLE public.gateway_admission_control IN ACCESS SHARE MODE;
        SELECT c.paused INTO STRICT paused FROM public.gateway_admission_control c WHERE c.singleton;
    END IF;
    RETURN NEXT;
END;
$$;

CREATE FUNCTION public.gateway_provider_work_sample(capacity jsonb, providers text[] DEFAULT NULL::text[], scope_account text DEFAULT NULL::text, scope_project text DEFAULT NULL::text) RETURNS TABLE(lane text, eligible bigint, oldest_seconds numeric)
    LANGUAGE sql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
WITH configured AS MATERIALIZED (
    SELECT now() AS sampled_at,
           ARRAY(SELECT jsonb_array_elements_text(capacity->'local')) AS local_bindings,
           ARRAY(SELECT jsonb_array_elements_text(capacity->'connector')) AS submit_bindings,
           ARRAY(SELECT jsonb_array_elements_text(capacity->'poll')) AS poll_bindings,
           ARRAY(SELECT jsonb_array_elements_text(capacity->'lookup')) AS lookup_bindings
), submissions AS (
    SELECT r.dispatch_after AS eligible_at
    FROM public.gateway_requests r
    JOIN public.gateway_provider_runs p ON p.request_id = r.id
    CROSS JOIN configured c
    WHERE ((r.adapter = 'openai_compatible_chat' AND p.binding_digest = ANY(c.local_bindings))
        OR (r.adapter = 'connector_queue' AND p.binding_digest = ANY(c.submit_bindings)))
      AND (providers IS NULL OR r.provider = ANY(providers))
      AND (scope_account IS NULL OR r.account_id = scope_account)
      AND (scope_project IS NULL OR r.project_id = scope_project)
      AND r.dispatched_at IS NULL AND r.failed_at IS NULL AND r.canceled_at IS NULL
      AND r.uncertain_at IS NULL AND (p.lease_until IS NULL OR p.lease_until <= c.sampled_at)
      AND r.dispatch_after <= c.sampled_at AND r.dispatch_after > c.sampled_at - interval '15 minutes'
      AND r.created_at > c.sampled_at - interval '15 minutes'
      AND p.request_payload IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM public.gateway_dispatch_controls d
          WHERE d.account_id = r.account_id AND (d.pause_all OR r.provider = ANY(d.paused_providers))
      )
      AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
          SELECT 1 FROM public.gateway_queue_cooldowns q
          WHERE q.account_id = r.account_id AND q.project_id = r.project_id
            AND q.binding_digest = p.binding_digest AND q.upstream_model = p.upstream_model
            AND q.available_after > c.sampled_at
      ))
    ORDER BY eligible_at, r.sid
    LIMIT 256
), polls AS (
    SELECT greatest(p.poll_after, p.poll_retry_after, p.lease_until) AS eligible_at
    FROM public.gateway_provider_runs p
    JOIN public.gateway_requests r ON r.id = p.request_id
    CROSS JOIN configured c
    WHERE r.adapter = 'connector_queue' AND p.binding_digest = ANY(c.poll_bindings)
      AND p.poll_after IS NOT NULL
      AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= c.sampled_at
      AND p.poll_deadline > c.sampled_at
      AND (providers IS NULL OR r.provider = ANY(providers))
      AND (scope_account IS NULL OR r.account_id = scope_account)
      AND (scope_project IS NULL OR r.project_id = scope_project)
      AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
      AND (r.uncertain_at IS NULL OR p.recheck_requested_at IS NOT NULL)
    ORDER BY eligible_at, r.sid
    LIMIT 256
), lookups AS (
    SELECT coalesce(h.next_lookup_at, r.uncertain_at) AS eligible_at
    FROM public.gateway_requests r
    JOIN public.gateway_provider_runs p ON p.request_id = r.id
    LEFT JOIN public.gateway_connector_completions h ON h.request_id = r.id
    CROSS JOIN configured c
    WHERE r.adapter = 'connector_queue' AND p.binding_digest = ANY(c.lookup_bindings)
      AND (providers IS NULL OR r.provider = ANY(providers))
      AND (scope_account IS NULL OR r.account_id = scope_account)
      AND (scope_project IS NULL OR r.project_id = scope_project)
      AND p.receipt_lookup_anchor > c.sampled_at - interval '15 minutes'
      AND r.uncertain_at > c.sampled_at - interval '15 minutes'
      AND (h.next_lookup_at IS NULL OR h.next_lookup_at <= c.sampled_at)
      AND p.upstream_handle IS NULL
      AND p.error_code IN ('connector_submission_unconfirmed', 'submission_interrupted')
      AND r.dispatched_at > c.sampled_at - interval '15 minutes'
      AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.content_removed_at) = 0
    ORDER BY eligible_at, r.id
    LIMIT 256
)
SELECT 'submit', count(*), extract(epoch FROM now() - min(eligible_at)) FROM submissions
UNION ALL
SELECT 'poll', count(*), extract(epoch FROM now() - min(eligible_at)) FROM polls
UNION ALL
SELECT 'lookup', count(*), extract(epoch FROM now() - min(eligible_at)) FROM lookups;
$$;

CREATE FUNCTION public.gateway_redact_request_metadata() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog'
    AS $$
BEGIN
    DELETE FROM public.gateway_request_metadata WHERE request_id = NEW.id;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.gateway_redact_response_context() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'public'
    AS $$
BEGIN
    DELETE FROM public.gateway_response_context WHERE request_id = NEW.id;
    RETURN NULL;
END
$$;

CREATE FUNCTION public.gateway_request_can_cancel(request public.gateway_requests) RETURNS boolean
    LANGUAGE sql STABLE
    AS $_$
    SELECT num_nonnulls(($1).succeeded_at, ($1).canceled_at, ($1).failed_at, ($1).uncertain_at) = 0
      AND ($1).billable_dispatch_at IS NULL
      -- Guard dispatch when a worker omits the billable boundary.
      AND (($1).dispatched_at IS NULL OR ($1).adapter = 'mock' OR ($1).estimated_usd_nanos = 0
           OR ($1).guarded_dispatch_at IS NOT DISTINCT FROM ($1).dispatched_at)
      AND (($1).adapter = 'mock' OR NOT EXISTS (
            SELECT 1 FROM gateway_usage_observations observation
            WHERE (observation.account_id, observation.request_id) = (($1).account_id, ($1).id)
              AND (observation.amount_usd_nanos > 0 OR observation.charge_quantity > 0)
              AND observation.source <> 'mock_provider'
      ))
$_$;

CREATE FUNCTION public.gateway_submission_credit(previous bigint, rpm integer, elapsed interval) RETURNS bigint
    LANGUAGE sql IMMUTABLE STRICT
    AS $$
    SELECT least((rpm / 6)::bigint * 60000000,
        previous + floor(greatest(0, least(10, extract(epoch FROM elapsed))) * 1000000)::bigint * rpm)
$$;

CREATE FUNCTION public.gateway_submission_limit(p_account_id text) RETURNS TABLE(requests_per_minute integer, burst integer, next_self_service_limit integer, next_self_service_at timestamp with time zone, operator_managed boolean)
    LANGUAGE sql STABLE
    AS $$
    SELECT rpm, rpm / 6, next_rpm,
        CASE WHEN next_rpm IS NOT NULL THEN last_increase_at + interval '24 hours' END,
        managed
    FROM (
        SELECT coalesce(l.requests_per_minute, 120) AS rpm, l.last_increase_at,
            coalesce(l.operator_locked, false) AS managed,
            CASE WHEN NOT coalesce(l.operator_locked, false)
                THEN gateway_next_submission_limit(coalesce(l.requests_per_minute, 120)) END AS next_rpm
        FROM accounts a LEFT JOIN gateway_submission_limits l ON l.account_id = a.id
        WHERE a.id = p_account_id
    ) effective_limit
$$;

CREATE FUNCTION public.gateway_supplier_settlement_mode(request public.gateway_requests) RETURNS text
    LANGUAGE sql STABLE STRICT
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $_$
    SELECT CASE
        WHEN ($1).adapter = 'mock'
            OR ($1).quote #>> '{funding,mode}' = 'provider_account'
            OR num_nonnulls(($1).succeeded_at, ($1).failed_at, ($1).canceled_at, ($1).uncertain_at) = 0
            THEN 'ineligible'
        WHEN ($1).provider_submit_started_at IS NOT NULL
            OR ($1).connector_submit_started_at IS NOT NULL
            OR ($1).billable_dispatch_at IS NOT NULL
            OR ($1).succeeded_at IS NOT NULL
            -- Older workers did not distinguish a claim from submission authorization.
            OR (($1).dispatched_at IS NOT NULL AND ($1).guarded_dispatch_at IS DISTINCT FROM ($1).dispatched_at)
            OR EXISTS (
                SELECT 1 FROM public.gateway_provider_runs p WHERE p.request_id = ($1).id
                  AND (num_nonnulls(p.accepted_at, p.upstream_handle, p.result_observed_at, p.stream_started_at) > 0
                       OR p.route_retries <> '[]'::jsonb OR p.compute_attempts <> '[]'::jsonb)
            )
            OR EXISTS (
                SELECT 1 FROM public.gateway_usage_observations u
                WHERE (u.account_id, u.request_id) = (($1).account_id, ($1).id) AND u.source <> 'mock_provider'
            )
            THEN 'eligible'
        ELSE 'reversal_only'
    END
$_$;

CREATE FUNCTION public.gateway_webhook_close_at(available_at timestamp with time zone, deadline_at timestamp with time zone, tries integer) RETURNS timestamp with time zone
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN GREATEST(available_at, CASE WHEN (tries >= 6) THEN available_at ELSE deadline_at END);

CREATE FUNCTION public.protect_gateway_supplier_settlement() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    RAISE EXCEPTION 'supplier settlements are append-only' USING ERRCODE = '55000';
END;
$$;

CREATE FUNCTION public.publish_gateway_export_events(batch_size integer, only_project text) RETURNS integer
    LANGUAGE plpgsql
    SET plan_cache_mode TO 'force_custom_plan'
    AS $$
DECLARE
    scope_account text;
    published integer;
BEGIN
    IF only_project IS NOT NULL THEN
        SELECT account_id INTO scope_account FROM public.gateway_projects WHERE id = only_project;
        IF NOT FOUND THEN
            RETURN 0;
        END IF;
    END IF;

    -- A project lock serializes sequence assignment and scheduling for that
    -- project. NO KEY UPDATE is compatible with FK checks on new events.
    -- Also lock each pending row so its predicate is rechecked if another
    -- publisher committed after this statement took its snapshot.
    WITH ready AS (
        SELECT e.id, e.sid, e.account_id, e.project_id
        FROM public.gateway_export_events e
        JOIN public.gateway_projects p ON p.id = e.project_id AND p.account_id = e.account_id
        WHERE e.published_seq IS NULL
          AND (only_project IS NULL OR (e.account_id = scope_account AND e.project_id = only_project))
        ORDER BY e.sid LIMIT batch_size
        FOR NO KEY UPDATE OF p SKIP LOCKED
        FOR UPDATE OF e SKIP LOCKED
    ), increments AS (
        SELECT account_id, project_id, count(*) AS size FROM ready GROUP BY account_id, project_id
    ), heads AS (
        INSERT INTO public.gateway_export_heads (account_id, project_id, watermark)
        SELECT account_id, project_id, size FROM increments
        ON CONFLICT (account_id, project_id)
        DO UPDATE SET watermark = gateway_export_heads.watermark + EXCLUDED.watermark
        RETURNING account_id, project_id, watermark
    ), numbered AS (
        SELECT id, account_id, project_id, row_number() OVER (PARTITION BY account_id, project_id ORDER BY sid) AS row_position
        FROM ready
    )
    UPDATE public.gateway_export_events e SET published_seq = h.watermark - i.size + n.row_position
    FROM numbered n
    JOIN increments i USING (account_id, project_id)
    JOIN heads h USING (account_id, project_id)
    WHERE e.id = n.id;
    GET DIAGNOSTICS published = ROW_COUNT;
    RETURN published;
END;
$$;

CREATE FUNCTION public.release_gateway_artifact_object() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF OLD.bucket_key IS NOT DISTINCT FROM NEW.bucket_key THEN
            RETURN NULL;
        END IF;
    END IF;
    UPDATE gateway_artifact_objects SET cleanup_at = statement_timestamp()
    WHERE object_key = OLD.bucket_key AND cleanup_at IS NULL;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.release_gateway_managed_file() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE gateway_managed_files SET cleanup_at = statement_timestamp()
    WHERE object_key = OLD.managed_key AND cleanup_at IS NULL;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.remove_gateway_chat_history_input() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    DELETE FROM public.gateway_content_restores WHERE request_id = NEW.id;
    UPDATE public.gateway_content_history
    SET input = NULL,
        -- Keep purge workers from deleting keys that need a storage fence.
        retry_at = CASE
            WHEN archive_uploads <> 0 THEN 'infinity'::timestamptz
            WHEN digest IS NOT NULL AND retry_at > clock_timestamp() THEN retry_at
        END,
        fenced_purge_at = CASE WHEN archive_uploads <> 0 THEN
            greatest(NEW.content_removed_at, CASE WHEN digest IS NOT NULL THEN retry_at END)
        END,
        purge_requested_at = NEW.content_removed_at
    WHERE request_id = NEW.id;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.schedule_gateway_chat_delta_cleanup() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    finished_at timestamptz;
    oldest_delta timestamptz;
    eligible_at timestamptz;
BEGIN
    IF NEW.succeeded_at IS NULL THEN
        finished_at := coalesce(NEW.failed_at, NEW.uncertain_at, NEW.canceled_at);
    END IF;
    IF finished_at IS NOT NULL THEN
        SELECT min(stored_at) INTO oldest_delta FROM public.gateway_chat_deltas WHERE request_id = NEW.id;
        IF oldest_delta IS NOT NULL THEN
            eligible_at := greatest(finished_at, oldest_delta) + interval '1 hour';
        END IF;
    END IF;

    UPDATE public.gateway_provider_runs SET stream_cleanup_at = eligible_at
    WHERE request_id = NEW.id AND stream_cleanup_at IS DISTINCT FROM eligible_at;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.sequence_gateway_supplier_settlement() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    request public.gateway_requests%ROWTYPE;
    settlement_mode text;
    previous_revision integer;
    previous_amount bigint;
BEGIN
    SELECT r.* INTO request FROM public.gateway_requests r WHERE r.id = NEW.request_id FOR UPDATE OF r;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'supplier settlement requires an existing request' USING ERRCODE = '23514';
    END IF;
    SELECT revision, amount_usd_nanos INTO previous_revision, previous_amount
        FROM public.gateway_supplier_settlements
        WHERE request_id = NEW.request_id ORDER BY revision DESC LIMIT 1;
    settlement_mode := public.gateway_supplier_settlement_mode(request);
    IF settlement_mode = 'ineligible' OR (settlement_mode = 'reversal_only'
        AND (coalesce(previous_amount, 0) = 0 OR NEW.amount_usd_nanos <> 0)) THEN
        RAISE EXCEPTION 'supplier settlement requires recorded submission evidence or a prior amount to reverse'
            USING ERRCODE = '23514';
    END IF;
    IF NEW.revision <> coalesce(previous_revision, 0)::bigint + 1 OR NEW.amount_usd_nanos < 0 THEN
        RAISE EXCEPTION 'invalid supplier settlement revision or amount' USING ERRCODE = '23514';
    END IF;
    NEW.delta_usd_nanos := NEW.amount_usd_nanos - coalesce(previous_amount, 0);
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.set_connector_receipt_lookup_anchor() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    anchor timestamptz;
BEGIN
    IF NEW.upstream_handle IS NULL
       AND NEW.error_code IN ('connector_submission_unconfirmed', 'submission_interrupted') THEN
        SELECT least(r.uncertain_at, r.dispatched_at) INTO anchor
        FROM public.gateway_requests r
        WHERE r.id = NEW.request_id AND r.adapter = 'connector_queue'
          AND r.uncertain_at IS NOT NULL AND r.dispatched_at IS NOT NULL
          AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.content_removed_at) = 0;
    END IF;

    UPDATE public.gateway_provider_runs
    SET receipt_lookup_anchor = anchor
    WHERE request_id = NEW.request_id AND receipt_lookup_anchor IS DISTINCT FROM anchor;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.set_gateway_webhook_delivery_project() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog'
    AS $$
BEGIN
    IF NEW.is_test THEN
        SELECT s.project_id INTO STRICT NEW.project_id
        FROM public.gateway_webhook_subscriptions s
        WHERE s.id = NEW.subscription_id AND s.format = NEW.format;
    ELSIF NEW.format = 'catalog' THEN
        SELECT s.project_id INTO STRICT NEW.project_id
        FROM public.gateway_webhook_subscriptions s
        WHERE s.id = NEW.subscription_id AND s.format = NEW.format AND s.revoked_at IS NULL
          AND s.catalog_channel = NEW.catalog_channel AND s.catalog_cursor < NEW.catalog_sequence;
    ELSIF NEW.format = 'otlp' THEN
        SELECT r.project_id INTO STRICT NEW.project_id
        FROM public.gateway_requests r
        JOIN public.gateway_webhook_subscriptions s
          ON s.id = NEW.subscription_id AND s.account_id = r.account_id AND s.project_id = r.project_id
         AND s.format = 'otlp' AND (s.client_ref IS NULL OR s.client_ref = r.client_ref)
        WHERE r.id = NEW.request_id;
    ELSIF NEW.format = 'budget' THEN
        SELECT a.project_id INTO STRICT NEW.project_id
        FROM public.gateway_budget_alerts a
        JOIN public.gateway_webhook_subscriptions s
          ON s.id = NEW.subscription_id AND s.account_id = a.account_id AND s.project_id = a.project_id
         AND s.format = 'budget' AND (s.client_ref IS NULL OR (a.scope = 'client' AND s.client_ref = a.subject_ref))
        WHERE a.id = NEW.budget_alert_id;
    ELSIF NEW.request_id IS NOT NULL THEN
        SELECT project_id, webhook_subscription_id INTO STRICT NEW.project_id, NEW.subscription_id
        FROM public.gateway_requests WHERE id = NEW.request_id;
    ELSE
        SELECT project_id, webhook_subscription_id INTO STRICT NEW.project_id, NEW.subscription_id
        FROM public.workflow_runs WHERE id = NEW.workflow_run_id;
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.stamp_gateway_export_app_ref() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    reference text;
BEGIN
    SELECT r.app_ref INTO reference
    FROM gateway_requests r
    WHERE r.id = NEW.request_id AND r.account_id = NEW.account_id AND r.project_id = NEW.project_id
      AND r.client_ref IS NOT DISTINCT FROM NEW.client_ref AND r.app_ref IS NOT NULL;
    IF FOUND THEN
        NEW.data := NEW.data || jsonb_build_object('app_ref', reference);
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.start_gateway_chat_history_clock() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    finished_at timestamptz := coalesce(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.uncertain_at);
BEGIN
    UPDATE gateway_content_history SET
        archive_at = finished_at + interval '720 hours',
        expires_at = finished_at + interval '9480 hours'
    WHERE request_id = NEW.id AND archive_at IS NULL;
    RETURN NULL;
END;
$$;

-- Keys and checks

ALTER TABLE ONLY public.account_audit_logs
    ADD CONSTRAINT account_audit_logs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.account_balances
    ADD CONSTRAINT account_balances_pkey PRIMARY KEY (account_id);

ALTER TABLE ONLY public.account_members
    ADD CONSTRAINT account_members_account_id_user_id_key UNIQUE (account_id, user_id);

ALTER TABLE ONLY public.account_members
    ADD CONSTRAINT account_members_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.accounts
    ADD CONSTRAINT accounts_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT api_keys_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.artcraft_oidc_flows
    ADD CONSTRAINT artcraft_oidc_flows_pkey PRIMARY KEY (state_digest);

ALTER TABLE ONLY public.asset_ingests
    ADD CONSTRAINT asset_ingests_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.auto_refill_rules
    ADD CONSTRAINT auto_refill_rules_account_id_key UNIQUE (account_id);

ALTER TABLE ONLY public.auto_refill_rules
    ADD CONSTRAINT auto_refill_rules_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.billing_events
    ADD CONSTRAINT billing_events_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.content_labels
    ADD CONSTRAINT content_labels_job_id_key UNIQUE (job_id);

ALTER TABLE ONLY public.content_labels
    ADD CONSTRAINT content_labels_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.email_changes
    ADD CONSTRAINT email_changes_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.email_sends
    ADD CONSTRAINT email_sends_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.email_verifications
    ADD CONSTRAINT email_verifications_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.end_users
    ADD CONSTRAINT end_users_account_id_external_id_key UNIQUE (account_id, external_id);

ALTER TABLE ONLY public.end_users
    ADD CONSTRAINT end_users_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.files
    ADD CONSTRAINT files_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_adapter_billing_observations
    ADD CONSTRAINT gateway_adapter_billing_observations_pkey PRIMARY KEY (request_id, observation_digest);

ALTER TABLE ONLY public.gateway_admission_control
    ADD CONSTRAINT gateway_admission_control_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gateway_archives
    ADD CONSTRAINT gateway_archives_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.gateway_archives
    ADD CONSTRAINT gateway_archives_export_id_after_seq_key UNIQUE (export_id, after_seq);

ALTER TABLE ONLY public.gateway_archives
    ADD CONSTRAINT gateway_archives_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_artifact_namespace
    ADD CONSTRAINT gateway_artifact_namespace_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gateway_artifact_objects
    ADD CONSTRAINT gateway_artifact_objects_pkey PRIMARY KEY (object_key);

ALTER TABLE ONLY public.gateway_artifact_objects
    ADD CONSTRAINT gateway_artifact_objects_request_id_object_key_key UNIQUE (request_id, object_key);

ALTER TABLE ONLY public.gateway_artifacts
    ADD CONSTRAINT gateway_artifacts_bucket_key_key UNIQUE (bucket_key);

ALTER TABLE ONLY public.gateway_artifacts
    ADD CONSTRAINT gateway_artifacts_object_key_key UNIQUE (object_key);

ALTER TABLE ONLY public.gateway_artifacts
    ADD CONSTRAINT gateway_artifacts_pkey PRIMARY KEY (request_id, slot);

ALTER TABLE ONLY public.gateway_assets
    ADD CONSTRAINT gateway_assets_managed_key_key UNIQUE (managed_key);

ALTER TABLE ONLY public.gateway_assets
    ADD CONSTRAINT gateway_assets_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_budget_alerts
    ADD CONSTRAINT gateway_budget_alert_once UNIQUE NULLS NOT DISTINCT (account_id, project_id, scope, subject_ref, period, resets_at, threshold_percent, budget_revision);

ALTER TABLE ONLY public.gateway_budget_alerts
    ADD CONSTRAINT gateway_budget_alerts_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_catalog_rate_conflicts
    ADD CONSTRAINT gateway_catalog_rate_conflicts_pkey PRIMARY KEY (scope_digest, request_id, evidence_revision);

ALTER TABLE ONLY public.gateway_catalog_rate_verifications
    ADD CONSTRAINT gateway_catalog_rate_verifications_pkey PRIMARY KEY (scope_digest, revision);

ALTER TABLE ONLY public.gateway_catalog_releases
    ADD CONSTRAINT gateway_catalog_releases_pkey PRIMARY KEY (channel, sequence);

ALTER TABLE ONLY public.gateway_catalog_watches
    ADD CONSTRAINT gateway_catalog_watches_pkey PRIMARY KEY (account_id, project_id, user_id, channel);

ALTER TABLE ONLY public.gateway_chat_deltas
    ADD CONSTRAINT gateway_chat_deltas_pkey PRIMARY KEY (request_id, ordinal);

ALTER TABLE ONLY public.gateway_content_history
    ADD CONSTRAINT gateway_chat_history_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_chat_preset_versions
    ADD CONSTRAINT gateway_chat_preset_versions_pkey PRIMARY KEY (account_id, project_id, slug, revision);

ALTER TABLE ONLY public.gateway_chat_response_cache
    ADD CONSTRAINT gateway_chat_response_cache_pkey PRIMARY KEY (account_id, project_id, credential_id, bucket);

ALTER TABLE ONLY public.gateway_chat_session_routes
    ADD CONSTRAINT gateway_chat_session_routes_pkey PRIMARY KEY (account_id, project_id, session_digest);

ALTER TABLE ONLY public.gateway_checkout_events
    ADD CONSTRAINT gateway_checkout_events_pkey PRIMARY KEY (processor, merchant, event_id);

ALTER TABLE ONLY public.gateway_checkout_test_funding
    ADD CONSTRAINT gateway_checkout_test_funding_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gateway_checkout_topups
    ADD CONSTRAINT gateway_checkout_topups_account_id_intent_key_key UNIQUE (account_id, intent_key);

ALTER TABLE ONLY public.gateway_checkout_topups
    ADD CONSTRAINT gateway_checkout_topups_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_checkout_topups
    ADD CONSTRAINT gateway_checkout_topups_processor_merchant_order_id_key UNIQUE (processor, merchant, order_id);

ALTER TABLE ONLY public.gateway_checkout_topups
    ADD CONSTRAINT gateway_checkout_topups_processor_merchant_payment_id_key UNIQUE (processor, merchant, payment_id);

ALTER TABLE ONLY public.gateway_classification_labels
    ADD CONSTRAINT gateway_classification_labels_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_classifications
    ADD CONSTRAINT gateway_classifications_account_id_project_id_parent_id_slu_key UNIQUE (account_id, project_id, parent_id, slug, revision);

ALTER TABLE ONLY public.gateway_classifications
    ADD CONSTRAINT gateway_classifications_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_classifier_versions
    ADD CONSTRAINT gateway_classifier_versions_pkey PRIMARY KEY (account_id, project_id, slug, revision);

ALTER TABLE ONLY public.gateway_client_budgets
    ADD CONSTRAINT gateway_client_budgets_pkey PRIMARY KEY (account_id, project_id, client_ref);

ALTER TABLE ONLY public.gateway_connector_completions
    ADD CONSTRAINT gateway_connector_completions_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_content_restores
    ADD CONSTRAINT gateway_content_restores_pkey PRIMARY KEY (request_id, slot);

ALTER TABLE ONLY public.gateway_cost_reconciliation_backfill
    ADD CONSTRAINT gateway_cost_reconciliation_backfill_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gateway_cost_reconciliation_history
    ADD CONSTRAINT gateway_cost_reconciliation_history_pkey PRIMARY KEY (request_id, revision);

ALTER TABLE ONLY public.gateway_cost_reconciliation
    ADD CONSTRAINT gateway_cost_reconciliation_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_cost_reconciliation
    ADD CONSTRAINT gateway_cost_reconciliation_receipt_binding_digest_supplier_key UNIQUE (receipt_binding_digest, supplier_receipt);

ALTER TABLE ONLY public.gateway_cost_reconciliation
    ADD CONSTRAINT gateway_cost_reconciliation_request_sid_key UNIQUE (request_sid);

ALTER TABLE ONLY public.gateway_cost_reconciliation_reviews
    ADD CONSTRAINT gateway_cost_reconciliation_reviews_pkey PRIMARY KEY (request_id, review_version);

ALTER TABLE ONLY public.gateway_craft_wallet_jobs
    ADD CONSTRAINT gateway_craft_wallet_jobs_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_credit_accounts
    ADD CONSTRAINT gateway_credit_accounts_pkey PRIMARY KEY (account_id);

ALTER TABLE ONLY public.gateway_credit_admission_control
    ADD CONSTRAINT gateway_credit_admission_control_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gateway_credit_holds
    ADD CONSTRAINT gateway_credit_holds_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_credit_postings
    ADD CONSTRAINT gateway_credit_postings_pkey PRIMARY KEY (source_ref);

ALTER TABLE ONLY public.gateway_credit_postings
    ADD CONSTRAINT gateway_credit_postings_request_id_key UNIQUE (request_id);

ALTER TABLE ONLY public.gateway_dispatch_controls
    ADD CONSTRAINT gateway_dispatch_controls_pkey PRIMARY KEY (account_id);

ALTER TABLE ONLY public.gateway_dispatch_offer_holds
    ADD CONSTRAINT gateway_dispatch_offer_holds_account_id_offer_id_project_id_key UNIQUE NULLS NOT DISTINCT (account_id, offer_id, project_id);

ALTER TABLE ONLY public.gateway_evaluation_batch_bindings
    ADD CONSTRAINT gateway_evaluation_batch_bindings_pkey PRIMARY KEY (batch_id);

ALTER TABLE ONLY public.gateway_evaluation_suite_versions
    ADD CONSTRAINT gateway_evaluation_suite_versions_pkey PRIMARY KEY (account_id, project_id, client_key, slug, revision);

ALTER TABLE ONLY public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_account_id_project_id_published_seq_key UNIQUE (account_id, project_id, published_seq);

ALTER TABLE ONLY public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_request_id_event_type_observation_key_key UNIQUE (request_id, event_type, observation_key);

ALTER TABLE ONLY public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_sid_key UNIQUE (sid);

ALTER TABLE ONLY public.gateway_export_heads
    ADD CONSTRAINT gateway_export_heads_pkey PRIMARY KEY (account_id, project_id);

ALTER TABLE ONLY public.gateway_export_snapshots
    ADD CONSTRAINT gateway_export_snapshots_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.gateway_export_snapshots
    ADD CONSTRAINT gateway_export_snapshots_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_fal_callbacks
    ADD CONSTRAINT gateway_fal_callbacks_binding_digest_upstream_handle_key UNIQUE (binding_digest, upstream_handle);

ALTER TABLE ONLY public.gateway_fal_callbacks
    ADD CONSTRAINT gateway_fal_callbacks_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_inference_apps
    ADD CONSTRAINT gateway_inference_apps_account_id_project_id_principal_id_key UNIQUE (account_id, project_id, principal_id);

ALTER TABLE ONLY public.gateway_inference_apps
    ADD CONSTRAINT gateway_inference_apps_pkey PRIMARY KEY (principal_id);

ALTER TABLE ONLY public.gateway_inference_authorizations
    ADD CONSTRAINT gateway_inference_authorizations_code_hash_key UNIQUE (code_hash);

ALTER TABLE ONLY public.gateway_inference_authorizations
    ADD CONSTRAINT gateway_inference_authorizations_pkey PRIMARY KEY (ticket_hash);

ALTER TABLE ONLY public.gateway_inference_batch_items
    ADD CONSTRAINT gateway_inference_batch_items_pkey PRIMARY KEY (batch_id, ordinal);

ALTER TABLE ONLY public.gateway_inference_batches
    ADD CONSTRAINT gateway_inference_batches_account_id_project_id_actor_id_ke_key UNIQUE (account_id, project_id, actor_id, key_digest);

ALTER TABLE ONLY public.gateway_inference_batches
    ADD CONSTRAINT gateway_inference_batches_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_managed_files
    ADD CONSTRAINT gateway_managed_files_pkey PRIMARY KEY (object_key);

ALTER TABLE ONLY public.gateway_management_key_receipts
    ADD CONSTRAINT gateway_management_key_receipts_pkey PRIMARY KEY (management_key_id, idempotency_digest);

ALTER TABLE ONLY public.gateway_management_keys
    ADD CONSTRAINT gateway_management_keys_account_id_project_id_created_by_us_key UNIQUE (account_id, project_id, created_by_user_id, idempotency_digest);

ALTER TABLE ONLY public.gateway_management_keys
    ADD CONSTRAINT gateway_management_keys_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.gateway_management_keys
    ADD CONSTRAINT gateway_management_keys_key_hash_key UNIQUE (key_hash);

ALTER TABLE ONLY public.gateway_management_keys
    ADD CONSTRAINT gateway_management_keys_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_mcp_grants
    ADD CONSTRAINT gateway_mcp_grants_access_hash_key UNIQUE (access_hash);

ALTER TABLE ONLY public.gateway_mcp_grants
    ADD CONSTRAINT gateway_mcp_grants_code_hash_key UNIQUE (code_hash);

ALTER TABLE ONLY public.gateway_mcp_grants
    ADD CONSTRAINT gateway_mcp_grants_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_mcp_grants
    ADD CONSTRAINT gateway_mcp_grants_refresh_hash_key UNIQUE (refresh_hash);

ALTER TABLE ONLY public.gateway_project_grants
    ADD CONSTRAINT gateway_project_grants_pkey PRIMARY KEY (account_id, project_id, membership_id);

ALTER TABLE ONLY public.gateway_project_keys
    ADD CONSTRAINT gateway_project_keys_key_hash_key UNIQUE (key_hash);

ALTER TABLE ONLY public.gateway_project_keys
    ADD CONSTRAINT gateway_project_keys_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_projects
    ADD CONSTRAINT gateway_projects_account_id_id_key UNIQUE (account_id, id);

ALTER TABLE ONLY public.gateway_projects
    ADD CONSTRAINT gateway_projects_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_provider_attempts
    ADD CONSTRAINT gateway_provider_attempts_pkey PRIMARY KEY (account_id, request_id, attempt_number);

ALTER TABLE ONLY public.gateway_provider_credentials
    ADD CONSTRAINT gateway_provider_credentials_pkey PRIMARY KEY (account_id, scope_id, adapter, binding_slot, version);

ALTER TABLE ONLY public.gateway_provider_dispatch_evidence
    ADD CONSTRAINT gateway_provider_dispatch_evidence_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_provider_workflow_frames
    ADD CONSTRAINT gateway_provider_workflow_frames_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_queue_cooldowns
    ADD CONSTRAINT gateway_queue_cooldowns_pkey PRIMARY KEY (account_id, project_id, binding_digest, upstream_model);

ALTER TABLE ONLY public.gateway_queue_turns
    ADD CONSTRAINT gateway_queue_turns_pkey PRIMARY KEY (project_id, lane);

ALTER TABLE ONLY public.gateway_request_metadata
    ADD CONSTRAINT gateway_request_metadata_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_account_id_id_key UNIQUE (account_id, id);

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_account_id_project_id_actor_id_idempotency_key UNIQUE (account_id, project_id, actor_id, idempotency_digest);

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_sid_key UNIQUE (sid);

ALTER TABLE ONLY public.gateway_response_cache_activity
    ADD CONSTRAINT gateway_response_cache_activity_pkey PRIMARY KEY (account_id, project_id, day, credential_id, client_ref, app_ref, provider, model, shard);

ALTER TABLE ONLY public.gateway_response_context
    ADD CONSTRAINT gateway_response_context_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.gateway_routing_policies
    ADD CONSTRAINT gateway_routing_policies_account_id_project_id_revision_key UNIQUE NULLS NOT DISTINCT (account_id, project_id, revision);

ALTER TABLE ONLY public.gateway_saved_usage_reports
    ADD CONSTRAINT gateway_saved_usage_reports_pkey PRIMARY KEY (account_id, project_id, id);

ALTER TABLE ONLY public.gateway_schema_compatibility
    ADD CONSTRAINT gateway_schema_compatibility_pkey PRIMARY KEY (migration_version);

ALTER TABLE ONLY public.gateway_service_principals
    ADD CONSTRAINT gateway_service_principals_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.gateway_service_principals
    ADD CONSTRAINT gateway_service_principals_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_submission_limit_increases
    ADD CONSTRAINT gateway_submission_limit_increases_pkey PRIMARY KEY (account_id, approved_at);

ALTER TABLE ONLY public.gateway_submission_limits
    ADD CONSTRAINT gateway_submission_limits_pkey PRIMARY KEY (account_id);

ALTER TABLE ONLY public.gateway_supplier_settlements
    ADD CONSTRAINT gateway_supplier_settlements_pkey PRIMARY KEY (request_id, revision);

ALTER TABLE ONLY public.gateway_supplier_settlements
    ADD CONSTRAINT gateway_supplier_settlements_request_id_idempotency_digest_key UNIQUE (request_id, idempotency_digest);

ALTER TABLE ONLY public.gateway_usage_observations
    ADD CONSTRAINT gateway_usage_observations_pkey PRIMARY KEY (account_id, request_id, attempt_number, source);

ALTER TABLE ONLY public.gateway_webhook_attempts
    ADD CONSTRAINT gateway_webhook_attempts_pkey PRIMARY KEY (delivery_id, number);

ALTER TABLE ONLY public.gateway_webhook_cooldowns
    ADD CONSTRAINT gateway_webhook_cooldowns_pkey PRIMARY KEY (receiver_digest);

ALTER TABLE ONLY public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_workflow_run_id_key UNIQUE (workflow_run_id);

ALTER TABLE ONLY public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_account_id_project_id_id_work_key UNIQUE (account_id, project_id, id, workflow_app_id);

ALTER TABLE ONLY public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.idempotency_keys
    ADD CONSTRAINT idempotency_keys_account_id_key_key UNIQUE (account_id, key);

ALTER TABLE ONLY public.idempotency_keys
    ADD CONSTRAINT idempotency_keys_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.impersonation_audit_logs
    ADD CONSTRAINT impersonation_audit_logs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.inbound_webhooks
    ADD CONSTRAINT inbound_webhooks_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.inbound_webhooks_default
    ADD CONSTRAINT inbound_webhooks_default_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.invitations
    ADD CONSTRAINT invitations_code_key UNIQUE (code);

ALTER TABLE ONLY public.invitations
    ADD CONSTRAINT invitations_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.invoice_counters
    ADD CONSTRAINT invoice_counters_pkey PRIMARY KEY (scope);

ALTER TABLE ONLY public.invoices
    ADD CONSTRAINT invoices_account_id_period_start_key UNIQUE (account_id, period_start);

ALTER TABLE ONLY public.invoices
    ADD CONSTRAINT invoices_number_key UNIQUE (number);

ALTER TABLE ONLY public.invoices
    ADD CONSTRAINT invoices_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.job_events
    ADD CONSTRAINT job_events_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.job_slices
    ADD CONSTRAINT job_slices_job_id_slice_index_key UNIQUE (job_id, slice_index);

ALTER TABLE ONLY public.job_slices
    ADD CONSTRAINT job_slices_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.jobs
    ADD CONSTRAINT jobs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.ledger_entries
    ADD CONSTRAINT ledger_entries_idempotency_key_key UNIQUE (idempotency_key);

ALTER TABLE ONLY public.ledger_entries
    ADD CONSTRAINT ledger_entries_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.legal_acceptances
    ADD CONSTRAINT legal_acceptances_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.model_review_briefs
    ADD CONSTRAINT model_review_briefs_pkey PRIMARY KEY (model);

ALTER TABLE ONLY public.model_reviews
    ADD CONSTRAINT model_reviews_pkey PRIMARY KEY (model, user_id);

ALTER TABLE ONLY public.model_reviews
    ADD CONSTRAINT model_reviews_sid_key UNIQUE (sid);

ALTER TABLE ONLY public.model_usage_summary
    ADD CONSTRAINT model_usage_summary_model_key UNIQUE (model);

ALTER TABLE ONLY public.model_usage_summary
    ADD CONSTRAINT model_usage_summary_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.outputs
    ADD CONSTRAINT outputs_job_id_output_index_key UNIQUE (job_id, output_index);

ALTER TABLE ONLY public.outputs
    ADD CONSTRAINT outputs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.password_resets
    ADD CONSTRAINT password_resets_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.payment_methods
    ADD CONSTRAINT payment_methods_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.provider_calls
    ADD CONSTRAINT provider_calls_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.provider_calls_default
    ADD CONSTRAINT provider_calls_default_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.queue_tasks
    ADD CONSTRAINT queue_tasks_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.request_logs
    ADD CONSTRAINT request_logs_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.request_logs_default
    ADD CONSTRAINT request_logs_default_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.spend_limits
    ADD CONSTRAINT spend_limits_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.storage_craft_asset_imports
    ADD CONSTRAINT storage_craft_asset_imports_pkey PRIMARY KEY (session_id);

ALTER TABLE ONLY public.stripe_customers
    ADD CONSTRAINT stripe_customers_account_id_key UNIQUE (account_id);

ALTER TABLE ONLY public.stripe_customers
    ADD CONSTRAINT stripe_customers_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.stripe_customers
    ADD CONSTRAINT stripe_customers_stripe_customer_id_key UNIQUE (stripe_customer_id);

ALTER TABLE ONLY public.stripe_events
    ADD CONSTRAINT stripe_events_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.stripe_events
    ADD CONSTRAINT stripe_events_stripe_event_id_key UNIQUE (stripe_event_id);

ALTER TABLE ONLY public.usage_rollups_app
    ADD CONSTRAINT usage_rollups_app_grain_period_start_media_type_model_app_i_key UNIQUE (grain, period_start, media_type, model, app_id);

ALTER TABLE ONLY public.usage_rollups_app
    ADD CONSTRAINT usage_rollups_app_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.usage_rollups_category
    ADD CONSTRAINT usage_rollups_category_grain_period_start_media_type_model__key UNIQUE (grain, period_start, media_type, model, content_category);

ALTER TABLE ONLY public.usage_rollups_category
    ADD CONSTRAINT usage_rollups_category_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.usage_rollups
    ADD CONSTRAINT usage_rollups_grain_period_start_media_type_model_modality__key UNIQUE (grain, period_start, media_type, model, modality, provider, source);

ALTER TABLE ONLY public.usage_rollups_language
    ADD CONSTRAINT usage_rollups_language_grain_period_start_media_type_model__key UNIQUE (grain, period_start, media_type, model, language_kind, language);

ALTER TABLE ONLY public.usage_rollups_language
    ADD CONSTRAINT usage_rollups_language_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.usage_rollups
    ADD CONSTRAINT usage_rollups_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_audit_logs
    ADD CONSTRAINT user_audit_logs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_avatar_files
    ADD CONSTRAINT user_avatar_files_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_avatars
    ADD CONSTRAINT user_avatars_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_avatars
    ADD CONSTRAINT user_avatars_user_id_key UNIQUE (user_id);

ALTER TABLE ONLY public.user_sso_connections
    ADD CONSTRAINT user_sso_connections_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_sso_connections
    ADD CONSTRAINT user_sso_connections_provider_provider_user_id_key UNIQUE (provider, provider_user_id);

ALTER TABLE ONLY public.user_sso_connections
    ADD CONSTRAINT user_sso_connections_user_id_provider_key UNIQUE (user_id, provider);

ALTER TABLE ONLY public.user_sso_disconnections
    ADD CONSTRAINT user_sso_disconnections_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_email_key UNIQUE (email);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.webhook_deliveries
    ADD CONSTRAINT webhook_deliveries_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.webhook_deliveries_default
    ADD CONSTRAINT webhook_deliveries_default_pkey PRIMARY KEY (id, created_at);

ALTER TABLE ONLY public.webhook_secrets
    ADD CONSTRAINT webhook_secrets_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.workflow_apps
    ADD CONSTRAINT workflow_apps_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.workflow_apps
    ADD CONSTRAINT workflow_apps_account_id_project_id_workflow_id_id_key UNIQUE (account_id, project_id, workflow_id, id);

ALTER TABLE ONLY public.workflow_apps
    ADD CONSTRAINT workflow_apps_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.workflow_keys
    ADD CONSTRAINT workflow_keys_key_hash_key UNIQUE (key_hash);

ALTER TABLE ONLY public.workflow_keys
    ADD CONSTRAINT workflow_keys_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.workflow_run_review_decisions
    ADD CONSTRAINT workflow_run_review_decisions_pkey PRIMARY KEY (run_id, node_id);

ALTER TABLE ONLY public.workflow_run_review_requests
    ADD CONSTRAINT workflow_run_review_requests_pkey PRIMARY KEY (run_id, node_id);

ALTER TABLE ONLY public.workflow_runs
    ADD CONSTRAINT workflow_runs_account_id_project_id_workflow_id_actor_id_id_key UNIQUE (account_id, project_id, workflow_id, actor_id, idempotency_digest);

ALTER TABLE ONLY public.workflow_runs
    ADD CONSTRAINT workflow_runs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.workflow_tool_artifacts
    ADD CONSTRAINT workflow_tool_artifacts_managed_key_key UNIQUE (managed_key);

ALTER TABLE ONLY public.workflow_tool_artifacts
    ADD CONSTRAINT workflow_tool_artifacts_pkey PRIMARY KEY (run_id, node);

ALTER TABLE ONLY public.workflow_uploads
    ADD CONSTRAINT workflow_uploads_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.workflow_versions
    ADD CONSTRAINT workflow_versions_pkey PRIMARY KEY (account_id, project_id, workflow_id, version);

ALTER TABLE ONLY public.workflows
    ADD CONSTRAINT workflows_account_id_project_id_id_key UNIQUE (account_id, project_id, id);

ALTER TABLE ONLY public.workflows
    ADD CONSTRAINT workflows_pkey PRIMARY KEY (id);

ALTER TABLE public.api_keys
    ADD CONSTRAINT api_keys_budget_range CHECK (((budget_revision >= 0) AND ((budget_limit_usd_nanos >= 0) AND (budget_limit_usd_nanos <= '1000000000000000'::bigint)) AND (budget_period = ANY (ARRAY['daily'::text, 'weekly'::text, 'monthly'::text, 'lifetime'::text])))) NOT VALID;

ALTER TABLE public.gateway_artifacts
    ADD CONSTRAINT gateway_artifacts_media_size_check CHECK ((((content_type = ANY (ARRAY['image/png'::text, 'image/svg+xml'::text, 'image/jpeg'::text, 'image/webp'::text, 'image/gif'::text])) AND ((byte_length >= 1) AND (byte_length <= 2097152))) OR ((content_type = ANY (ARRAY['audio/wav'::text, 'video/mp4'::text, 'model/gltf-binary'::text])) AND ((byte_length >= 1) AND (byte_length <= 8388608))))) NOT VALID;

ALTER TABLE public.gateway_budget_alerts
    ADD CONSTRAINT gateway_budget_alerts_credential_check CHECK ((((scope = 'credential'::text) AND (budget_revision IS NOT NULL) AND (budget_revision > 0) AND (("left"(subject_ref, 5) = 'pkey_'::text) OR (("left"(subject_ref, 4) = 'key_'::text) AND (credential_client_ref IS NULL)))) OR ((scope <> 'credential'::text) AND (budget_revision IS NULL) AND (credential_client_ref IS NULL)))) NOT VALID;

ALTER TABLE public.gateway_budget_alerts
    ADD CONSTRAINT gateway_budget_alerts_subject_check CHECK ((((scope = 'organization'::text) AND (project_id IS NULL) AND (subject_ref IS NULL)) OR ((scope = 'project'::text) AND (project_id IS NOT NULL) AND (subject_ref IS NULL)) OR ((scope = ANY (ARRAY['client'::text, 'principal'::text, 'credential'::text])) AND (project_id IS NOT NULL) AND (subject_ref IS NOT NULL)))) NOT VALID;

ALTER TABLE public.gateway_chat_deltas
    ADD CONSTRAINT gateway_chat_deltas_payload_check CHECK (((octet_length(payload) >= 29) AND (octet_length(payload) <= 2162752))) NOT VALID;

ALTER TABLE public.gateway_content_history
    ADD CONSTRAINT gateway_chat_history_input_check CHECK ((octet_length(input) <= 49152)) NOT VALID;

ALTER TABLE public.gateway_checkout_topups
    ADD CONSTRAINT gateway_checkout_topups_id_check CHECK ((id ~ '^([0-9a-f]{32}|topup_[0-7][0-9a-hjkmnp-tv-z]{25})$'::text)) NOT VALID;

ALTER TABLE public.gateway_client_budgets
    ADD CONSTRAINT gateway_client_daily_limit_range CHECK (((daily_limit_usd_nanos >= 0) AND (daily_limit_usd_nanos <= '1000000000000000'::bigint))) NOT VALID;

ALTER TABLE public.gateway_client_budgets
    ADD CONSTRAINT gateway_client_lifetime_limit_range CHECK (((lifetime_limit_usd_nanos >= 0) AND (lifetime_limit_usd_nanos <= '1000000000000000'::bigint))) NOT VALID;

ALTER TABLE public.gateway_client_budgets
    ADD CONSTRAINT gateway_client_weekly_limit_range CHECK (((weekly_limit_usd_nanos >= 0) AND (weekly_limit_usd_nanos <= '1000000000000000'::bigint))) NOT VALID;

ALTER TABLE public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_event_type_check CHECK ((event_type = ANY (ARRAY['request.accepted'::text, 'request.dispatched'::text, 'request.requeued'::text, 'request.succeeded'::text, 'request.canceled'::text, 'request.failed'::text, 'request.outcome_unconfirmed'::text, 'request.content_removed'::text, 'request.recovered'::text, 'usage.observed'::text, 'usage.supplier_settled'::text]))) NOT VALID;

ALTER TABLE public.gateway_project_keys
    ADD CONSTRAINT gateway_project_keys_budget_range CHECK (((budget_revision >= 0) AND ((budget_limit_usd_nanos >= 0) AND (budget_limit_usd_nanos <= '1000000000000000'::bigint)) AND (budget_period = ANY (ARRAY['daily'::text, 'weekly'::text, 'monthly'::text, 'lifetime'::text])))) NOT VALID;

ALTER TABLE public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_request_payload_check CHECK (((request_payload IS NULL) OR (octet_length(request_payload) <= 49152))) NOT VALID;

ALTER TABLE public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_response_healing_check CHECK ((response_healing = ANY (ARRAY['unchanged'::text, 'repaired'::text, 'skipped'::text, 'unrepairable'::text]))) NOT VALID;

ALTER TABLE public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_response_payload_check CHECK (((response_payload IS NULL) OR ((result_expires_at IS NOT NULL) AND (octet_length(response_payload) <= 5242880)))) NOT VALID;

ALTER TABLE public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_route_retries_check CHECK (((jsonb_typeof(route_retries) = 'array'::text) AND (jsonb_array_length(route_retries) <= 7))) NOT VALID;

ALTER TABLE public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_tool_quality CHECK ((((tool_quality_cohort IS NULL) OR (tool_quality_cohort ~ '^[0-9a-f]{64}$'::text)) AND ((tool_quality_outcome IS NULL) OR ((tool_quality_cohort IS NOT NULL) AND (tool_quality_outcome = ANY (ARRAY['valid'::text, 'malformed_arguments'::text, 'unknown_tool'::text, 'contract_violation'::text])))))) NOT VALID;

ALTER TABLE public.gateway_requests
    ADD CONSTRAINT gateway_requests_routing_decision_timing CHECK ((((routing_decision_us IS NULL) AND (routing_decision_source IS NULL)) OR ((routing_decision_us IS NOT NULL) AND (routing_decision_source IS NOT NULL) AND ((routing_decision_us >= 0) AND (routing_decision_us <= 120000000)) AND (routing_decision_source = 'gateway_admission_monotonic'::text)))) NOT VALID;

ALTER TABLE public.gateway_saved_usage_reports
    ADD CONSTRAINT gateway_saved_usage_reports_id_check CHECK ((id ~ '^report_([0-9a-f]{32}|[0-7][0-9a-hjkmnp-tv-z]{25})$'::text)) NOT VALID;

ALTER TABLE public.gateway_service_principals
    ADD CONSTRAINT gateway_service_principals_budget_period_check CHECK ((budget_period = ANY (ARRAY['daily'::text, 'weekly'::text, 'monthly'::text, 'lifetime'::text]))) NOT VALID;

ALTER TABLE public.gateway_usage_observations
    ADD CONSTRAINT gateway_usage_observations_image_input_tokens_check CHECK ((((input_image_tokens IS NULL) AND (input_text_tokens IS NULL)) OR ((source = 'connector_result'::text) AND (input_tokens IS NOT NULL) AND (output_tokens IS NOT NULL) AND (input_tokens >= 0) AND (output_tokens >= 0) AND ((input_image_tokens IS NULL) OR ((input_image_tokens >= 0) AND (input_image_tokens <= input_tokens))) AND ((input_text_tokens IS NULL) OR ((input_text_tokens >= 0) AND (input_text_tokens <= input_tokens))) AND ((input_image_tokens IS NULL) OR (input_text_tokens IS NULL) OR (((input_image_tokens)::bigint + (input_text_tokens)::bigint) = input_tokens))))) NOT VALID;

ALTER TABLE public.gateway_usage_observations
    ADD CONSTRAINT gateway_usage_observations_output_count_check CHECK (
CASE
    WHEN (source = ANY (ARRAY['openrouter_stream_partial'::text, 'local_chat_stream_partial'::text, 'connector_charge'::text])) THEN (output_count = 0)
    WHEN ((source = 'local_chat_report'::text) AND (output_count = 0)) THEN (num_nonnulls(amount_usd_nanos, input_tokens, output_tokens) > 0)
    ELSE (output_count > 0)
END) NOT VALID;

ALTER TABLE public.gateway_usage_observations
    ADD CONSTRAINT gateway_usage_observations_prompt_cache_check CHECK ((((cached_input_tokens IS NULL) AND (cache_write_input_tokens IS NULL)) OR ((input_tokens IS NOT NULL) AND (COALESCE(cached_input_tokens, 0) >= 0) AND (COALESCE(cache_write_input_tokens, 0) >= 0) AND (((COALESCE(cached_input_tokens, 0))::bigint + COALESCE(cache_write_input_tokens, 0)) <= input_tokens)))) NOT VALID;

ALTER TABLE public.gateway_usage_observations
    ADD CONSTRAINT gateway_usage_observations_reasoning_tokens_check CHECK (((reasoning_tokens IS NULL) OR ((output_tokens IS NOT NULL) AND ((reasoning_tokens >= 0) AND (reasoning_tokens <= output_tokens))))) NOT VALID;

ALTER TABLE public.gateway_webhook_attempts
    ADD CONSTRAINT gateway_webhook_attempts_outcome_check CHECK ((outcome = ANY (ARRAY['delivered'::text, 'http_error'::text, 'network_error'::text, 'timeout'::text, 'lease_expired'::text, 'destination_unavailable'::text, 'trace_preparation_error'::text]))) NOT VALID;

ALTER TABLE public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_event_type_check CHECK (
CASE
    WHEN is_test THEN (event_type = 'webhook.test'::text)
    ELSE (((request_id IS NOT NULL) AND (event_type = ANY (ARRAY['request.succeeded'::text, 'request.canceled'::text, 'request.failed'::text]))) OR ((workflow_run_id IS NOT NULL) AND (event_type = ANY (ARRAY['workflow.run.succeeded'::text, 'workflow.run.failed'::text, 'workflow.run.canceled'::text, 'workflow.run.expired'::text]))) OR ((budget_alert_id IS NOT NULL) AND (event_type = 'budget.threshold_reached'::text)) OR ((catalog_sequence IS NOT NULL) AND (event_type = 'catalog.release'::text)))
END) NOT VALID;

ALTER TABLE public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_format_check CHECK (
CASE
    WHEN is_test THEN ((subscription_id IS NOT NULL) AND (format = ANY (ARRAY['event'::text, 'otlp'::text, 'budget'::text, 'catalog'::text])))
    ELSE (((format = 'event'::text) AND (budget_alert_id IS NULL) AND (catalog_sequence IS NULL)) OR ((format = 'otlp'::text) AND (request_id IS NOT NULL) AND (subscription_id IS NOT NULL)) OR ((format = 'budget'::text) AND (budget_alert_id IS NOT NULL) AND (subscription_id IS NOT NULL)) OR ((format = 'catalog'::text) AND (catalog_sequence IS NOT NULL) AND (subscription_id IS NOT NULL) AND ((octet_length(payload) >= 2) AND (octet_length(payload) <= 16384))))
END) NOT VALID;

ALTER TABLE public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_subject_check CHECK (
CASE
    WHEN is_test THEN (num_nonnulls(request_id, workflow_run_id, budget_alert_id, catalog_sequence) = 0)
    ELSE (num_nonnulls(request_id, workflow_run_id, budget_alert_id, catalog_sequence) = 1)
END) NOT VALID;

ALTER TABLE public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_test_evidence_check CHECK (
CASE
    WHEN is_test THEN ((test_receipt_digest IS NOT NULL) AND (octet_length(test_receipt_digest) = 32) AND (test_signing_version IS NOT NULL) AND (test_signing_version > 0) AND (payload <> ''::text))
    ELSE ((test_receipt_digest IS NULL) AND (test_signing_version IS NULL))
END) NOT VALID;

ALTER TABLE public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscription_catalog_scope CHECK (
CASE
    WHEN (format = 'catalog'::text) THEN ((catalog_channel IS NOT NULL) AND (catalog_cursor IS NOT NULL) AND (client_ref IS NULL) AND (workflow_app_id IS NULL))
    ELSE ((catalog_channel IS NULL) AND (catalog_cursor IS NULL))
END) NOT VALID;

ALTER TABLE public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_format_check CHECK ((format = ANY (ARRAY['event'::text, 'otlp'::text, 'budget'::text, 'catalog'::text]))) NOT VALID;

ALTER TABLE public.user_sso_connections
    ADD CONSTRAINT user_sso_connections_provider_check CHECK ((provider = ANY (ARRAY['google'::text, 'github'::text, 'artcraft'::text]))) NOT VALID;

-- Indexes and statistics

CREATE INDEX account_audit_logs_account_created_idx ON public.account_audit_logs USING btree (account_id, created_at DESC);

CREATE INDEX account_audit_logs_project_key_creator_idx ON public.account_audit_logs USING btree (account_id, target_id, sid DESC) WHERE ((event = 'api_key_created'::text) AND (target_type = 'gateway_project_key'::text));

CREATE UNIQUE INDEX account_members_one_owner ON public.account_members USING btree (account_id) WHERE (role = 'owner'::text);

CREATE INDEX api_keys_account_idx ON public.api_keys USING btree (account_id);

CREATE UNIQUE INDEX api_keys_key_hash_idx ON public.api_keys USING btree (key_hash);

CREATE INDEX artcraft_oidc_flows_expires_at_idx ON public.artcraft_oidc_flows USING btree (expires_at);

CREATE INDEX asset_ingests_account_created_idx ON public.asset_ingests USING btree (account_id, created_at DESC);

CREATE INDEX asset_ingests_source_url_idx ON public.asset_ingests USING btree (source_url);

CREATE INDEX billing_events_account_created ON public.billing_events USING btree (account_id, created_at DESC);

CREATE INDEX billing_events_job ON public.billing_events USING btree (job_id);

CREATE INDEX email_verifications_recent_issue_idx ON public.email_verifications USING btree (user_id, created_at DESC);

CREATE INDEX gateway_adapter_billing_read_idx ON public.gateway_adapter_billing_observations USING btree (request_id, binding_digest, connector_handle, recorded_at DESC);

CREATE INDEX gateway_archives_created_page_idx ON public.gateway_archives USING btree (account_id, project_id, created_at DESC, id DESC);

CREATE INDEX gateway_archives_ready_idx ON public.gateway_archives USING btree (created_at, id) WHERE (state = ANY (ARRAY['queued'::text, 'sealing'::text, 'restore_queued'::text, 'restoring'::text]));

CREATE INDEX gateway_archives_retirement_ready ON public.gateway_archives USING btree (stored_at, id) WHERE (automatic AND (stored_at IS NOT NULL) AND (retired_at IS NULL));

CREATE INDEX gateway_archives_scope_idx ON public.gateway_archives USING btree (account_id, project_id, id DESC);

CREATE INDEX gateway_artifact_objects_cleanup_idx ON public.gateway_artifact_objects USING btree (target, cleanup_at) WHERE (cleanup_at IS NOT NULL);

CREATE INDEX gateway_artifacts_expiry_idx ON public.gateway_artifacts USING btree (expires_at);

CREATE INDEX gateway_assets_created_page_idx ON public.gateway_assets USING btree (account_id, project_id, client_ref, COALESCE(created_at, '-infinity'::timestamp with time zone) DESC, id COLLATE "C" DESC);

CREATE INDEX gateway_assets_expiry_idx ON public.gateway_assets USING btree (expires_at, id);

CREATE INDEX gateway_assets_inventory_idx ON public.gateway_assets USING btree (account_id, project_id, client_ref, id COLLATE "C" DESC);

CREATE INDEX gateway_assets_scope_idx ON public.gateway_assets USING btree (account_id, project_id, client_ref, sha256, expires_at);

CREATE UNIQUE INDEX gateway_automatic_archive_ranges ON public.gateway_archives USING btree (account_id, project_id, after_seq) WHERE automatic;

CREATE INDEX gateway_automatic_archive_retries ON public.gateway_archives USING btree (automatic_retry_at, id) WHERE (automatic AND (state = 'archive_failed'::text));

CREATE INDEX gateway_budget_alerts_exact_credential_idx ON public.gateway_budget_alerts USING btree (account_id, subject_ref, recorded_at DESC, id DESC) WHERE (scope = 'credential'::text);

CREATE INDEX gateway_budget_alerts_scope_history_idx ON public.gateway_budget_alerts USING btree (account_id, project_id, recorded_at DESC, id DESC);

CREATE INDEX gateway_catalog_rate_conflict_time_idx ON public.gateway_catalog_rate_conflicts USING btree (scope_digest, observed_at DESC);

CREATE INDEX gateway_catalog_releases_changes_idx ON public.gateway_catalog_releases USING btree (channel, sequence DESC) WHERE (changes IS NOT NULL);

CREATE INDEX gateway_chat_batches_project_created ON public.gateway_inference_batches USING btree (account_id, project_id, created_at DESC, id DESC) WHERE (kind = 'chat'::text);

CREATE INDEX gateway_chat_delta_cleanup_idx ON public.gateway_provider_runs USING btree (stream_cleanup_at, request_id) WHERE (stream_cleanup_at IS NOT NULL);

CREATE INDEX gateway_chat_deltas_age_idx ON public.gateway_chat_deltas USING btree (stored_at);

CREATE INDEX gateway_chat_history_archive_idx ON public.gateway_content_history USING btree (target, archive_at) WHERE ((digest IS NULL) AND (purged_at IS NULL));

CREATE INDEX gateway_chat_history_cleanup_idx ON public.gateway_content_history USING btree (target, request_id) WHERE ((purged_at IS NULL) AND (input IS NULL));

CREATE INDEX gateway_chat_history_expire_idx ON public.gateway_content_history USING btree (expires_at) WHERE (purged_at IS NULL);

CREATE INDEX gateway_chat_preset_slugs_idx ON public.gateway_chat_preset_versions USING btree (account_id, project_id, slug) WHERE (revision = 1);

CREATE INDEX gateway_chat_response_cache_expiry_idx ON public.gateway_chat_response_cache USING btree (expires_at);

CREATE INDEX gateway_chat_session_routes_expiry_idx ON public.gateway_chat_session_routes USING btree (expires_at);

CREATE INDEX gateway_checkout_due_events ON public.gateway_checkout_events USING btree (processor, merchant, retry_at) WHERE (processed_at IS NULL);

CREATE INDEX gateway_checkout_due_refunds ON public.gateway_checkout_topups USING btree (processor, merchant, refund_retry_at) WHERE (refund_status = 'pending'::text);

CREATE INDEX gateway_checkout_topups_account_history ON public.gateway_checkout_topups USING btree (account_id, created_at DESC, id DESC);

CREATE INDEX gateway_classification_labels_expiry ON public.gateway_classification_labels USING btree (expires_at, request_id);

CREATE INDEX gateway_classifications_created_page_idx ON public.gateway_classifications USING btree (account_id, project_id, created_at DESC, request_id DESC);

CREATE INDEX gateway_classifications_recent_idx ON public.gateway_classifications USING btree (account_id, project_id, request_id DESC);

CREATE INDEX gateway_classifications_taxonomy_idx ON public.gateway_classifications USING btree (account_id, project_id, slug, revision, request_id DESC);

CREATE INDEX gateway_classifications_taxonomy_page_idx ON public.gateway_classifications USING btree (account_id, project_id, slug, revision, created_at DESC, request_id DESC);

CREATE INDEX gateway_connector_completions_pending_idx ON public.gateway_connector_completions USING btree (next_lookup_at) WHERE (next_lookup_at IS NOT NULL);

CREATE INDEX gateway_connector_receipt_lookup_idx ON public.gateway_provider_runs USING btree (binding_digest, receipt_lookup_anchor, request_id) WHERE (receipt_lookup_anchor IS NOT NULL);

CREATE INDEX gateway_connector_unconfirmed_recent_idx ON public.gateway_requests USING btree (uncertain_at, id) WHERE ((adapter = 'connector_queue'::text) AND (uncertain_at IS NOT NULL) AND (num_nonnulls(succeeded_at, failed_at, canceled_at, content_removed_at) = 0));

CREATE INDEX gateway_content_archive_ready_idx ON public.gateway_content_history USING btree (target, GREATEST(archive_at, retry_at), request_id) WHERE ((archive_at IS NOT NULL) AND (input IS NOT NULL) AND (digest IS NULL) AND (purged_at IS NULL) AND (purge_requested_at IS NULL));

CREATE INDEX gateway_content_expiry_ready_idx ON public.gateway_content_history USING btree (expires_at, request_id) WHERE ((purged_at IS NULL) AND (purge_requested_at IS NULL));

CREATE INDEX gateway_content_fenced_purge_ready_idx ON public.gateway_content_history USING btree (target, fenced_purge_at, request_id) WHERE ((fenced_purge_at IS NOT NULL) AND (purged_at IS NULL));

CREATE INDEX gateway_content_purge_ready_idx ON public.gateway_content_history USING btree (target, GREATEST(purge_requested_at, retry_at), request_id) WHERE ((purged_at IS NULL) AND (input IS NULL) AND (purge_requested_at IS NOT NULL));

CREATE INDEX gateway_content_restores_claim_order_idx ON public.gateway_content_restores USING btree (check_at, request_id, slot) WHERE (state = 'pending'::text);

CREATE INDEX gateway_content_restores_claim_window_idx ON public.gateway_content_restores USING gist (tsrange((check_at AT TIME ZONE 'UTC'::text), GREATEST((check_at AT TIME ZONE 'UTC'::text), ((requested_at AT TIME ZONE 'UTC'::text) + '48:00:00'::interval)))) WHERE (state = 'pending'::text);

CREATE INDEX gateway_cost_reconciliation_alerts_idx ON public.gateway_cost_reconciliation USING btree (alert_sequence DESC) WHERE ((state <> ALL (ARRAY['pending'::text, 'matched'::text])) AND (review_status <> 'closed'::text));

CREATE INDEX gateway_cost_reconciliation_due_idx ON public.gateway_cost_reconciliation USING btree (next_check_at, request_sid);

CREATE INDEX gateway_craft_wallet_jobs_due ON public.gateway_craft_wallet_jobs USING btree (retry_after, request_id) WHERE (state = ANY (ARRAY['pending'::text, 'held'::text]));

CREATE INDEX gateway_credit_active_holds ON public.gateway_credit_holds USING btree (account_id, request_id) WHERE (status = 'held'::text);

CREATE INDEX gateway_credit_postings_by_account ON public.gateway_credit_postings USING btree (account_id, posted_at);

CREATE INDEX gateway_evaluation_suite_slugs_idx ON public.gateway_evaluation_suite_versions USING btree (account_id, project_id, client_key, slug) WHERE (revision = 1);

CREATE INDEX gateway_export_client_events_idx ON public.gateway_export_events USING btree (account_id, project_id, client_ref, published_seq) WHERE (published_seq IS NOT NULL);

CREATE UNIQUE INDEX gateway_export_creation_receipt_idx ON public.gateway_export_snapshots USING btree (account_id, project_id, requested_by, creation_key_digest) WHERE (creation_key_digest IS NOT NULL);

CREATE INDEX gateway_export_pending_idx ON public.gateway_export_events USING btree (sid) WHERE (published_seq IS NULL);

CREATE INDEX gateway_export_project_pending_idx ON public.gateway_export_events USING btree (account_id, project_id, sid) WHERE (published_seq IS NULL);

CREATE INDEX gateway_export_snapshots_created_page_idx ON public.gateway_export_snapshots USING btree (account_id, project_id, created_at DESC, id DESC) WHERE (NOT automatic_archive);

CREATE INDEX gateway_export_snapshots_project_idx ON public.gateway_export_snapshots USING btree (account_id, project_id, id DESC);

CREATE UNIQUE INDEX gateway_fal_accepted_handle_idx ON public.gateway_provider_runs USING btree (binding_digest, upstream_handle) WHERE (accepted_at IS NOT NULL);

CREATE INDEX gateway_inference_apps_project_idx ON public.gateway_inference_apps USING btree (account_id, project_id, principal_id);

CREATE INDEX gateway_inference_authorizations_app_idx ON public.gateway_inference_authorizations USING btree (principal_id, decided_at);

CREATE INDEX gateway_managed_files_cleanup_idx ON public.gateway_managed_files USING btree (target, cleanup_at) WHERE (cleanup_at IS NOT NULL);

CREATE INDEX gateway_management_keys_created_page_idx ON public.gateway_management_keys USING btree (account_id, project_id, created_at DESC, id DESC);

CREATE INDEX gateway_management_keys_recent_idx ON public.gateway_management_keys USING btree (account_id, project_id, id DESC);

CREATE INDEX gateway_mcp_grants_user_created_idx ON public.gateway_mcp_grants USING btree (user_id, created_at DESC);

CREATE INDEX gateway_project_keys_created_page_idx ON public.gateway_project_keys USING btree (account_id, project_id, created_at DESC, id COLLATE "C" DESC) WHERE (workload_binding IS NULL);

CREATE INDEX gateway_project_keys_principal_idx ON public.gateway_project_keys USING btree (account_id, project_id, principal_id);

CREATE INDEX gateway_project_keys_workload_expiry_idx ON public.gateway_project_keys USING btree (account_id, project_id, principal_id, expires_at) WHERE (workload_binding IS NOT NULL);

CREATE UNIQUE INDEX gateway_projects_default_idx ON public.gateway_projects USING btree (account_id) WHERE is_default;

CREATE INDEX gateway_provider_active_expiry_idx ON public.gateway_provider_runs USING btree (LEAST(poll_deadline,
CASE
    WHEN (accepted_at IS NULL) THEN lease_until
    ELSE NULL::timestamp with time zone
END), request_id) WHERE (LEAST(poll_deadline,
CASE
    WHEN (accepted_at IS NULL) THEN lease_until
    ELSE NULL::timestamp with time zone
END) IS NOT NULL);

CREATE INDEX gateway_provider_attempts_pending_idx ON public.gateway_provider_attempts USING btree (complete_after, request_id) WHERE ((completed_at IS NULL) AND (canceled_at IS NULL));

CREATE INDEX gateway_provider_dispatch_account_time_idx ON public.gateway_provider_dispatch_evidence USING btree (account_id, provider, authorized_at DESC, id DESC);

CREATE INDEX gateway_provider_dispatch_partition_idx ON public.gateway_requests USING btree (((sid % (4)::bigint)), dispatch_after, sid) WHERE ((adapter = ANY (ARRAY['openai_compatible_chat'::text, 'connector_queue'::text])) AND (dispatched_at IS NULL) AND (failed_at IS NULL) AND (canceled_at IS NULL));

CREATE INDEX gateway_provider_dispatch_project_time_idx ON public.gateway_provider_dispatch_evidence USING btree (account_id, project_id, provider, authorized_at DESC, id DESC);

CREATE INDEX gateway_provider_dispatch_request_idx ON public.gateway_provider_dispatch_evidence USING btree (request_id);

CREATE INDEX gateway_provider_lease_idx ON public.gateway_provider_runs USING btree (lease_until) WHERE (lease_until IS NOT NULL);

CREATE INDEX gateway_provider_pending_idx ON public.gateway_requests USING btree (dispatch_after, sid) WHERE ((adapter <> 'mock'::text) AND (dispatched_at IS NULL) AND (canceled_at IS NULL));

CREATE INDEX gateway_provider_poll_idx ON public.gateway_provider_runs USING btree (poll_after, request_id) WHERE (poll_after IS NOT NULL);

CREATE INDEX gateway_provider_poll_ready_idx ON public.gateway_provider_runs USING btree (binding_digest, GREATEST(poll_after, poll_retry_after, lease_until), request_id) WHERE (poll_after IS NOT NULL);

CREATE INDEX gateway_provider_queued_expiry_idx ON public.gateway_requests USING btree (LEAST(created_at, dispatch_after), id) WHERE ((dispatched_at IS NULL) AND (num_nonnulls(succeeded_at, failed_at, canceled_at) = 0));

CREATE INDEX gateway_provider_result_expiry_idx ON public.gateway_provider_runs USING btree (result_expires_at, request_id) WHERE (result_expires_at IS NOT NULL);

CREATE INDEX gateway_provider_retired_keys_idx ON public.gateway_provider_credentials USING btree (retired_at) WHERE ((encrypted_key IS NOT NULL) AND (retired_at IS NOT NULL));

CREATE INDEX gateway_queue_cooldowns_expiry ON public.gateway_queue_cooldowns USING btree (available_after);

CREATE INDEX gateway_request_metadata_expiry_idx ON public.gateway_request_metadata USING btree (expires_at, request_id);

CREATE INDEX gateway_request_session_client_window_idx ON public.gateway_requests USING btree (account_id, project_id, client_ref, created_at DESC, sid DESC) WHERE ((chat_session_group_id IS NOT NULL) AND (client_ref IS NOT NULL));

CREATE INDEX gateway_request_session_group_window_idx ON public.gateway_requests USING btree (account_id, project_id, chat_session_group_id, created_at DESC, sid DESC) WHERE (chat_session_group_id IS NOT NULL);

CREATE INDEX gateway_request_session_window_idx ON public.gateway_requests USING btree (account_id, project_id, created_at DESC, sid DESC) WHERE (chat_session_group_id IS NOT NULL);

CREATE INDEX gateway_requests_account_month_idx ON public.gateway_requests USING btree (account_id, created_at);

CREATE INDEX gateway_requests_active_scope_idx ON public.gateway_requests USING btree (account_id, project_id, provider) WHERE (num_nonnulls(succeeded_at, failed_at, canceled_at) = 0);

CREATE INDEX gateway_requests_admitting_key_idx ON public.gateway_requests USING btree (account_id, project_id, admitting_key_id, created_at DESC) WHERE (admitting_key_id IS NOT NULL);

CREATE INDEX gateway_requests_app_history_idx ON public.gateway_requests USING btree (account_id, project_id, app_ref, sid DESC) WHERE (app_ref IS NOT NULL);

CREATE INDEX gateway_requests_caller_trace_id_idx ON public.gateway_requests USING btree (account_id, project_id, caller_trace_id, sid DESC) WHERE (caller_trace_id IS NOT NULL);

CREATE INDEX gateway_requests_chat_route_performance_idx ON public.gateway_requests USING btree (account_id, project_id, COALESCE(client_ref, ''::text), jsonb_hash_extended((quote #> '{input,workload}'::text[]), (0)::bigint), created_at DESC, sid DESC) WHERE ((adapter = 'openai_compatible_chat'::text) AND (provider_submit_started_at IS NOT NULL) AND ((succeeded_at IS NOT NULL) OR (uncertain_at IS NOT NULL) OR (failed_at IS NOT NULL)));

CREATE INDEX gateway_requests_client_idx ON public.gateway_requests USING btree (account_id, project_id, client_ref, sid DESC);

CREATE INDEX gateway_requests_client_month_idx ON public.gateway_requests USING btree (account_id, project_id, client_ref, created_at) WHERE (client_ref IS NOT NULL);

CREATE INDEX gateway_requests_credential_history_idx ON public.gateway_requests USING btree (account_id, project_id, admitting_key_id, sid DESC) WHERE (admitting_key_id IS NOT NULL);

CREATE INDEX gateway_requests_credential_idx ON public.gateway_requests USING btree (account_id, provider_credential_scope_id, adapter, provider_credential_binding_slot, provider_credential_version) WHERE (provider_credential_version IS NOT NULL);

CREATE INDEX gateway_requests_exception_history_idx ON public.gateway_requests USING btree (account_id, project_id, sid DESC) WHERE ((failed_at IS NOT NULL) OR (canceled_at IS NOT NULL) OR (uncertain_at IS NOT NULL));

CREATE INDEX gateway_requests_history_idx ON public.gateway_requests USING btree (account_id, project_id, sid DESC);

CREATE INDEX gateway_requests_key_actor_history_idx ON public.gateway_requests USING btree (account_id, project_id, actor_id, sid DESC);

CREATE INDEX gateway_requests_pending_idx ON public.gateway_requests USING btree (dispatch_after, sid) WHERE ((dispatched_at IS NULL) AND (canceled_at IS NULL));

CREATE INDEX gateway_requests_principal_month_idx ON public.gateway_requests USING btree (account_id, project_id, actor_id, created_at) WHERE ("left"(actor_id, 4) = 'svc_'::text);

CREATE INDEX gateway_requests_recent_model_success_idx ON public.gateway_requests USING btree (model, succeeded_at, account_id) WHERE ((succeeded_at IS NOT NULL) AND (adapter <> 'mock'::text));

CREATE INDEX gateway_requests_route_performance_idx ON public.gateway_requests USING btree (account_id, project_id, COALESCE(client_ref, ''::text), jsonb_hash_extended((quote #> '{input,workload}'::text[]), (0)::bigint), created_at DESC, sid DESC) WHERE ((adapter = ANY (ARRAY['fal_queue'::text, 'kinovi_queue'::text, 'connector_queue'::text])) AND ((succeeded_at IS NOT NULL) OR (uncertain_at IS NOT NULL) OR (failed_at IS NOT NULL)));

CREATE INDEX gateway_requests_trace_baseline_idx ON public.gateway_requests USING btree (account_id, project_id, COALESCE(client_ref, ''::text), COALESCE(app_ref, ''::text), model, provider, adapter, created_at DESC, sid DESC) WHERE (succeeded_at IS NOT NULL);

CREATE INDEX gateway_requests_trace_id_idx ON public.gateway_requests USING btree (account_id, project_id, trace_id, sid DESC) WHERE (trace_id IS NOT NULL);

CREATE INDEX gateway_requests_usage_window_idx ON public.gateway_requests USING btree (account_id, project_id, created_at);

CREATE INDEX gateway_requests_workflow_app_budget_idx ON public.gateway_requests USING btree (account_id, project_id, workflow_app_id, workflow_budget_month_start) WHERE (workflow_app_id IS NOT NULL);

CREATE INDEX gateway_requests_workflow_budget_month_idx ON public.gateway_requests USING btree (account_id, workflow_budget_month_start, project_id) WHERE (workflow_budget_month_start IS NOT NULL);

CREATE INDEX gateway_response_cache_activity_credential ON public.gateway_response_cache_activity USING btree (account_id, project_id, credential_id, day);

CREATE INDEX gateway_response_cache_activity_expiry ON public.gateway_response_cache_activity USING btree (day);

CREATE INDEX gateway_response_context_expiry_idx ON public.gateway_response_context USING btree (expires_at, request_id);

CREATE INDEX gateway_response_context_parent_idx ON public.gateway_response_context USING btree (parent_request_id) WHERE (parent_request_id IS NOT NULL);

CREATE INDEX gateway_saved_usage_reports_scope_idx ON public.gateway_saved_usage_reports USING btree (account_id, project_id, client_ref, id) WHERE (retired_at IS NULL);

CREATE UNIQUE INDEX gateway_webhook_active_budget_destination ON public.gateway_webhook_subscriptions USING btree (account_id, project_id, destination_id, client_ref) NULLS NOT DISTINCT WHERE ((format = 'budget'::text) AND (revoked_at IS NULL));

CREATE UNIQUE INDEX gateway_webhook_active_catalog_destination ON public.gateway_webhook_subscriptions USING btree (account_id, project_id, destination_id, catalog_channel) WHERE ((format = 'catalog'::text) AND (revoked_at IS NULL));

CREATE UNIQUE INDEX gateway_webhook_active_trace_destination ON public.gateway_webhook_subscriptions USING btree (account_id, project_id, destination_id, client_ref) NULLS NOT DISTINCT WHERE ((format = 'otlp'::text) AND (revoked_at IS NULL));

CREATE UNIQUE INDEX gateway_webhook_active_workflow_app ON public.gateway_webhook_subscriptions USING btree (workflow_app_id) WHERE ((workflow_app_id IS NOT NULL) AND (revoked_at IS NULL));

CREATE UNIQUE INDEX gateway_webhook_budget_alert_delivery_once ON public.gateway_webhook_deliveries USING btree (budget_alert_id, subscription_id) WHERE (budget_alert_id IS NOT NULL);

CREATE INDEX gateway_webhook_catalog_cursor ON public.gateway_webhook_subscriptions USING btree (catalog_channel, catalog_cursor, id) WHERE ((format = 'catalog'::text) AND (revoked_at IS NULL));

CREATE UNIQUE INDEX gateway_webhook_catalog_delivery_once ON public.gateway_webhook_deliveries USING btree (subscription_id, catalog_sequence) WHERE (catalog_sequence IS NOT NULL);

CREATE INDEX gateway_webhook_cooldowns_expiry ON public.gateway_webhook_cooldowns USING btree (available_after);

CREATE UNIQUE INDEX gateway_webhook_creation_receipt ON public.gateway_webhook_subscriptions USING btree (account_id, project_id, creation_receipt_digest) WHERE (creation_receipt_digest IS NOT NULL);

CREATE INDEX gateway_webhook_dead_time_idx ON public.gateway_webhook_deliveries USING btree (finished_at) WHERE (state = 'dead'::text);

CREATE INDEX gateway_webhook_deliveries_occurred_page_idx ON public.gateway_webhook_deliveries USING btree (project_id, occurred_at DESC, id DESC);

CREATE INDEX gateway_webhook_due_idx ON public.gateway_webhook_deliveries USING btree (available_at, id) WHERE (state = ANY (ARRAY['pending'::text, 'sending'::text]));

CREATE UNIQUE INDEX gateway_webhook_one_delivery_per_sink ON public.gateway_webhook_deliveries USING btree (request_id, subscription_id);

CREATE UNIQUE INDEX gateway_webhook_one_event_per_request ON public.gateway_webhook_deliveries USING btree (request_id) WHERE (format = 'event'::text);

CREATE INDEX gateway_webhook_project_history_idx ON public.gateway_webhook_deliveries USING btree (project_id, id DESC);

CREATE INDEX gateway_webhook_recent_tests ON public.gateway_webhook_deliveries USING btree (project_id, occurred_at DESC) WHERE is_test;

CREATE INDEX gateway_webhook_subscription_close_idx ON public.gateway_webhook_deliveries USING btree (subscription_id, public.gateway_webhook_close_at(available_at, deadline_at, (attempt_count - attempt_baseline)), available_at, id) WHERE ((state = ANY (ARRAY['pending'::text, 'sending'::text])) AND (subscription_id IS NOT NULL));

CREATE INDEX gateway_webhook_subscription_due_idx ON public.gateway_webhook_deliveries USING btree (subscription_id, available_at, id) WHERE ((state = ANY (ARRAY['pending'::text, 'sending'::text])) AND (subscription_id IS NOT NULL));

CREATE INDEX gateway_webhook_subscriptions_created_page_idx ON public.gateway_webhook_subscriptions USING btree (account_id, project_id, created_at DESC, id DESC);

CREATE UNIQUE INDEX gateway_webhook_test_receipt ON public.gateway_webhook_deliveries USING btree (subscription_id, test_receipt_digest) WHERE is_test;

CREATE INDEX inbound_webhooks_object_idx ON ONLY public.inbound_webhooks USING btree (object_id);

CREATE INDEX inbound_webhooks_default_object_id_idx ON public.inbound_webhooks_default USING btree (object_id);

CREATE INDEX inbound_webhooks_event_idx ON ONLY public.inbound_webhooks USING btree (provider, event_id);

CREATE INDEX inbound_webhooks_default_provider_event_id_idx ON public.inbound_webhooks_default USING btree (provider, event_id);

CREATE UNIQUE INDEX invitations_one_live_per_account_email ON public.invitations USING btree (account_id, email) WHERE ((accepted_at IS NULL) AND (revoked_at IS NULL));

CREATE INDEX invoices_account_period ON public.invoices USING btree (account_id, period_start DESC);

CREATE INDEX job_slices_job_idx ON public.job_slices USING btree (job_id);

CREATE INDEX job_slices_pollable_idx ON public.job_slices USING btree (sid) WHERE (status = 'running'::text);

CREATE INDEX job_slices_provider_jobid_idx ON public.job_slices USING btree (provider_job_id);

CREATE INDEX jobs_account_created_idx ON public.jobs USING btree (account_id, created_at DESC);

CREATE INDEX jobs_account_enduser_idx ON public.jobs USING btree (account_id, end_user_id, created_at) WHERE (end_user_id IS NOT NULL);

CREATE INDEX jobs_account_status_idx ON public.jobs USING btree (account_id, status);

CREATE INDEX jobs_dispatch_due_idx ON public.jobs USING btree (sid) WHERE (status = 'queued'::text);

CREATE INDEX jobs_pollable_idx ON public.jobs USING btree (sid) WHERE (status = 'running'::text);

CREATE INDEX jobs_provider_jobid_idx ON public.jobs USING btree (provider, provider_job_id);

CREATE INDEX jobs_status_expires_idx ON public.jobs USING btree (status, expires_at);

CREATE INDEX legal_acceptances_account_doc_idx ON public.legal_acceptances USING btree (account_id, document, created_at DESC);

CREATE INDEX legal_acceptances_user_doc_idx ON public.legal_acceptances USING btree (user_id, document, created_at DESC);

CREATE INDEX model_review_briefs_pending_idx ON public.model_review_briefs USING btree (refresh_after, model) WHERE ((baseline IS NULL) OR (revision > published_revision));

CREATE INDEX model_reviews_public_page_idx ON public.model_reviews USING btree (model, sid DESC) WHERE (review_text IS NOT NULL);

CREATE INDEX password_resets_bound_token_idx ON public.password_resets USING btree (token_hash) WHERE ((identity_generation IS NOT NULL) AND (used_at IS NULL));

CREATE INDEX password_resets_recent_issue_idx ON public.password_resets USING btree (user_id, created_at DESC) WHERE (identity_generation IS NOT NULL);

CREATE UNIQUE INDEX payment_methods_one_default ON public.payment_methods USING btree (account_id) WHERE (is_default AND (status = 'active'::text));

CREATE INDEX provider_calls_job_idx ON ONLY public.provider_calls USING btree (job_id);

CREATE INDEX provider_calls_default_job_id_idx ON public.provider_calls_default USING btree (job_id);

CREATE INDEX provider_calls_provider_jobid_idx ON ONLY public.provider_calls USING btree (provider_job_id) WHERE (provider_job_id IS NOT NULL);

CREATE INDEX provider_calls_default_provider_job_id_idx ON public.provider_calls_default USING btree (provider_job_id) WHERE (provider_job_id IS NOT NULL);

CREATE INDEX queue_tasks_worker_loop_idx ON public.queue_tasks USING btree (status, run_at, priority);

CREATE INDEX request_logs_account_created_idx ON ONLY public.request_logs USING btree (account_id, created_at);

CREATE INDEX request_logs_default_account_id_created_at_idx ON public.request_logs_default USING btree (account_id, created_at);

CREATE INDEX request_logs_job_idx ON ONLY public.request_logs USING btree (job_id);

CREATE INDEX request_logs_default_job_id_idx ON public.request_logs_default USING btree (job_id);

CREATE INDEX sessions_user_idx ON public.sessions USING btree (user_id);

CREATE INDEX storage_craft_asset_imports_expiry ON public.storage_craft_asset_imports USING btree (expires_at);

CREATE INDEX user_audit_logs_user_created_idx ON public.user_audit_logs USING btree (user_id, created_at DESC);

CREATE INDEX user_audit_logs_user_created_orgvis_idx ON public.user_audit_logs USING btree (user_id, created_at DESC) WHERE is_org_visible;

CREATE INDEX webhook_deliveries_account_created_idx ON ONLY public.webhook_deliveries USING btree (account_id, created_at);

CREATE INDEX webhook_deliveries_default_account_id_created_at_idx ON public.webhook_deliveries_default USING btree (account_id, created_at);

CREATE INDEX webhook_deliveries_job_idx ON ONLY public.webhook_deliveries USING btree (job_id);

CREATE INDEX webhook_deliveries_default_job_id_idx ON public.webhook_deliveries_default USING btree (job_id);

CREATE INDEX workflow_keys_app_idx ON public.workflow_keys USING btree (account_id, project_id, workflow_id, app_id);

CREATE INDEX workflow_runs_activity_idx ON public.workflow_runs USING btree (account_id, project_id, created_at DESC, id DESC);

CREATE INDEX workflow_runs_budget_month_idx ON public.workflow_runs USING btree (account_id, budget_month_start, project_id) WHERE ((budget_remaining_usd_nanos > 0) AND (status = ANY (ARRAY['queued'::text, 'running'::text, 'reconciling'::text])));

CREATE INDEX workflow_runs_deadline_idx ON public.workflow_runs USING btree (deadline, id) WHERE (status = ANY (ARRAY['queued'::text, 'running'::text, 'reconciling'::text]));

CREATE INDEX workflow_runs_operations_active_idx ON public.workflow_runs USING btree (account_id, project_id) WHERE (status = ANY (ARRAY['queued'::text, 'running'::text, 'reconciling'::text]));

CREATE INDEX workflow_runs_operations_project_terminal_idx ON public.workflow_runs USING btree (account_id, project_id, updated_at DESC, id DESC) INCLUDE (status, created_at) WHERE (status = ANY (ARRAY['succeeded'::text, 'failed'::text, 'canceled'::text, 'expired'::text]));

CREATE INDEX workflow_runs_operations_terminal_idx ON public.workflow_runs USING btree (account_id, updated_at DESC, id DESC) INCLUDE (status, created_at) WHERE (status = ANY (ARRAY['succeeded'::text, 'failed'::text, 'canceled'::text, 'expired'::text]));

CREATE INDEX workflow_runs_project_idx ON public.workflow_runs USING btree (account_id, project_id, workflow_id, created_at DESC, id);

CREATE INDEX workflow_runs_queue_idx ON public.workflow_runs USING btree (next_at, id) WHERE (status = ANY (ARRAY['queued'::text, 'running'::text, 'reconciling'::text]));

CREATE INDEX workflow_runs_release_idx ON public.workflow_runs USING btree (account_id, project_id, workflow_id, draft_revision) WHERE ((status = 'succeeded'::text) AND (version IS NULL));

CREATE INDEX workflow_uploads_expiry_idx ON public.workflow_uploads USING btree (expires_at, id);

CREATE INDEX workflow_uploads_scope_idx ON public.workflow_uploads USING btree (account_id, project_id, workflow_id);

CREATE INDEX workflows_project_idx ON public.workflows USING btree (account_id, project_id, updated_at DESC, id);

ALTER INDEX public.inbound_webhooks_object_idx ATTACH PARTITION public.inbound_webhooks_default_object_id_idx;

ALTER INDEX public.inbound_webhooks_pkey ATTACH PARTITION public.inbound_webhooks_default_pkey;

ALTER INDEX public.inbound_webhooks_event_idx ATTACH PARTITION public.inbound_webhooks_default_provider_event_id_idx;

ALTER INDEX public.provider_calls_job_idx ATTACH PARTITION public.provider_calls_default_job_id_idx;

ALTER INDEX public.provider_calls_pkey ATTACH PARTITION public.provider_calls_default_pkey;

ALTER INDEX public.provider_calls_provider_jobid_idx ATTACH PARTITION public.provider_calls_default_provider_job_id_idx;

ALTER INDEX public.request_logs_account_created_idx ATTACH PARTITION public.request_logs_default_account_id_created_at_idx;

ALTER INDEX public.request_logs_job_idx ATTACH PARTITION public.request_logs_default_job_id_idx;

ALTER INDEX public.request_logs_pkey ATTACH PARTITION public.request_logs_default_pkey;

ALTER INDEX public.webhook_deliveries_account_created_idx ATTACH PARTITION public.webhook_deliveries_default_account_id_created_at_idx;

ALTER INDEX public.webhook_deliveries_job_idx ATTACH PARTITION public.webhook_deliveries_default_job_id_idx;

ALTER INDEX public.webhook_deliveries_pkey ATTACH PARTITION public.webhook_deliveries_default_pkey;

CREATE STATISTICS public.gateway_request_adapter_lifecycle_stats ON adapter, num_nonnulls(succeeded_at, failed_at, canceled_at) FROM public.gateway_requests;

-- Foreign keys

ALTER TABLE ONLY public.gateway_adapter_billing_observations
    ADD CONSTRAINT gateway_adapter_billing_observations_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_archives
    ADD CONSTRAINT gateway_archives_account_id_project_id_export_id_fkey FOREIGN KEY (account_id, project_id, export_id) REFERENCES public.gateway_export_snapshots(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_archives
    ADD CONSTRAINT gateway_archives_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_artifact_objects
    ADD CONSTRAINT gateway_artifact_objects_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id);

ALTER TABLE ONLY public.gateway_artifacts
    ADD CONSTRAINT gateway_artifacts_bucket_object_fk FOREIGN KEY (request_id, bucket_key) REFERENCES public.gateway_artifact_objects(request_id, object_key);

ALTER TABLE ONLY public.gateway_artifacts
    ADD CONSTRAINT gateway_artifacts_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_assets
    ADD CONSTRAINT gateway_assets_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_assets
    ADD CONSTRAINT gateway_assets_managed_key_fkey FOREIGN KEY (managed_key) REFERENCES public.gateway_managed_files(object_key);

ALTER TABLE ONLY public.gateway_budget_alerts
    ADD CONSTRAINT gateway_budget_alerts_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_budget_alerts
    ADD CONSTRAINT gateway_budget_alerts_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_catalog_rate_conflicts
    ADD CONSTRAINT gateway_catalog_rate_conflicts_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_catalog_rate_verifications
    ADD CONSTRAINT gateway_catalog_rate_verifications_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_catalog_releases
    ADD CONSTRAINT gateway_catalog_releases_channel_previous_sequence_fkey FOREIGN KEY (channel, previous_sequence) REFERENCES public.gateway_catalog_releases(channel, sequence);

ALTER TABLE ONLY public.gateway_catalog_watches
    ADD CONSTRAINT gateway_catalog_watches_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_catalog_watches
    ADD CONSTRAINT gateway_catalog_watches_channel_read_through_fkey FOREIGN KEY (channel, read_through) REFERENCES public.gateway_catalog_releases(channel, sequence);

ALTER TABLE ONLY public.gateway_catalog_watches
    ADD CONSTRAINT gateway_catalog_watches_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_chat_deltas
    ADD CONSTRAINT gateway_chat_deltas_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_content_history
    ADD CONSTRAINT gateway_chat_history_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id);

ALTER TABLE ONLY public.gateway_chat_preset_versions
    ADD CONSTRAINT gateway_chat_preset_versions_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_chat_response_cache
    ADD CONSTRAINT gateway_chat_response_cache_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_chat_session_routes
    ADD CONSTRAINT gateway_chat_session_routes_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_checkout_topups
    ADD CONSTRAINT gateway_checkout_topups_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id);

ALTER TABLE ONLY public.gateway_classification_labels
    ADD CONSTRAINT gateway_classification_labels_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_classifications(request_id);

ALTER TABLE ONLY public.gateway_classifications
    ADD CONSTRAINT gateway_classifications_account_id_project_id_slug_revisio_fkey FOREIGN KEY (account_id, project_id, slug, revision) REFERENCES public.gateway_classifier_versions(account_id, project_id, slug, revision);

ALTER TABLE ONLY public.gateway_classifications
    ADD CONSTRAINT gateway_classifications_parent_id_fkey FOREIGN KEY (parent_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_classifications
    ADD CONSTRAINT gateway_classifications_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_classifier_versions
    ADD CONSTRAINT gateway_classifier_versions_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_client_budgets
    ADD CONSTRAINT gateway_client_budgets_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_connector_completions
    ADD CONSTRAINT gateway_connector_completions_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_content_restores
    ADD CONSTRAINT gateway_content_restores_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_content_history(request_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_cost_reconciliation_history
    ADD CONSTRAINT gateway_cost_reconciliation_history_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_cost_reconciliation(request_id);

ALTER TABLE ONLY public.gateway_cost_reconciliation
    ADD CONSTRAINT gateway_cost_reconciliation_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_cost_reconciliation_reviews
    ADD CONSTRAINT gateway_cost_reconciliation_reviews_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_cost_reconciliation(request_id);

ALTER TABLE ONLY public.gateway_craft_wallet_jobs
    ADD CONSTRAINT gateway_craft_wallet_jobs_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_credit_holds
    ADD CONSTRAINT gateway_credit_holds_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.gateway_credit_accounts(account_id);

ALTER TABLE ONLY public.gateway_credit_holds
    ADD CONSTRAINT gateway_credit_holds_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_credit_postings
    ADD CONSTRAINT gateway_credit_postings_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.gateway_credit_accounts(account_id);

ALTER TABLE ONLY public.gateway_credit_postings
    ADD CONSTRAINT gateway_credit_postings_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_credit_holds(request_id);

ALTER TABLE ONLY public.gateway_dispatch_controls
    ADD CONSTRAINT gateway_dispatch_controls_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id);

ALTER TABLE ONLY public.gateway_dispatch_offer_holds
    ADD CONSTRAINT gateway_dispatch_offer_holds_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.gateway_dispatch_controls(account_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_dispatch_offer_holds
    ADD CONSTRAINT gateway_dispatch_offer_holds_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_evaluation_batch_bindings
    ADD CONSTRAINT gateway_evaluation_batch_bind_account_id_project_id_client_fkey FOREIGN KEY (account_id, project_id, client_key, slug, revision) REFERENCES public.gateway_evaluation_suite_versions(account_id, project_id, client_key, slug, revision) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_evaluation_batch_bindings
    ADD CONSTRAINT gateway_evaluation_batch_bindings_batch_id_fkey FOREIGN KEY (batch_id) REFERENCES public.gateway_inference_batches(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_evaluation_suite_versions
    ADD CONSTRAINT gateway_evaluation_suite_versions_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_account_id_project_id_archive_id_fkey FOREIGN KEY (account_id, project_id, archive_id) REFERENCES public.gateway_archives(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_export_events
    ADD CONSTRAINT gateway_export_events_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_export_heads
    ADD CONSTRAINT gateway_export_heads_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_export_snapshots
    ADD CONSTRAINT gateway_export_snapshots_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_fal_callbacks
    ADD CONSTRAINT gateway_fal_callbacks_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_inference_apps
    ADD CONSTRAINT gateway_inference_apps_account_id_project_id_principal_id_fkey FOREIGN KEY (account_id, project_id, principal_id) REFERENCES public.gateway_service_principals(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_inference_authorizations
    ADD CONSTRAINT gateway_inference_authorizati_account_id_project_id_princi_fkey FOREIGN KEY (account_id, project_id, principal_id) REFERENCES public.gateway_inference_apps(account_id, project_id, principal_id);

ALTER TABLE ONLY public.gateway_management_key_receipts
    ADD CONSTRAINT gateway_management_key_receip_account_id_project_id_manage_fkey FOREIGN KEY (account_id, project_id, management_key_id) REFERENCES public.gateway_management_keys(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_management_key_receipts
    ADD CONSTRAINT gateway_management_key_receipts_issued_key_id_fkey FOREIGN KEY (issued_key_id) REFERENCES public.gateway_project_keys(id);

ALTER TABLE ONLY public.gateway_management_keys
    ADD CONSTRAINT gateway_management_keys_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_project_grants
    ADD CONSTRAINT gateway_project_grants_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_project_keys
    ADD CONSTRAINT gateway_project_keys_account_id_project_id_principal_id_fkey FOREIGN KEY (account_id, project_id, principal_id) REFERENCES public.gateway_service_principals(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_projects
    ADD CONSTRAINT gateway_projects_attached_principal_fkey FOREIGN KEY (account_id, id, attached_principal_id) REFERENCES public.gateway_service_principals(account_id, project_id, id) ON DELETE SET NULL (attached_principal_id);

ALTER TABLE ONLY public.gateway_provider_attempts
    ADD CONSTRAINT gateway_provider_attempts_account_id_request_id_fkey FOREIGN KEY (account_id, request_id) REFERENCES public.gateway_requests(account_id, id);

ALTER TABLE ONLY public.gateway_provider_credentials
    ADD CONSTRAINT gateway_provider_credentials_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id);

ALTER TABLE ONLY public.gateway_provider_credentials
    ADD CONSTRAINT gateway_provider_credentials_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_provider_dispatch_evidence
    ADD CONSTRAINT gateway_provider_dispatch_evidence_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_provider_dispatch_evidence
    ADD CONSTRAINT gateway_provider_dispatch_evidence_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_provider_runs
    ADD CONSTRAINT gateway_provider_runs_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_provider_workflow_frames
    ADD CONSTRAINT gateway_provider_workflow_frames_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_provider_runs(request_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_queue_cooldowns
    ADD CONSTRAINT gateway_queue_cooldowns_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_queue_turns
    ADD CONSTRAINT gateway_queue_turns_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.gateway_projects(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_request_metadata
    ADD CONSTRAINT gateway_request_metadata_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_account_id_project_id_webhook_subscriptio_fkey FOREIGN KEY (account_id, project_id, webhook_subscription_id) REFERENCES public.gateway_webhook_subscriptions(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_requests
    ADD CONSTRAINT gateway_requests_credential_pin_fkey FOREIGN KEY (account_id, provider_credential_scope_id, adapter, provider_credential_binding_slot, provider_credential_version) REFERENCES public.gateway_provider_credentials(account_id, scope_id, adapter, binding_slot, version);

ALTER TABLE ONLY public.gateway_response_cache_activity
    ADD CONSTRAINT gateway_response_cache_activity_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_response_context
    ADD CONSTRAINT gateway_response_context_parent_request_id_fkey FOREIGN KEY (parent_request_id) REFERENCES public.gateway_requests(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_response_context
    ADD CONSTRAINT gateway_response_context_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_routing_policies
    ADD CONSTRAINT gateway_routing_policies_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id);

ALTER TABLE ONLY public.gateway_routing_policies
    ADD CONSTRAINT gateway_routing_policies_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_saved_usage_reports
    ADD CONSTRAINT gateway_saved_usage_reports_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_saved_usage_reports
    ADD CONSTRAINT gateway_saved_usage_reports_owner_user_id_fkey FOREIGN KEY (owner_user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_service_principals
    ADD CONSTRAINT gateway_service_principals_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_submission_limit_increases
    ADD CONSTRAINT gateway_submission_limit_increases_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_submission_limits
    ADD CONSTRAINT gateway_submission_limits_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gateway_supplier_settlements
    ADD CONSTRAINT gateway_supplier_settlements_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_webhook_attempts
    ADD CONSTRAINT gateway_webhook_attempts_delivery_id_fkey FOREIGN KEY (delivery_id) REFERENCES public.gateway_webhook_deliveries(id);

ALTER TABLE ONLY public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_budget_alert_id_fkey FOREIGN KEY (budget_alert_id) REFERENCES public.gateway_budget_alerts(id);

ALTER TABLE ONLY public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_catalog_channel_catalog_sequenc_fkey FOREIGN KEY (catalog_channel, catalog_sequence) REFERENCES public.gateway_catalog_releases(channel, sequence) MATCH FULL NOT VALID;

ALTER TABLE ONLY public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.gateway_requests(id);

ALTER TABLE ONLY public.gateway_webhook_deliveries
    ADD CONSTRAINT gateway_webhook_deliveries_workflow_run_id_fkey FOREIGN KEY (workflow_run_id) REFERENCES public.workflow_runs(id);

ALTER TABLE ONLY public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_account_id_project_id_workfl_fkey FOREIGN KEY (account_id, project_id, workflow_app_id) REFERENCES public.workflow_apps(account_id, project_id, id);

ALTER TABLE ONLY public.gateway_webhook_subscriptions
    ADD CONSTRAINT gateway_webhook_subscriptions_catalog_channel_catalog_curs_fkey FOREIGN KEY (catalog_channel, catalog_cursor) REFERENCES public.gateway_catalog_releases(channel, sequence) NOT VALID;

ALTER TABLE ONLY public.storage_craft_asset_imports
    ADD CONSTRAINT storage_craft_asset_imports_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.accounts(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.storage_craft_asset_imports
    ADD CONSTRAINT storage_craft_asset_imports_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.gateway_projects(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.storage_craft_asset_imports
    ADD CONSTRAINT storage_craft_asset_imports_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.workflow_apps
    ADD CONSTRAINT workflow_apps_account_id_project_id_workflow_id_fkey FOREIGN KEY (account_id, project_id, workflow_id) REFERENCES public.workflows(account_id, project_id, id);

ALTER TABLE ONLY public.workflow_keys
    ADD CONSTRAINT workflow_keys_account_id_project_id_workflow_id_app_id_fkey FOREIGN KEY (account_id, project_id, workflow_id, app_id) REFERENCES public.workflow_apps(account_id, project_id, workflow_id, id);

ALTER TABLE ONLY public.workflow_run_review_decisions
    ADD CONSTRAINT workflow_run_review_decisions_run_id_node_id_fkey FOREIGN KEY (run_id, node_id) REFERENCES public.workflow_run_review_requests(run_id, node_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.workflow_run_review_requests
    ADD CONSTRAINT workflow_run_review_requests_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.workflow_runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.workflow_runs
    ADD CONSTRAINT workflow_runs_account_id_project_id_webhook_subscription_i_fkey FOREIGN KEY (account_id, project_id, webhook_subscription_id, actor_id) REFERENCES public.gateway_webhook_subscriptions(account_id, project_id, id, workflow_app_id);

ALTER TABLE ONLY public.workflow_runs
    ADD CONSTRAINT workflow_runs_account_id_project_id_workflow_id_fkey FOREIGN KEY (account_id, project_id, workflow_id) REFERENCES public.workflows(account_id, project_id, id);

ALTER TABLE ONLY public.workflow_runs
    ADD CONSTRAINT workflow_runs_account_id_project_id_workflow_id_version_fkey FOREIGN KEY (account_id, project_id, workflow_id, version) REFERENCES public.workflow_versions(account_id, project_id, workflow_id, version);

ALTER TABLE ONLY public.workflow_tool_artifacts
    ADD CONSTRAINT workflow_tool_artifacts_managed_key_fkey FOREIGN KEY (managed_key) REFERENCES public.gateway_managed_files(object_key);

ALTER TABLE ONLY public.workflow_tool_artifacts
    ADD CONSTRAINT workflow_tool_artifacts_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.workflow_runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.workflow_uploads
    ADD CONSTRAINT workflow_uploads_account_id_project_id_workflow_id_fkey FOREIGN KEY (account_id, project_id, workflow_id) REFERENCES public.workflows(account_id, project_id, id) ON DELETE CASCADE;

ALTER TABLE ONLY public.workflow_versions
    ADD CONSTRAINT workflow_versions_account_id_project_id_workflow_id_fkey FOREIGN KEY (account_id, project_id, workflow_id) REFERENCES public.workflows(account_id, project_id, id);

ALTER TABLE ONLY public.workflows
    ADD CONSTRAINT workflows_account_id_project_id_fkey FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects(account_id, id);

ALTER TABLE ONLY public.workflows
    ADD CONSTRAINT workflows_account_id_project_id_id_active_version_fkey FOREIGN KEY (account_id, project_id, id, active_version) REFERENCES public.workflow_versions(account_id, project_id, workflow_id, version);

-- Views

CREATE VIEW public.gateway_provider_callback_receipts AS
 SELECT gateway_fal_callbacks.request_id,
    gateway_fal_callbacks.received_at,
    gateway_fal_callbacks.recovered_from,
    NULL::timestamp with time zone AS reconciled_at
   FROM public.gateway_fal_callbacks
UNION ALL
 SELECT gateway_connector_completions.request_id,
    gateway_connector_completions.received_at,
    gateway_connector_completions.recovered_from,
    gateway_connector_completions.reconciled_at
   FROM public.gateway_connector_completions;

-- Triggers

CREATE TRIGGER fail_pending_content_restore_objects AFTER UPDATE OF state ON public.gateway_content_restores FOR EACH ROW WHEN (((old.state IS DISTINCT FROM new.state) AND (new.state = 'failed'::text))) EXECUTE FUNCTION public.fail_pending_content_restore_objects();

CREATE TRIGGER gateway_account_key_lifetime BEFORE INSERT ON public.api_keys FOR EACH ROW EXECUTE FUNCTION public.gateway_limit_new_key_lifetime();

CREATE TRIGGER gateway_adapter_billing_immutable BEFORE DELETE OR UPDATE ON public.gateway_adapter_billing_observations FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TRIGGER gateway_artifacts_release_bucket_object AFTER DELETE OR UPDATE OF bucket_key ON public.gateway_artifacts FOR EACH ROW WHEN ((old.bucket_key IS NOT NULL)) EXECUTE FUNCTION public.release_gateway_artifact_object();

CREATE TRIGGER gateway_assets_release_managed_file AFTER DELETE ON public.gateway_assets FOR EACH ROW WHEN ((old.managed_key IS NOT NULL)) EXECUTE FUNCTION public.release_gateway_managed_file();

CREATE TRIGGER gateway_catalog_rate_conflict_immutable BEFORE DELETE OR UPDATE ON public.gateway_catalog_rate_conflicts FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TRIGGER gateway_catalog_rate_verification_immutable BEFORE DELETE OR UPDATE ON public.gateway_catalog_rate_verifications FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TRIGGER gateway_chat_history_clock AFTER UPDATE OF succeeded_at, failed_at, canceled_at, uncertain_at ON public.gateway_requests FOR EACH ROW WHEN ((COALESCE(new.succeeded_at, new.failed_at, new.canceled_at, new.uncertain_at) IS NOT NULL)) EXECUTE FUNCTION public.start_gateway_chat_history_clock();

CREATE TRIGGER gateway_chat_history_removal AFTER UPDATE OF content_removed_at ON public.gateway_requests FOR EACH ROW WHEN (((old.content_removed_at IS NULL) AND (new.content_removed_at IS NOT NULL))) EXECUTE FUNCTION public.remove_gateway_chat_history_input();

CREATE TRIGGER gateway_content_removal_export AFTER UPDATE OF content_removed_at ON public.gateway_requests FOR EACH ROW WHEN (((old.content_removed_at IS NULL) AND (new.content_removed_at IS NOT NULL))) EXECUTE FUNCTION public.capture_gateway_content_removal();

CREATE TRIGGER gateway_cost_reconciliation_history_immutable BEFORE DELETE OR UPDATE ON public.gateway_cost_reconciliation_history FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TRIGGER gateway_cost_reconciliation_reviews_immutable BEFORE DELETE OR UPDATE ON public.gateway_cost_reconciliation_reviews FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TRIGGER gateway_cost_reconciliation_settlement AFTER INSERT ON public.gateway_supplier_settlements FOR EACH ROW EXECUTE FUNCTION public.gateway_cost_recheck_after_settlement();

CREATE TRIGGER gateway_cost_reconciliation_track AFTER INSERT OR UPDATE OF succeeded_at, failed_at, canceled_at, uncertain_at, provider_submit_started_at, billable_dispatch_at ON public.gateway_requests FOR EACH ROW EXECUTE FUNCTION public.enqueue_gateway_cost_reconciliation();

CREATE TRIGGER gateway_craft_wallet_guard_claim BEFORE UPDATE OF guarded_dispatch_at ON public.gateway_requests FOR EACH ROW WHEN (((new.guarded_dispatch_at IS NOT NULL) AND (new.guarded_dispatch_at IS DISTINCT FROM old.guarded_dispatch_at) AND ((new.quote #>> '{funding,mode}'::text[]) = 'managed_credits'::text))) EXECUTE FUNCTION public.gateway_craft_wallet_guard_claim();

CREATE TRIGGER gateway_credit_guard_provider_send BEFORE UPDATE OF provider_submit_started_at, connector_submit_started_at ON public.gateway_requests FOR EACH ROW WHEN ((((new.quote #>> '{funding,mode}'::text[]) = 'managed_credits'::text) AND (((new.provider_submit_started_at IS NOT NULL) AND (new.provider_submit_started_at IS DISTINCT FROM old.provider_submit_started_at)) OR ((new.connector_submit_started_at IS NOT NULL) AND (new.connector_submit_started_at IS DISTINCT FROM old.connector_submit_started_at))))) EXECUTE FUNCTION public.gateway_credit_guard_provider_send();

CREATE TRIGGER gateway_credit_settle_terminal AFTER UPDATE OF succeeded_at, failed_at, canceled_at ON public.gateway_requests FOR EACH ROW WHEN ((((new.quote #>> '{funding,mode}'::text[]) = 'managed_credits'::text) AND (num_nonnulls(old.succeeded_at, old.failed_at, old.canceled_at) = 0) AND (num_nonnulls(new.succeeded_at, new.failed_at, new.canceled_at) = 1))) EXECUTE FUNCTION public.gateway_credit_settle_terminal();

CREATE TRIGGER gateway_export_app_ref BEFORE INSERT ON public.gateway_export_events FOR EACH ROW EXECUTE FUNCTION public.stamp_gateway_export_app_ref();

CREATE TRIGGER gateway_management_key_lifetime BEFORE INSERT ON public.gateway_management_keys FOR EACH ROW EXECUTE FUNCTION public.gateway_limit_new_key_lifetime();

CREATE TRIGGER gateway_project_key_lifetime BEFORE INSERT ON public.gateway_project_keys FOR EACH ROW EXECUTE FUNCTION public.gateway_limit_new_key_lifetime();

CREATE TRIGGER gateway_request_export AFTER INSERT OR UPDATE OF dispatched_at, provider_submit_started_at, succeeded_at, canceled_at, failed_at, uncertain_at ON public.gateway_requests FOR EACH ROW EXECUTE FUNCTION public.capture_gateway_request_export_trigger();

CREATE TRIGGER gateway_request_metadata_redaction AFTER UPDATE OF content_removed_at ON public.gateway_requests FOR EACH ROW WHEN (((old.content_removed_at IS NULL) AND (new.content_removed_at IS NOT NULL))) EXECUTE FUNCTION public.gateway_redact_request_metadata();

CREATE TRIGGER gateway_request_terminal_trace_broadcast AFTER UPDATE OF succeeded_at, canceled_at, failed_at ON public.gateway_requests FOR EACH ROW WHEN (((old.succeeded_at IS NULL) AND (old.canceled_at IS NULL) AND (old.failed_at IS NULL) AND ((new.succeeded_at IS NOT NULL) OR (new.canceled_at IS NOT NULL) OR (new.failed_at IS NOT NULL)))) EXECUTE FUNCTION public.enqueue_gateway_trace_broadcast();

CREATE TRIGGER gateway_request_terminal_webhook AFTER UPDATE OF succeeded_at, canceled_at, failed_at ON public.gateway_requests FOR EACH ROW WHEN (((new.webhook_subscription_id IS NOT NULL) AND (old.succeeded_at IS NULL) AND (old.canceled_at IS NULL) AND (old.failed_at IS NULL) AND ((new.succeeded_at IS NOT NULL) OR (new.canceled_at IS NOT NULL) OR (new.failed_at IS NOT NULL)))) EXECUTE FUNCTION public.enqueue_gateway_webhook();

CREATE TRIGGER gateway_response_context_redaction AFTER UPDATE OF content_removed_at ON public.gateway_requests FOR EACH ROW WHEN (((old.content_removed_at IS NULL) AND (new.content_removed_at IS NOT NULL))) EXECUTE FUNCTION public.gateway_redact_response_context();

CREATE TRIGGER gateway_supplier_settlement_export AFTER INSERT ON public.gateway_supplier_settlements FOR EACH ROW EXECUTE FUNCTION public.capture_gateway_supplier_settlement();

CREATE TRIGGER gateway_supplier_settlement_immutable BEFORE DELETE OR UPDATE ON public.gateway_supplier_settlements FOR EACH ROW EXECUTE FUNCTION public.protect_gateway_supplier_settlement();

CREATE TRIGGER gateway_supplier_settlement_sequence BEFORE INSERT ON public.gateway_supplier_settlements FOR EACH ROW EXECUTE FUNCTION public.sequence_gateway_supplier_settlement();

CREATE TRIGGER gateway_usage_export AFTER INSERT ON public.gateway_usage_observations FOR EACH ROW EXECUTE FUNCTION public.capture_gateway_usage_export_trigger();

CREATE TRIGGER gateway_webhook_delivery_project BEFORE INSERT OR UPDATE OF request_id, workflow_run_id ON public.gateway_webhook_deliveries FOR EACH ROW EXECUTE FUNCTION public.set_gateway_webhook_delivery_project();

CREATE TRIGGER provider_workflow_frame_cleanup AFTER UPDATE OF request_payload ON public.gateway_provider_runs FOR EACH ROW WHEN (((old.request_payload IS NOT NULL) AND (new.request_payload IS NULL))) EXECUTE FUNCTION public.forget_provider_workflow_frame();

CREATE TRIGGER schedule_gateway_chat_delta_cleanup
    AFTER UPDATE OF succeeded_at, failed_at, uncertain_at, canceled_at ON public.gateway_requests
    FOR EACH ROW WHEN (
        NEW.adapter IN ('openrouter_chat', 'openai_compatible_chat')
        AND (OLD.succeeded_at, OLD.failed_at, OLD.uncertain_at, OLD.canceled_at)
            IS DISTINCT FROM (NEW.succeeded_at, NEW.failed_at, NEW.uncertain_at, NEW.canceled_at)
    ) EXECUTE FUNCTION public.schedule_gateway_chat_delta_cleanup();

CREATE TRIGGER stamp_connector_receipt_lookup_anchor AFTER INSERT OR UPDATE OF error_code, upstream_handle ON public.gateway_provider_runs FOR EACH ROW WHEN (((new.receipt_lookup_anchor IS NOT NULL) OR ((new.upstream_handle IS NULL) AND (new.error_code = ANY (ARRAY['connector_submission_unconfirmed'::text, 'submission_interrupted'::text]))))) EXECUTE FUNCTION public.set_connector_receipt_lookup_anchor();

CREATE TRIGGER users_advance_password_reset_generation BEFORE UPDATE OF email, password_hash, password_version ON public.users FOR EACH ROW WHEN (((old.email IS DISTINCT FROM new.email) OR (old.password_hash IS DISTINCT FROM new.password_hash) OR (old.password_version IS DISTINCT FROM new.password_version))) EXECUTE FUNCTION public.advance_password_reset_generation();

CREATE TRIGGER workflow_run_terminal_webhook AFTER UPDATE OF status ON public.workflow_runs FOR EACH ROW WHEN (((new.webhook_subscription_id IS NOT NULL) AND (old.status = ANY (ARRAY['queued'::text, 'running'::text, 'reconciling'::text])) AND (new.status = ANY (ARRAY['succeeded'::text, 'failed'::text, 'canceled'::text, 'expired'::text])))) EXECUTE FUNCTION public.enqueue_workflow_webhook();

CREATE TRIGGER workflow_tool_artifacts_release_managed_file AFTER DELETE ON public.workflow_tool_artifacts FOR EACH ROW WHEN ((old.managed_key IS NOT NULL)) EXECUTE FUNCTION public.release_gateway_managed_file();

-- Restrict privileged functions

REVOKE ALL ON FUNCTION public.gateway_checkout_capture(p_topup text, p_processor text, p_merchant text, p_order text, p_payment text, p_cents bigint) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_checkout_hold_refund(p_topup text, p_account text) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_checkout_lock_owner(p_account text, p_project text, p_user text, p_session text, p_version integer) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_checkout_lock_subject(p_account text, p_user text, p_version integer, p_write boolean) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_checkout_observe_refund(p_topup text, p_refund text, p_status text) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_craft_wallet_guard_claim() FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_credit_grant(p_account text, p_source text, p_amount bigint) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_credit_guard_provider_send() FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_credit_reserve(p_request text) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_credit_settle_terminal() FROM PUBLIC;

-- This metadata is trusted by gateways during startup. Discard default grants before copying readers.
REVOKE ALL ON public.gateway_schema_compatibility FROM PUBLIC;

DO $$
DECLARE
    role_name text;
BEGIN
    FOR role_name IN
        SELECT DISTINCT r.rolname
        FROM pg_catalog.pg_class c
        CROSS JOIN LATERAL pg_catalog.aclexplode(c.relacl) acl
        JOIN pg_catalog.pg_roles r ON r.oid = acl.grantee
        WHERE c.oid = 'public.gateway_schema_compatibility'::regclass AND r.oid <> c.relowner
    LOOP
        EXECUTE format('REVOKE ALL ON public.gateway_schema_compatibility FROM %I', role_name);
    END LOOP;

    FOR role_name IN
        SELECT DISTINCT r.rolname
        FROM pg_catalog.pg_class c
        CROSS JOIN LATERAL pg_catalog.aclexplode(c.relacl) acl
        JOIN pg_catalog.pg_roles r ON r.oid = acl.grantee
        WHERE c.oid = pg_catalog.to_regclass('public._sqlx_migrations')
          AND acl.privilege_type = 'SELECT' AND r.oid <> c.relowner
    LOOP
        EXECUTE format('GRANT SELECT ON public.gateway_schema_compatibility TO %I', role_name);
    END LOOP;
END;
$$;

-- Initial state. Each database mints its own storage namespace.
INSERT INTO public.gateway_admission_control DEFAULT VALUES;
INSERT INTO public.gateway_artifact_namespace DEFAULT VALUES;
INSERT INTO public.gateway_cost_reconciliation_backfill (through_sid) VALUES (0);
INSERT INTO public.gateway_credit_admission_control (singleton, paused) VALUES (true, true);
