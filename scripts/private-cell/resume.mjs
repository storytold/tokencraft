// A client for the qualification workloads. Each write is replayable within
// a single short admission window. Never persist or log the credential.
import { setTimeout as sleep } from "node:timers/promises";
import { performance } from "node:perf_hooks";

const operations = new Set(["chat", "media", "workflow"]);

export function bindSubmission({target, token, intent, body}, operation) {
  if (!operations.has(operation) || !token || typeof token !== "string" ||
      typeof intent !== "string" || !/^[A-Za-z0-9_.:-]{8,128}$/.test(intent) ||
      typeof body !== "object" || !body || Array.isArray(body)) {
    throw Error("Expected a scoped, idempotent write");
  }
  const valid = operation === "workflow"
    ? /^\/v1\/projects\/proj_[a-z0-9]{26}\/workflow-endpoints\/wf_[a-z0-9]{26}\/runs$/.test(target)
    : target === (operation === "chat" ? "/v1/chat/completions" : "/v1/image");
  if (!valid) throw Error("Unexpected route for replayable write");
  const payload = JSON.stringify(body);
  if (Buffer.byteLength(payload) > 16 * 1024) throw Error("Fixture body limit");
  const headers = Object.freeze({
    Authorization: "Bearer " + token, "Idempotency-Key": intent, "Content-Type": "application/json",
    ...(operation === "chat" && {Accept: "text/event-stream"})
  });
  return Object.freeze({operation, target, headers, payload});
}

// `send` authenticates through the same origin, validates revision and
// response, and reports only an unambiguous success or a classified error.
// The transport must honor the supplied signal and may not follow redirects.
export async function resumeWrite(bound, send, {
  signal, random = Math.random, wait = sleep, now = () => performance.now(),
  maxMs = 30000, attempts = 6, reserve
} = {}) {
  if (!Object.isFrozen(bound) || !Object.isFrozen(bound.headers) ||
      !Number.isInteger(attempts) || attempts < 1 || attempts > 6 ||
      !Number.isInteger(maxMs) || maxMs <= 0 || maxMs > 30000) throw Error("Invalid recovery bounds");
  if (reserve !== undefined && typeof reserve !== "function") throw Error("Invalid recovery scheduler");
  const end = now() + maxMs;
  const history = [];
  for (let attempt = 0; attempt < attempts; attempt++) {
    signal?.throwIfAborted();
    let remaining = Math.floor(end - now());
    if (remaining < 1) break;
    // The queue and all attempts share a single deadline. The network gets
    // at most ten seconds once admitted. A granted slot is always returned.
    let release, res;
    try {
      if (attempt && reserve) {
        const deadline = AbortSignal.timeout(remaining);
        const queued = signal ? AbortSignal.any([signal, deadline]) : deadline;
        release = await reserve(queued);
        signal?.throwIfAborted();
        remaining = Math.floor(end - now());
        if (!release || deadline.aborted || remaining < 1) {
          history.push([0, "queue_timeout"]);
          break;
        }
        if (typeof release !== "function") throw Error("Expected release function");
      }
      const hardStop = AbortSignal.timeout(Math.min(10000, remaining));
      const stop = signal ? AbortSignal.any([signal, hardStop]) : hardStop;
      res = await send(attempt ? recoveryRequest(bound) : bound, stop);
    } finally {
      if (typeof release === "function") release();
    }
    signal?.throwIfAborted();
    history.push([res.status, res.code]);
    if (now() > end) break;
    if (attempt > 0 && res.status === 404 &&
        res.code === "absent_at_check" && !res.receipt) return {state:"absent_at_check",history};
    if (res.code === "ok" && res.verified === true && res.receipt &&
        (bound.operation === "workflow" ? /^wfr_[a-z0-9]{26}$/ : /^req_[a-z0-9]{26}$/).test(res.receipt) &&
        (res.status === 200 || (!attempt && bound.operation !== "chat" && res.status === 202))) {
      return {state:"confirmed", history, receipt:res.receipt, status:res.status};
    }
    // No automatic restart once any receipt or response content was exposed.
    if (res.receipt || res.content || res.forbidRetry) break;
    const interrupted = res.status === 0 && res.code === "transport_error";
    const unavailable = res.status === 503 && res.code === "service_unavailable";
    if ((!interrupted && !unavailable) || attempt + 1 === attempts) break;
    const hint = res.retryAfterMs ?? 0;
    if (!Number.isSafeInteger(hint) || hint < 0) break;
    // During promotion, fast transport errors can exhaust all five workflow
    // reads before the writer returns. Save the last GET for the final six
    // seconds, including queueing and jitter. No permit is held while asleep.
    const lastWorkflowRead = bound.operation === "workflow" && attempt === 4 && attempts === 6;
    const hold = lastWorkflowRead ? Math.floor(end - now()) - 6000 : 0;
    const delay = Math.max(hint, hold, Math.min(6000, 500 * 2 ** attempt)) + Math.floor(random() * 250);
    if (delay >= end - now()) break;
    await wait(delay, undefined, {signal});
  }
  return {state:"unconfirmed", history};
}

// Keep the original scope and key. Lookups have no submission body.
export function recoveryRequest(write) {
  const target=write.operation==="workflow" ? write.target+"/receipt" : "/v1/requests/receipt";
  return Object.freeze({
    operation:write.operation, target, method:"GET",
    headers:Object.freeze({Authorization:write.headers.Authorization,
      "Idempotency-Key":write.headers["Idempotency-Key"]})
  });
}
export function receiptResult(project,status,h,text) {
  const receipt = h["tokencraft-request-id"];
  const out={status,receipt,verified:false,code:"invalid_lookup"};
  const hint=h["retry-after"];
  if (status===503 && !receipt) {
    let code;
    try {code=JSON.parse(text).error?.code;} catch {}
    if (["receipt_recovery_busy","database_busy","service_unavailable"].includes(code))
      return {...out,code:"service_unavailable",forbidRetry:h["x-should-retry"]==="false",
        retryAfterMs:hint==null?0:/^\d+$/.test(hint)?Number(hint)*1000:NaN};
  }
  if (status===404 && !receipt && Number.isFinite(Date.parse(h["tokencraft-receipt-checked-at"]))) {
    return {...out,code:"absent_at_check"};
  }
  if (status!==200 || !/^req_[a-z0-9]{26}$/.test(receipt??"") ||
      h["content-type"]?.split(";")[0]!=="application/json") return out;
  let doc;
  try {doc=JSON.parse(text);}catch{return out;}
  if (doc && !("error" in Object(doc)) && doc.id===receipt && doc.project_id===project &&
      /^proj_[a-z0-9]{26}$/.test(project) && doc.status_url==="/v1/requests/"+receipt &&
      h.location===doc.status_url) return {...out,verified:true,code:"ok"};
  return out;
}

// A checked absence is point-in-time evidence, never authorization to submit.
export function lookupResult(project,bound,status,h,text) {
  if (bound.method!=="GET" || bound.payload!==undefined) throw Error("Expected receipt lookup");
  if (bound.operation!=="workflow") return receiptResult(project,status,h,text);
  const target=bound.target;
  const out={status,verified:false,code:"invalid_lookup"};
  if (!/^\/v1\/projects\/proj_[a-z0-9]{26}\/workflow-endpoints\/wf_[a-z0-9]{26}\/runs\/receipt$/.test(target) ||
      !target.startsWith("/v1/projects/"+project+"/workflow-endpoints/") || h["tokencraft-request-id"]) return out;
  if (status===503 && !h.location) return receiptResult(project,status,h,text);
  if (!h["cache-control"]?.split(",").some(s=>s.trim().toLowerCase()==="no-store")) return out;
  if (status===404 && !h.location) return receiptResult(project,status,h,text);
  if (status!==200 || h["content-type"]?.split(";")[0]!=="application/json") return out;
  let doc;
  try {doc=JSON.parse(text);} catch {return out;}
  if (!doc || typeof doc!=="object" || "error" in doc || doc.replayed!==true ||
      !Number.isSafeInteger(doc.workflow_version) || doc.workflow_version<1 ||
      typeof doc.id!=="string" || !/^wfr_[a-z0-9]{26}$/.test(doc.id)) return out;
  const expected=target.slice(0,-"receipt".length)+doc.id;
  if (doc.status_url!==expected || h.location!==expected) return out;
  return {status,verified:true,receipt:doc.id,code:"ok"};
}
