import { cancelUnusedBody, maxBackoffMs, readJson, retryAfterMs } from './queue.mjs';

// Keep the entire presign + PUT flow well inside the gateway's 4s submit deadline
// so a late upload failure still returns a definite retryable outcome.
export const uploadBudgetMs = 2_500;
const maxUrlLength = 4_096;
const loopbackHosts = new Set(['127.0.0.1', 'localhost', '[::1]']);

class UploadFailure extends Error {
  constructor(outcome) {
    super('Kinovi upload failed');
    this.outcome = outcome;
  }
}

function transient(delayMs = 2_000) {
  return new UploadFailure({ status: 'unavailable', retry_after_ms: delayMs });
}

function throttled(response) {
  const delay = retryAfterMs(response) || 2_000;
  return new UploadFailure(delay <= maxBackoffMs
    ? { status: 'unavailable', retry_after_ms: delay }
    : { status: 'unavailable', cooldown_ms: maxBackoffMs });
}

// Kinovi hands out HTTPS storage URLs. Plain HTTP is accepted only for a loopback
// fixture while the plugin itself points at a loopback Kinovi origin.
function checkedUrl(value, origin) {
  if (typeof value !== 'string' || !value || value.length > maxUrlLength) return undefined;
  let url;
  try {
    url = new URL(value);
  } catch {
    return undefined;
  }
  if (url.username || url.password) return undefined;
  if (url.protocol === 'https:') return url;
  if (url.protocol === 'http:' && loopbackHosts.has(url.hostname) && loopbackHosts.has(origin.hostname)) return url;
  return undefined;
}

async function requestTicket(origin, authorization, contentType, fileName, signal) {
  const response = await fetch(new URL('/api/v1/uploads', origin), {
    method: 'POST',
    headers: { authorization, 'content-type': 'application/json' },
    body: JSON.stringify({ fileName, contentType }),
    redirect: 'error',
    signal,
  });
  if (!response.ok) {
    cancelUnusedBody(response);
    if (response.status === 429) throw throttled(response);
    if ([400, 401, 402, 403, 413, 422].includes(response.status)) throw new UploadFailure({ status: 'rejected' });
    throw transient();
  }
  const ticket = await readJson(response.body, 16_384);
  const uploadUrl = checkedUrl(ticket?.uploadUrl, origin);
  const url = checkedUrl(ticket?.url, origin);
  if (!uploadUrl || !url || (ticket.method !== undefined && ticket.method !== 'PUT')
      || typeof ticket.contentType !== 'string' || ticket.contentType.toLowerCase() !== contentType) {
    throw transient();
  }
  return { uploadUrl, url, contentType: ticket.contentType };
}

async function putBytes(ticket, bytes, signal) {
  const response = await fetch(ticket.uploadUrl, {
    method: 'PUT',
    headers: { 'content-type': ticket.contentType },
    body: bytes,
    redirect: 'error',
    signal,
  });
  cancelUnusedBody(response);
  if (!response.ok) {
    if (response.status === 429) throw throttled(response);
    throw transient();
  }
}

// Uploads one validated image through Kinovi's presigned upload flow and returns
// the public URL for inputs.uploadedUrls. Nothing is created at Kinovi's task API,
// so every failure is reported as a definite rejection or a retryable outage.
export async function uploadImage({
  origin,
  authorization,
  bytes,
  contentType = 'image/png',
  fileName = 'source.png',
  timeoutMs = uploadBudgetMs,
}) {
  const base = new URL(origin);
  const signal = AbortSignal.timeout(timeoutMs);
  try {
    const ticket = await requestTicket(base, authorization, contentType, fileName, signal);
    await putBytes(ticket, bytes, signal);
    return { url: ticket.url };
  } catch (error) {
    return { outcome: error instanceof UploadFailure ? error.outcome : { status: 'unavailable', retry_after_ms: 2_000 } };
  }
}
