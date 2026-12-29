// Offline end-to-end check of the private observer. No deployment or stored traces.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { EventEmitter } from "node:events";
import https from "node:https";
import { setTimeout as sleep } from "node:timers/promises";
import { receiptObserver } from "./hosted-receipts.mjs";

const count = 776;
const revision = "c".repeat(40);
const hash = value => createHash("sha256").update(value).digest("hex");
const id = n => String(n).padStart(26, "0");
const intents = new Map();
const events = [];
const observer = receiptObserver({
  origin: {hostname: "recovery.invalid"}, accessHeader: "x-fixture", cellToken: "synthetic",
}, event => events.push(event));
const zero = performance.now();
const retryMs = 2000;
let physical = 0;
let stalls = 0;

function response(items, batch, busy) {
  const first = items[0];
  const headers = {
    "tokencraft-source-revision": revision, "x-tc-fixture-api": "1",
    "cache-control": "no-store", "content-type": "application/json",
  };
  if (busy) {
    headers["retry-after"] = "2";
    for (const item of items) item.retryAt = performance.now() + retryMs;
    return [503, headers, {error: {code: busy}}];
  }
  headers["tokencraft-receipt-checked-at"] = new Date().toISOString();
  const project_id = first.project;
  if (batch) {
    return [200, headers, {project_id, items: items.map(({key, receipt}) => ({
      key_sha256: hash(key), id: receipt, status_url: receipt && "/v1/requests/" + receipt,
    }))}];
  }
  if (!first.receipt) return [404, headers, {}];
  if (!first.workflow) headers["tokencraft-request-id"] = first.receipt;
  headers.location = first.workflow ? first.target + "/" + first.receipt : "/v1/requests/" + first.receipt;
  return [200, headers, {
    project_id, id: first.receipt, replayed: true, workflow_version: 1, status_url: headers.location,
  }];
}

function transport(options) {
  physical++;
  const {headers, signal} = options;
  assert.equal(options.hostname, "recovery.invalid");
  assert.equal(options.method, "GET");
  assert.equal(options.port, 443);
  assert.equal(options.rejectUnauthorized, true);
  const batch = headers["TokenCraft-Receipt-Keys"];
  const keys = batch ? batch.split(",") : [headers["Idempotency-Key"]];
  if (batch) {
    assert.equal(headers["Idempotency-Key"], undefined);
    assert.ok(batch.length <= 1031 && keys.length >= 2 && keys.length <= 16);
    assert.equal(new Set(keys).size, keys.length);
  }
  const items = keys.map(key => intents.get(key));
  const req = new EventEmitter();
  req.end = payload => {
    assert.equal(payload, undefined);
    for (const item of items) {
      assert.equal(headers.Authorization, "Bearer " + item.token);
      assert.equal(options.path, item.workflow ? item.target + "/receipt" : "/v1/requests/receipt");
      assert.equal(items[0].project, item.project);
      assert.ok(!batch || !item.workflow);
      assert.ok(performance.now() >= item.retryAt - 1);
    }
    const down = performance.now() < zero + 8600;
    let busy = false;
    if (!down) {
      for (const item of items) {
        if (!item.workflow && item.index % 23 === 0 && !item.stalled) {
          item.stalled = true;
          busy = true;
        }
      }
    }
    if (busy) stalls++;
    const abort = () => {
      clearTimeout(timer);
      req.emit("error", Error("deadline"));
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", abort);
      const error = down ? "service_unavailable" : busy && "receipt_recovery_busy";
      const [statusCode, h, body] = response(items, batch, error);
      const res = Object.assign(new EventEmitter(), {statusCode, headers: h});
      req.emit("response", res);
      res.emit("data", Buffer.from(JSON.stringify(body)));
      res.emit("end");
    }, busy ? 2000 : 800 + 10 * (items.length - 1));
    signal.addEventListener("abort", abort, {once: true});
    if (signal.aborted) abort();
  };
  return req;
}

const original = https.request;
try {
  https.request = transport;
  for (let index = 0; index < count; index++) {
    const wait = zero + index * 3600 / count - performance.now();
    if (wait > 0) await sleep(wait);
    const tenant = index % 8;
    const project = "proj_" + id(tenant);
    const workflow = index % 17 < 5;
    const operation = workflow ? "workflow" : index % 3 ? "chat" : "media";
    const key = "synthetic-intent-" + index;
    const token = workflow ? "workflow-" + index : "direct-" + tenant;
    const target = workflow ? "/v1/projects/" + project + "/workflow-endpoints/wf_" + id(index) + "/runs"
      : operation === "chat" ? "/v1/chat/completions" : "/v1/image";
    const receipt = index % 5 === 0 ? (workflow ? "wfr_" : "req_") + id(index) : null;
    intents.set(key, {index, project, key, target, token, workflow, receipt, retryAt: 0});
    observer.track({project, port: 443, revision}, {
      index, operation, intent: key, receipt: null, first_content_ms: null,
      status: 503, code: "service_unavailable",
    }, {token, target, body: {}, intent: key}, {retryAfterMs: retryMs});
  }
  const complete = await observer.finish();
  const summary = events.pop();
  console.log(JSON.stringify({count, physical, stalls, summary}));
  assert.equal(summary.physical, physical);
  assert.ok(summary.peakDirect <= 10 && summary.peak <= 13 && stalls > 0 && summary.batches > 0);
  assert.equal(summary.reads, physical + summary.batchedKeys - summary.batches);
  assert.equal(events.length, count);
  assert.equal(new Set(events.map(e => e.index)).size, count);
  for (const event of events) {
    const {receipt} = intents.get("synthetic-intent-" + event.index);
    assert.ok(event.history.length <= 6);
    assert.equal(event.state, receipt ? "confirmed" : "absent_at_check");
    assert.equal(event.receipt_sha256, receipt ? hash(receipt) : undefined);
  }
  assert.equal(complete, true);
} finally {
  https.request = original;
}
