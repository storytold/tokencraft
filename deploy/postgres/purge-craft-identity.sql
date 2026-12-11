-- Run hourly on the authorization writer as the migration maintenance role.
WITH expired AS (
  SELECT state_digest FROM public.craft_identity_browser_flows
  WHERE expires_at <= now() ORDER BY expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED
)
DELETE FROM public.craft_identity_browser_flows f USING expired e WHERE f.state_digest = e.state_digest;

WITH expired AS (
  SELECT sign_in_digest FROM public.craft_identity_confirms
  WHERE expires_at <= now() ORDER BY expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED
)
DELETE FROM public.craft_identity_confirms c USING expired e WHERE c.sign_in_digest = e.sign_in_digest;

WITH expired AS (
  SELECT token_digest FROM public.craft_identity_sessions
  WHERE expires_at <= now() ORDER BY expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED
)
DELETE FROM public.craft_identity_sessions s USING expired e WHERE s.token_digest = e.token_digest;

WITH expired AS (
  SELECT state_digest FROM public.craft_identity_provider_proofs
  WHERE expires_at <= now() ORDER BY expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED
)
DELETE FROM public.craft_identity_provider_proofs p USING expired e WHERE p.state_digest = e.state_digest;

WITH expired AS (
  SELECT sign_in_digest FROM public.craft_identity_provision_attempts
  WHERE expires_at <= now() ORDER BY expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED
)
DELETE FROM public.craft_identity_provision_attempts p USING expired e WHERE p.sign_in_digest = e.sign_in_digest;
