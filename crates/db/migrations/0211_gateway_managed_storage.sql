ALTER TABLE gateway_artifact_objects
    DROP CONSTRAINT gateway_artifact_objects_target_check,
    ADD CONSTRAINT gateway_artifact_objects_target_check CHECK (target ~ '^(s3|sc)_[0-9a-f]{64}$');

CREATE TABLE gateway_managed_files (
    object_key text PRIMARY KEY CHECK (object_key ~ '^[0-9a-f]{32}$'),
    target text NOT NULL CHECK (target ~ '^sc_[0-9a-f]{64}$'),
    cleanup_at timestamptz DEFAULT (statement_timestamp() + interval '5 minutes'),
    deleting boolean NOT NULL DEFAULT false CHECK (NOT deleting OR cleanup_at IS NOT NULL)
);

CREATE INDEX gateway_managed_files_cleanup_idx ON gateway_managed_files (target, cleanup_at)
    WHERE cleanup_at IS NOT NULL;

ALTER TABLE gateway_assets
    ALTER COLUMN payload DROP NOT NULL,
    ADD COLUMN managed_key text UNIQUE REFERENCES gateway_managed_files (object_key),
    ADD CONSTRAINT gateway_assets_storage_check CHECK (num_nonnulls(payload, managed_key) = 1);

ALTER TABLE workflow_tool_artifacts
    ALTER COLUMN ciphertext DROP NOT NULL,
    ADD COLUMN managed_key text UNIQUE REFERENCES gateway_managed_files (object_key),
    ADD COLUMN managed_size integer CHECK (managed_size BETWEEN 29 AND 33554460),
    ADD CONSTRAINT workflow_tool_artifacts_storage_check
        CHECK (num_nonnulls(ciphertext, managed_key) = 1 AND (managed_size IS NULL) = (managed_key IS NULL));

CREATE FUNCTION release_gateway_managed_file() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE gateway_managed_files SET cleanup_at = statement_timestamp()
    WHERE object_key = OLD.managed_key AND cleanup_at IS NULL;
    RETURN NULL;
END;
$$;

CREATE TRIGGER gateway_assets_release_managed_file
    AFTER DELETE ON gateway_assets
    FOR EACH ROW WHEN (OLD.managed_key IS NOT NULL)
    EXECUTE FUNCTION release_gateway_managed_file();

CREATE TRIGGER workflow_tool_artifacts_release_managed_file
    AFTER DELETE ON workflow_tool_artifacts
    FOR EACH ROW WHEN (OLD.managed_key IS NOT NULL)
    EXECUTE FUNCTION release_gateway_managed_file();
