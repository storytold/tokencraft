-- Commit the receipt, artifact references, and usage in one exchange while
-- retaining the existing lease check and the order of dependent writes.
CREATE FUNCTION public.gateway_finish_provider_artifacts(
    p_request text, p_lease timestamptz, p_output bytea, p_handle text,
    p_model text, p_provider text, p_finish_reason text, p_response_healing text,
    p_tool_quality text, p_usage jsonb, p_artifacts jsonb, p_payloads bytea[]
) RETURNS boolean LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    finished record;
    artifact record;
BEGIN
    SELECT * INTO finished FROM public.gateway_finish_provider_state(
        p_request, p_lease, 'succeeded', NULL, p_output, true, p_handle, p_model,
        p_provider, p_finish_reason, p_response_healing, p_tool_quality, NULL
    );
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    IF finished.artifact_expiry IS NOT NULL THEN
        FOR artifact IN
            SELECT item.ordinal, metadata.*
            FROM jsonb_array_elements(p_artifacts) WITH ORDINALITY AS item(value, ordinal)
            CROSS JOIN LATERAL jsonb_to_record(item.value) AS metadata(
                slot smallint, content_type text, byte_length integer, sha256 text,
                object_key text, bucket_key text, image_width integer, image_height integer
            )
            ORDER BY item.ordinal
        LOOP
            IF artifact.bucket_key IS NOT NULL THEN
                -- The cleanup worker and publisher contend for the same reservation.
                UPDATE public.gateway_artifact_objects SET cleanup_at = NULL
                WHERE object_key = artifact.bucket_key AND request_id = p_request
                  AND NOT deleting AND cleanup_at IS NOT NULL;
                IF NOT FOUND THEN
                    RAISE EXCEPTION 'provider artifact reservation could not be published' USING ERRCODE = 'TCA10';
                END IF;
            END IF;
            INSERT INTO public.gateway_artifacts (
                request_id, slot, content_type, byte_length, sha256, payload,
                object_key, bucket_key, expires_at, image_width, image_height
            ) VALUES (
                p_request, artifact.slot, artifact.content_type, artifact.byte_length,
                artifact.sha256, p_payloads[artifact.ordinal::integer], artifact.object_key,
                artifact.bucket_key, finished.artifact_expiry, artifact.image_width, artifact.image_height
            );
        END LOOP;
    END IF;

    IF p_usage IS NOT NULL THEN
        PERFORM public.gateway_record_provider_completion_usage(
            finished.receipt_account, p_request, finished.receipt_adapter, p_usage
        );
    END IF;
    RETURN true;
END
$$;

REVOKE EXECUTE ON FUNCTION public.gateway_finish_provider_artifacts(
    text, timestamptz, bytea, text, text, text, text, text, text, jsonb, jsonb, bytea[]
) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (234, 233);
