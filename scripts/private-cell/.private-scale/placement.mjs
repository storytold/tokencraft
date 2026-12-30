// The address comes from the authenticated disposable branch inventory.
// Verify the database region before setting the Worker hint.
export function ohioWriterPlacement(host) {
  if (typeof host !== "string" || host.length > 253 ||
      !/^aws-us-east-2-[a-z0-9-]+(?:\.[a-z0-9-]+)*\.(?:psdb\.cloud|planetscale\.com)$/.test(host) ||
      host.split(".").some((part) => part.length > 63 || part.startsWith("-") || part.endsWith("-"))) {
    throw new Error("Expected the Ohio trial writer hostname");
  }
  return { region: "aws:us-east-2" };
}
