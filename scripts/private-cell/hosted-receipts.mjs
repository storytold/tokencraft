// Only constructed by the soak driver after its private cell preflight.
// The original result remains in the client journal, including failures.
import https from "node:https";
import { createHash } from "node:crypto";
import { bindSubmission, resumeWrite, lookupResult } from "./resume.mjs";

const batchHeader = "TokenCraft-Receipt-Keys";
// Keep the original header budget even for short keys. Bound the
// number of locks taken inside one private receipt transaction.
const groupLimit = 16, headerLimit = 8 * 128 + 7;
const hash = value => createHash("sha256").update(value).digest("hex");

function selectGroup(waiting, first, limit) {
  const group = [first];
  if (first.bound.operation === "workflow") return group;
  const firstKey = first.bound.headers["Idempotency-Key"];
  let bytes = firstKey.length;
  const keys = new Set([firstKey]);
  for (let i = 0; i < waiting.length && group.length < Math.min(groupLimit, limit); ) {
    const entry = waiting[i], t = entry.tenant;
    const key = entry.bound.headers["Idempotency-Key"];
    if (entry.bound.operation === "workflow" || keys.has(key) || bytes + 1 + key.length > headerLimit ||
        t.project !== first.tenant.project || t.port !== first.tenant.port ||
        t.revision !== first.tenant.revision || t.agent !== first.tenant.agent ||
        entry.bound.headers.Authorization !== first.bound.headers.Authorization) {
      i++;
      continue;
    }
    bytes += 1 + key.length;
    keys.add(key);
    group.push(waiting.splice(i, 1)[0]);
  }
  return group;
}

// The only mapping from positional answers to submissions. Reject a malformed
// envelope as a whole. A generic HTTP 404 cannot prove any checked absence.
function decodeBatch(project, requests, status, h, text) {
  const invalid = { status, code: "invalid_lookup", forbidRetry: true };
  if (h["tokencraft-request-id"] !== undefined || h.location !== undefined) return invalid;
  if (status === 503) return lookupResult(project, requests[0], status, h, text);
  if (status !== 200 || !/^proj_[a-z0-9]{26}$/.test(project) ||
      h["content-type"]?.split(";")[0] !== "application/json" ||
      !h["cache-control"]?.split(",").some(s => s.trim().toLowerCase() === "no-store") ||
      !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)$/.test(h["tokencraft-receipt-checked-at"]) ||
      !Number.isFinite(Date.parse(h["tokencraft-receipt-checked-at"]))) return invalid;
  let doc;
  try { doc = JSON.parse(text); } catch { return invalid; }
  if (doc?.project_id !== project || Object.keys(doc).length !== 2 ||
      !Array.isArray(doc.items) || doc.items.length !== requests.length) return invalid;
  const seen = new Set(), results = [];
  for (const [i, item] of doc.items.entries()) {
    if (!item || item.key_sha256 !== hash(requests[i].headers["Idempotency-Key"]) ||
        Object.keys(item).length !== 3) return invalid;
    if (item.id === null && item.status_url === null) {
      results.push({ status: 404, code: "absent_at_check" });
      continue;
    }
    if (typeof item.id !== "string" || !/^req_[a-z0-9]{26}$/.test(item.id) ||
        item.status_url !== "/v1/requests/" + item.id || seen.has(item.id)) return invalid;
    seen.add(item.id);
    results.push({ status: 200, code: "ok", receipt: item.id, verified: true });
  }
  return results;
}

function readReceipt(hosted, tenant, requests, signal) {
  const request = requests[0], batch = requests.length > 1;
  const keys = requests.map(r => r.headers["Idempotency-Key"]);
  if (batch && (keys.length > groupLimit || keys.join(",").length > headerLimit || new Set(keys).size !== keys.length ||
      requests.some(r => r.method !== "GET" || r.target !== "/v1/requests/receipt" ||
        r.operation === "workflow" || r.payload !== undefined ||
        r.headers.Authorization !== request.headers.Authorization)))
    throw Error("Invalid group of receipt checks");
  const { method, target, headers, payload } = request;
  if (method !== "GET" || payload !== undefined || tenant.port !== 443)
    throw Error("Expected a bodyless receipt lookup on the preflighted cell");
  return new Promise((resolve) => {
    let received = false;
    const req = https.request({
      hostname: hosted.origin.hostname, port: tenant.port, agent: tenant.agent,
      method, path: target, signal, rejectUnauthorized: true,
      headers: { ...(batch ? {Authorization:headers.Authorization, [batchHeader]:keys.join(",")} : headers),
        [hosted.accessHeader]: hosted.cellToken },
    });
    req.once("error", () => resolve({ status: 0, code: "transport_error", forbidRetry: received }));
    req.once("response", (res) => {
      received = true;
      const { statusCode: status, headers: h } = res;
      const reject = () => resolve({ status, code: "invalid_lookup", forbidRetry: true });
      res.once("error", reject);
      res.once("aborted", reject);
      if (h["tokencraft-source-revision"] !== tenant.revision ||
          !/^[1-4]$/.test(h["x-tc-fixture-api"])) {
        reject();
        res.destroy();
        return;
      }
      const chunks = [];
      let bytes = 0;
      res.on("data", (chunk) => {
        bytes += chunk.length;
        if (bytes > 65536) {
          reject();
          res.destroy();
          return;
        }
        chunks.push(chunk);
      });
      res.once("end", () => {
        if (bytes > 65536) return reject();
        const body = Buffer.concat(chunks).toString("utf8");
        resolve(batch ? decodeBatch(tenant.project, requests, status, h, body)
          : lookupResult(tenant.project, request, status, h, body));
      });
    });
    req.end();
  });
}

// All observations have the same 30 s lifetime, including time in this
// queue. A retry keeps the original start time. Preserve FIFO for ties.
function enqueueLookup(queue, entry, started) {
  if (!Number.isFinite(started)) throw Error("Missing receipt check start");
  entry.started = started;
  let lo = 0, hi = queue.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (queue[mid].started <= started) lo = mid + 1;
    else hi = mid;
  }
  queue.splice(lo, 0, entry);
}

// Per cell. Only a duration and completion time are retained. Ignore stale
// samples and aborted reads, which only lower-bound real service time.
function lookupServiceWindow() {
  const samples = [];
  function observe(start, end, aborted) {
    if (aborted || !Number.isFinite(start) || !Number.isFinite(end) || end <= start) return;
    samples.push({ at: end, ms: Math.min(end - start, 500) });
    if (samples.length > 7) samples.shift();
  }
  function take(queue, now) {
    const first = queue[0];
    if (!first || queue.length === 1 || first.started + 30000 > now + 500) return queue.shift();
    const times = samples.filter(sample => now >= sample.at && now - sample.at <= 2000)
      .map(sample => sample.ms).sort((a, b) => a - b);
    if (times.length < 3) return queue.shift();
    // Near expiry, favor the oldest observation with time for one median
    // read. Never drop a live waiter or alter its deadline. If none fit,
    // still use the slot. The abort listener owns actual expiration.
    const threshold = now + times[Math.floor(times.length / 2)];
    const index = queue.findIndex(item => item.started + 30000 > threshold);
    if (index <= 0) return queue.shift();
    return queue.splice(index, 1)[0];
  }
  return { observe, take };
}

// While queued work has ample time, prefer ready direct groups.
// Never wait for keys. Fall back to ordinary age ordering otherwise.
function takeForRead(queue, now, limit, serviceWindow, turns) {
  const oldest = queue[0].started;
  // Workflow requests always need an individual GET. While probing,
  // preserve direct keys for grouped reads once the writer is healthy.
  if (limit === 1 && queue.length >= 16 && oldest + 30000 > now + 6000) {
    const index = queue.findIndex(item => item.bound.operation === "workflow" && item.started <= oldest + 3500);
    if (index >= 0) return queue.splice(index, 1)[0];
  }
  if (limit > 1 && queue.length >= 16 && oldest + 30000 > now + 6000 && turns % 5 !== 0) {
    const counts = new Map();
    let firstDirect = -1;
    for (let i = 0; i < queue.length && queue[i].started <= oldest + 3500; i++) {
      const entry = queue[i];
      if (entry.bound.operation === "workflow") continue;
      if (firstDirect < 0) firstDirect = i;
      const { tenant, bound } = entry;
      let group = counts.get(tenant.project);
      if (!group) {
        group = { first:i, tenant, auth:bound.headers.Authorization, bytes:0, keys:new Set() };
        counts.set(tenant.project, group);
      }
      if (group.tenant.port !== tenant.port || group.tenant.revision !== tenant.revision ||
          group.tenant.agent !== tenant.agent || group.auth !== bound.headers.Authorization) continue;
      const key = bound.headers["Idempotency-Key"];
      if (group.keys.has(key)) continue;
      if (group.bytes + key.length > headerLimit) return queue.splice(group.first, 1)[0];
      group.bytes += key.length + 1;
      group.keys.add(key);
      if (group.keys.size === limit) return queue.splice(group.first, 1)[0];
    }
    // If there is no full group, flush the remaining direct requests
    // before a long wait can consume the time needed for another check.
    if (firstDirect >= 0 && oldest + 30000 <= now + 13000) return queue.splice(firstDirect, 1)[0];
  }
  return serviceWindow.take(queue, now);
}

// Reduce probes only during a recent run of classified unavailability
// across independent projects. Any other result restores normal spacing.
function lookupPressure() {
  let healthyUntil = -Infinity, misses = 0, last = -Infinity, project, multiple = false;
  let slow = 0;
  // Only overlap slow, successful I/O across projects. Revoke the loan on
  // any failed read or a stale sample. Direct batches never borrow slots.
  const samples = [];
  function canOverlap(now) {
    return samples.length === 3 && now - samples[0].at < 2000 &&
      samples.some(sample => sample.source !== samples[0].source);
  }
  function observe(answer, source, now, duration) {
    if (Array.isArray(answer) || answer?.code === "ok" || answer?.code === "absent_at_check") {
      healthyUntil = now + 2000;
      if (duration >= 500) {
        samples.push({ source, at: now });
        if (samples.length > 3) samples.shift();
      } else samples.length = 0;
    } else {
      samples.length = 0;
    }
    const busy = answer?.status === 503 && answer.code === "service_unavailable" && !answer.forbidRetry;
    if (!busy || now - last > 2000) {
      misses = slow = 0;
      project = undefined;
      multiple = false;
    }
    if (busy) {
      project ??= source;
      multiple ||= project !== source;
      last = now;
      misses++;
      slow = duration >= 500 ? slow + 1 : 0;
      if (multiple && misses >= 10) healthyUntil = -Infinity;
    }
  }
  function spacing(now, oldest) {
    if (!multiple || misses < 10 || now - last > 2000 || oldest + 30000 <= now + 2000) return 25;
    // Keep the outage probe rate low. With slow replies a wider gap
    // underuses the ten slots when the writer first resumes answering.
    return slow >= 5 ? 110 : 150;
  }
  return { observe, spacing, canOverlap, limit: now => now < healthyUntil ? groupLimit : 1 };
}

export function receiptObserver(hosted, event) {
  const work = new Set(), waiting = [];
  const serviceWindow = lookupServiceWindow(), pressure = lookupPressure();
  let active = 0, direct = 0, peakDirect = 0, due = 0, timer, peak = 0, reads = 0;
  const outcomes = { confirmed: 0, absent_at_check: 0, unconfirmed: 0, overflow: 0 };
  let physical = 0, batches = 0, batchedKeys = 0, granting = false;
  const pending = new Set();
  async function transmit(ready) {
    const live = ready.filter(Boolean);
    if (!live.length) return;
    const controller = new AbortController();
    let left = live.length;
    const interrupted = { status: 0, code: "transport_error" };
    for (const item of live) {
      item.cancel = () => {
        item.resolve(interrupted);
        if (!--left) controller.abort();
      };
      item.stop.addEventListener("abort", item.cancel, { once: true });
      if (item.stop.aborted) item.cancel();
    }
    const start = performance.now();
    try {
      reads += live.length;
      physical++;
      if (live.length > 1) { batches++; batchedKeys += live.length; }
      const answer = await readReceipt(hosted, live[0].tenant, live.map(x => x.request), controller.signal);
      const end = performance.now();
      pressure.observe(controller.signal.aborted ? null : answer, live[0].tenant.project, end, end - start);
      serviceWindow.observe(start, end, controller.signal.aborted);
      live.forEach((item, i) => item.resolve(Array.isArray(answer) ? answer[i] : answer));
    } catch {
      pressure.observe(null, live[0].tenant.project, performance.now(), 0);
      for (const item of live) item.resolve({ ...interrupted, forbidRetry: true });
    } finally {
      for (const item of live) item.stop.removeEventListener("abort", item.cancel);
    }
  }
  function pump() {
    // At most 10 during writer recovery. Once healthy, allow at most
    // three additional individual workflow reads, still paced by due.
    if (timer || granting || active >= 13 || !waiting.length) return;
    const ms = Math.ceil(due - performance.now());
    if (ms > 0) {
      timer = setTimeout(() => { timer = undefined; pump(); }, ms);
      return;
    }
    // Probe individually until we have recent evidence of a working read path.
    const start = performance.now();
    const limit = pressure.limit(start);
    let first;
    if (active >= 10 && !pressure.canOverlap(start)) return;
    // Lend capacity only to individual workflow GETs. Keep the direct
    // ceiling independent so a busy workflow lane cannot starve batches.
    if (direct >= 10) {
      const i = waiting.findIndex(entry => entry.bound.operation === "workflow");
      if (i < 0) return;
      first = waiting.splice(i, 1)[0];
    } else {
      first = takeForRead(waiting, start, limit, serviceWindow, physical);
    }
    const group = selectGroup(waiting, first, limit);
    const isDirect = first.bound.operation !== "workflow";
    granting = true;
    // resumeWrite rechecks each original deadline on admission. A waiter
    // that expires before sending releases its reservation with no request.
    const ready = group.map(({ signal, cancel, grant, assign, tenant }) => new Promise(join => {
      signal.removeEventListener("abort", cancel);
      assign((request, stop) => new Promise(resolve => join({ tenant, request, stop, resolve })));
      grant(() => join(null));
    }));
    const job = Promise.all(ready).then(items => {
      granting = false;
      peak = Math.max(peak, ++active);
      if (isDirect) peakDirect = Math.max(peakDirect, ++direct);
      const io = transmit(items);
      const now = performance.now();
      due = now + pressure.spacing(now, waiting[0]?.started ?? now);
      pump();
      return io;
    }).finally(() => {
      pending.delete(job);
      active--;
      if (isDirect) direct--;
      pump();
    });
    pending.add(job);
  }
  function reserve(signal, started, tenant, bound, assign) {
    if (signal.aborted) return null;
    return new Promise((grant) => {
      const entry = { signal, grant, tenant, bound, assign, cancel() {
        const i = waiting.indexOf(entry);
        if (i >= 0) waiting.splice(i, 1);
        grant(null);
      }};
      signal.addEventListener("abort", entry.cancel, { once: true });
      enqueueLookup(waiting, entry, started);
      pump();
    });
  }
  function track(tenant, row, raw, hints) {
    if (!row.intent || row.receipt || row.first_content_ms !== null ||
        !(row.status === 503 && row.code === "service_unavailable" ||
          row.status === 0 && row.code === "transport_error")) return;
    const report = ({ state, history, receipt }) => {
      outcomes[state]++;
      event({ kind: "receipt_lookup", index: row.index, operation: row.operation, state, history,
        ...(receipt && { receipt_sha256: createHash("sha256").update(receipt).digest("hex") }) });
    };
    if (work.size >= 1024) return report({ state: "overflow", history: [] });
    const bound = bindSubmission(raw, row.operation);
    if (row.intent !== bound.headers["Idempotency-Key"]) throw Error("Submission key mismatch");
    const lookupStarted = performance.now();
    let original = true, dispatch;
    const task = resumeWrite(bound, (request, signal) => {
      if (original) {
        original = false;
        return { status: row.status, code: row.code, ...hints };
      }
      return dispatch(request, signal);
    }, { reserve: signal => reserve(signal, lookupStarted, tenant, bound, fn => { dispatch = fn; }) })
      .catch(() => ({ state: "unconfirmed", history: [] }))
      .then(report).finally(() => work.delete(task));
    work.add(task);
  }
  async function finish() {
    await Promise.all([...work]);
    await Promise.all([...pending]);
    event({ kind: "receipt_lookups", outcomes, reads, peak, peakDirect, physical, batches, batchedKeys });
    // A checked absence is provisional. The final writer audit must still
    // reconcile every original intent, including every absent-at-check row.
    return !outcomes.unconfirmed && !outcomes.overflow && !active && !waiting.length;
  }
  return { track, finish };
}
