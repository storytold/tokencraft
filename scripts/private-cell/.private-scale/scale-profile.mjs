const accountId = /^acct_[a-z0-9]{26}$/;
const projectId = /^proj_[a-z0-9]{26}$/;
const branchId = /^[a-z0-9]{10,20}$/;
const branchName = /^tc-capacity-[a-z0-9-]{5,35}$/;
const writerHost = /^aws-us-east-2-[a-z0-9.-]+\.(?:psdb\.cloud|planetscale\.com)$/;

export function readCellProfile(raw, now = Date.now()) {
  const profile = JSON.parse(raw);
  if (profile?.version !== 1 || !branchId.test(profile.branch_id ?? "") ||
      !branchName.test(profile.branch ?? "") ||
      !Array.isArray(profile.scopes) || profile.scopes.length !== 8) {
    throw new Error("Expected a dedicated branch and eight synthetic tenant scopes");
  }
  const accounts = new Set();
  const projects = new Set();
  for (const scope of profile.scopes) {
    if (!scope || Object.keys(scope).length !== 3 || !accountId.test(scope.account_id ?? "") ||
        !projectId.test(scope.project_id ?? "")) {
      throw new Error("Invalid synthetic tenant scope");
    }
    const expires = Date.parse(scope.expires_at);
    if (!(expires > now && expires <= now + 4 * 60 * 60_000) ||
        accounts.has(scope.account_id) || projects.has(scope.project_id)) {
      throw new Error("Synthetic scopes must be distinct, active, and short-lived");
    }
    accounts.add(scope.account_id);
    projects.add(scope.project_id);
  }
  return profile;
}

export function verifyCellWriter(profile, raw) {
  let location;
  try {
    location = new URL(raw);
  } catch {
    throw new Error("Expected a verified, branch-scoped Ohio writer");
  }
  const [role, branch, ...extra] = location.username.split(".");
  if (location.protocol !== "postgresql:" || !writerHost.test(location.hostname) || location.port !== "5432" ||
      location.pathname !== "/postgres" || location.hash || !location.password ||
      location.searchParams.size !== 1 || location.searchParams.get("sslmode") !== "verify-full" ||
      !/^[A-Za-z0-9_-]+$/.test(role) || extra.length !== 0 || branch !== profile.branch_id) {
    throw new Error("Expected a verified, branch-scoped Ohio writer");
  }
}
