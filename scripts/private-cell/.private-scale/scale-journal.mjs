// Forward a container's private journal request through the existing journal
// implementation using only the approved tenant scope.
export function routeScaleJournal(request, profile, env, forward) {
  const url = new URL(request.url);
  const match = /^\/rehearsal\/(acct_[a-z0-9]{26})\/(proj_[a-z0-9]{26})\//.exec(url.pathname);
  if (!match) return new Response(null, { status: 404 });
  const scope = profile.scopes.find(({ account_id, project_id }) =>
    account_id === match[1] && project_id === match[2]);
  if (!scope) return new Response(null, { status: 404 });
  // The existing handler verifies the private origin, HTTP method, key,
  // expiry for writes, and conditional writes to the durable journal.
  return forward.call({ env: {
    PROVIDER_JOB_STATE: env.PROVIDER_JOB_STATE,
    TOKENCRAFT_REHEARSAL_SCOPE: JSON.stringify(scope),
  } }, request);
}
