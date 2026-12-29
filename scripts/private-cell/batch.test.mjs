import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { setTimeout as pause } from "node:timers/promises";
import test from "node:test";
import { lookupResult, bindSubmission, resumeWrite } from "./resume.mjs";

const file = readFileSync(new URL("./hosted-receipts.mjs",import.meta.url),"utf8");
const body = file.slice(file.indexOf("const batchHeader"),file.indexOf("function readReceipt("))
  + file.slice(file.indexOf("function enqueueLookup"),file.indexOf("export function receiptObserver"));
const { selectGroup, decodeBatch, lookupPressure } = Function("createHash","lookupResult",
  body + "\nreturn { selectGroup, decodeBatch, lookupPressure };")(createHash,lookupResult);

const project = "proj_"+"a".repeat(26);
const tenant = {project,port:443,revision:"b".repeat(40),agent:{}};
const entry = (i,overrides={},credential="A",operation="media") => ({
  i, tenant:{...tenant,...overrides}, bound:{operation,headers:{Authorization:credential,"Idempotency-Key":"synthetic-"+i}}
});
const req = i => ({method:"GET",operation:"media",headers:entry(i).bound.headers});
const requests = [req(1),req(2),req(3)];
const h = {"tokencraft-receipt-checked-at":"2026-12-29T02:09:03.123+00:00","content-type":"application/json","cache-control":"private, no-store"};
const doc = { project_id:project, items:requests.map((r,i) => {
  const id=i===1?null:"req_"+String(i).repeat(26);
  return {key_sha256:createHash("sha256").update(r.headers["Idempotency-Key"]).digest("hex"),id,status_url:id&&"/v1/requests/"+id};
}) };
const decode = (data=doc,status=200,headers=h) => decodeBatch(project,requests,status,headers,JSON.stringify(data));

test("only distinct simultaneous direct keys in one project and credential join a read",()=>{
  const other=[entry(30,{project:"proj_"+"z".repeat(26)}),entry(31,{},"B"),entry(32,{port:80}),entry(33,{agent:{}}),
    entry(34,{revision:"wrong"}),entry(35,{},"A","workflow"),entry(0)];
  const queue=[...other,...Array.from({length:10},(_,i)=>entry(i+1,{},"A",i%2?"chat":"media"))];
  assert.deepEqual(selectGroup(queue,entry(0),8).map(x=>x.i),[0,1,2,3,4,5,6,7]);
  assert.deepEqual(queue,[...other,entry(8,{},"A","chat"),entry(9),entry(10,{},"A","chat")]);
  assert.equal(selectGroup(queue,entry(7,{},"A","workflow"),8).length,1);
  assert.equal(selectGroup(queue,entry(7),1).length,1);
});
test("warm only after conclusive reads, cool after widespread failures or inactivity",()=>{
  const s=lookupPressure();
  const busy={status:503,code:"service_unavailable"};
  assert.equal(s.limit(1),1);
  s.observe({code:"absent_at_check"},project,5);
  assert.equal(s.limit(6),16);
  assert.equal(s.limit(2005),1);
  s.observe(decode(),project,2100);
  for(let i=0;i<13;i++)s.observe(busy,project,2200+i);
  assert.equal(s.spacing(2220,1000),25);
  assert.equal(s.limit(2220),16);
  s.observe(busy,"different",2250);
  assert.equal(s.limit(2260),1);
  assert.equal(s.spacing(2260,1000),150);
  assert.equal(s.spacing(2260,-27000),25);
  assert.equal(s.spacing(4300,1000),25);
  s.observe({code:"ok"},project,4301);
  assert.equal(s.spacing(4302,1000),25);
  assert.equal(s.limit(4302),16);
});
test("the digest, project, receipt and URL are bound in order, with explicit nulls for absences",()=>{
  const valid=decode();
  assert.deepEqual(valid.map(x=>x.code),["ok","absent_at_check","ok"]);
  assert.equal(valid[2].receipt,doc.items[2].id);
  for(const mutate of [
    d=>d.items.reverse(),d=>d.items.pop(),d=>d.items.push(d.items[2]),d=>d.items[2]=null,
    d=>d.project_id+="z",d=>d.error={},d=>delete d.items[1].id,d=>delete d.items[1].status_url,
    d=>d.items[1].status_url="unknown",d=>d.items[0].id="invalid",d=>d.items[0].key_sha256=d.items[2].key_sha256,
    d=>d.items[0].status_url+="/other",d=>d.items[0].extra=true,
    d=>Object.assign(d.items[0],{id:d.items[2].id,status_url:d.items[2].status_url})
  ]) {
    const data=structuredClone(doc); mutate(data);
    assert.equal(decode(data).code,"invalid_lookup");
  }
});
test("errors and missing or invalid metadata never prove a checked absence",()=>{
  for(const status of [0,201,301,401,403,404,409,500,503])
    assert.equal(decode(doc,status).code,"invalid_lookup");
  for(const bad of [{"content-type":"text/html"},{"cache-control":"private"},{"tokencraft-request-id":"unexpected"},
    {location:"/other"},{"tokencraft-receipt-checked-at":"42"},{"tokencraft-receipt-checked-at":undefined}])
    assert.equal(decode(doc,200,{...h,...bad}).code,"invalid_lookup");
  assert.equal(decodeBatch(project,requests,200,h,"{").code,"invalid_lookup");
  const transient=decode({error:{code:"receipt_recovery_busy"}},503,{"retry-after":"2"});
  assert.equal(transient.code,"service_unavailable");
  assert.equal(transient.retryAfterMs,2000);
});
function scheduler(send) {
  const queue = file.slice(file.indexOf("  const work = new Set()"),file.indexOf("  function track("));
  return Function("readReceipt","hosted",body+queue+
    "\nreturn {reserve,pressure,stats:()=>({active,peak,reads,physical,batches,batchedKeys,waiting:waiting.length,pending:pending.size})};")(send,{});
}
const admission = (s,i,signal,skip=false,op="media")=>{
  const e=entry(i,{},"A",op);
  let dispatch;
  return Promise.resolve(s.reserve(signal,performance.now(),e.tenant,e.bound,fn=>{dispatch=fn;})).then(async release=>{
    if(!release)return "expired";
    try {return skip?"skipped":await dispatch(req(i),signal);} finally {release();}
  });
};
test("expiry before and after dispatch cannot settle siblings or leak a physical slot", async()=>{
  const pending=[];
  const s=scheduler((host,t,rs,signal)=>new Promise(resolve=>{
    pending.push({rs,resolve,signal});
    signal.addEventListener("abort",()=>resolve({status:0,code:"transport_error"}),{once:true});
  }));
  s.pressure.observe({code:"ok"},project,performance.now());
  const c=Array.from({length:5},()=>new AbortController());
  const tasks=c.map((ctl,i)=>admission(s,i,ctl.signal,i===4));
  c[2].abort();
  assert.equal(await tasks[2],"expired");
  await pause(50);
  assert.equal(pending.length,2);
  assert.equal(await tasks[4],"skipped");
  assert.equal(pending[1].rs.length,2);
  c[1].abort();
  assert.equal((await tasks[1]).code,"transport_error");
  assert.equal(pending[1].signal.aborted,false);
  c[0].abort();
  assert.equal((await tasks[0]).code,"transport_error");
  assert.equal(pending[0].signal.aborted,true);
  pending[1].resolve([{code:"ok"},{code:"absent_at_check"}]);
  assert.equal((await tasks[3]).code,"absent_at_check");
  await pause(5);
  assert.deepEqual(s.stats(),{active:0,peak:2,reads:3,physical:2,batches:1,batchedKeys:2,waiting:0,pending:0});
});
test("a blocked transport holds its own slot, with at most ten and paced admissions",async()=>{
  const starts=[], releases=[];
  const s=scheduler(()=>new Promise(resolve=>{starts.push(performance.now());releases.push(resolve);}));
  const all=Array.from({length:11},(_,i)=>admission(s,i,new AbortController().signal,false,"workflow"));
  for(let i=0;i<100&&starts.length<10;i++)await pause(10);
  await pause(40);
  assert.equal(starts.length,10);
  assert.equal(s.stats().active,10);
  assert.equal(s.stats().waiting,1);
  releases[0]({code:"ok"});
  await pause(20);
  assert.equal(starts.length,11);
  for(let i=1;i<starts.length;i++)assert.ok(starts[i]-starts[i-1]>=24);
  releases.forEach(r=>r({code:"ok"}));await Promise.all(all);await pause(5);
  assert.equal(s.stats().pending,0);
  assert.equal(s.stats().peak,10);
});

const takeForRead = Function(body + "\nreturn takeForRead;")();
const oldFirst = {take:queue=>queue.shift()};
const item = (n,at=1010,extra={},auth="A",op="media") => ({...entry(n,extra,auth,op),started:at});
const fixture=()=>[item(0,1000,{},"A","workflow"),...Array.from({length:15},(_,i)=>item(1+i))];
test("bounded head start preserves a turn for old requests and respects deadlines",()=>{
  assert.equal(takeForRead(fixture(),4000,8,oldFirst,1).i,1);
  for(const [now,cap,turn] of [[4000,1,1],[4000,8,0],[4000,8,5],[25000,8,1],[30500,8,1]]) {
    assert.equal(takeForRead(fixture(),now,cap,oldFirst,turn).i,0);
  }
  const late=fixture();late.slice(1).forEach(e=>e.started=4501);
  assert.equal(takeForRead(late,6500,8,oldFirst,1).i,0);
  assert.equal(takeForRead(fixture().slice(0,15),4500,8,oldFirst,1).i,0);
});
test("a full group needs distinct keys on the same authenticated transport",()=>{
  for(const mismatch of [item(8,1010,{},"B"),item(8,1010,{revision:"changed"}),item(1),
    item(8,1010,{agent:{}}),item(8,1010,{project:"proj_"+"z".repeat(26)}),item(8,1010,{port:80})]){
    const q=fixture();
    q[8]=mismatch;
    for(let i=9;i<q.length;i++)q[i]=item(i,1010,{},"A","workflow");
    assert.equal(takeForRead(q,5000,8,oldFirst,1).i,0);
    assert.equal(q.length,15);
  }
});

test("probe workflow scopes first only while every deadline is far enough away",()=>{
  const backlog = () => [...fixture().slice(1),item(88,1200,{},"A","workflow")];
  assert.equal(takeForRead(backlog(),4000,1,oldFirst,2).i,88);
  assert.equal(takeForRead(backlog(),25010,1,oldFirst,2).i,1);
  const delayed=backlog();
  delayed.at(-1).started=4511;
  assert.equal(takeForRead(delayed,4000,1,oldFirst,2).i,1);
});
test("leave room for retry after a partial batch without displacing urgent entries",()=>{
  const q=()=>fixture().map((e,i)=>i===1?e:item(i,1000+i,{},"A","workflow"));
  for(const [now,turn,id] of [[17999,2,0],[18000,2,1],[22000,2,1],[22500,2,1],[24000,5,0],[24999,3,1],[25000,2,0]])
    assert.equal(takeForRead(q(),now,8,oldFirst,turn).i,id);
});
test("probe cadence adapts only to a recent sustained cross-project outage",()=>{
  const q=lookupPressure(), unavailable={status:503,code:"service_unavailable"};
  for(let i=0;i<10;i++)q.observe(unavailable,"A",100+i,600);
  assert.equal(q.spacing(120,0),25);
  q.observe(unavailable,"B",121,600);
  assert.equal(q.spacing(122,0),110);
  q.observe(unavailable,"B",123,10);
  assert.equal(q.spacing(124,0),150);
  for(let i=0;i<4;i++)q.observe(unavailable,"B",125+i,500);
  assert.equal(q.spacing(129,0),150);
  q.observe(unavailable,"B",130,500);
  assert.equal(q.spacing(131,0),110);
  assert.equal(q.spacing(2131,0),25);
  q.observe({code:"ok"},"A",2150,25);
  assert.equal(q.limit(2160),16);
  assert.equal(q.spacing(2160,0),25);
});

test("short keys use the new count limit within the original header budget",()=>{
  const slots=Array.from({length:20},(_,i)=>entry(i+1));
  const group=selectGroup(slots,entry(0),99);
  assert.equal(group.length,16);
  assert.equal(slots[0].i,16);
  const wide=i=>{const x=entry(i);x.bound.headers["Idempotency-Key"]=String(i).padStart(128,"a");return x;};
  const long=Array.from({length:14},(_,i)=>wide(i+1));
  const full=selectGroup(long,wide(0),16);
  assert.equal(full.length,8);
  assert.equal(full.map(x=>x.bound.headers["Idempotency-Key"]).join(",").length,1031);
  assert.equal(long[0].i,8);
  const mixed=Array.from({length:7},(_,i)=>wide(i+1)).concat([wide(8),entry(9)]);
  const first=entry(0);
  assert.deepEqual(selectGroup(mixed,first,16).map(e=>e.i),[0,1,2,3,4,5,6,7,9]);
  assert.deepEqual(mixed.map(e=>e.i),[8]);
});

test("only recent slow successes from multiple projects allow extra workflow reads", () => {
  const pressure = lookupPressure();
  const ok = {code:"ok"};
  for (const at of [10, 20, 30]) pressure.observe(ok, "A", at, 600);
  assert.equal(pressure.canOverlap(31), false);
  pressure.observe({code:"absent_at_check"}, "B", 40, 700);
  assert.equal(pressure.canOverlap(41), true);
  assert.equal(pressure.canOverlap(2020), false);
  for (const failure of [null, {status:503,code:"service_unavailable"}, {code:"invalid_lookup"}, ok]) {
    for (const at of [2100, 2200, 2300]) pressure.observe(ok, String(at), at, 550);
    assert.equal(pressure.canOverlap(2301), true);
    pressure.observe(failure, "B", 2302, 20);
    assert.equal(pressure.canOverlap(2303), false);
  }
});

test("a backlog borrows three workflow slots without displacing direct groups", async () => {
  const pending = [];
  const s = scheduler((host, t, requests, signal) => new Promise(resolve => {
    pending.push(requests);
    signal.addEventListener("abort", () => resolve({status:0, code:"transport_error"}), {once:true});
  }));
  const controllers = [];
  const tasks = [];
  const submit = (i, op) => {
    const controller = new AbortController();
    controllers.push(controller);
    tasks.push(admission(s, i, controller.signal, false, op));
  };
  try {
    for (let i = 0; i < 12; i++) submit(i, "workflow");
    const waitFor = async n => {
      const until = performance.now() + 1200;
      while (pending.length < n && performance.now() < until) await pause(10);
      assert.equal(pending.length, n);
    };
    await waitFor(10);
    for (const source of ["A", "B", "A"]) s.pressure.observe({code:"ok"}, source, performance.now(), 600);
    submit(12, "media");
    submit(13, "media");
    await waitFor(13);
    assert.equal(pending.at(-1).length, 2);
    submit(14, "workflow");
    await pause(60);
    assert.equal(s.stats().peak, 13);
    assert.equal(s.stats().waiting, 1);
  } finally {
    for (const c of controllers) c.abort();
    await Promise.all(tasks);
  }
});

async function delayedWorkflow({maxMs, attempts, lastHint, readyAt = 22000, jitter = 0} = {}) {
  const bound = bindSubmission({
    target: "/v1/projects/" + project + "/workflow-endpoints/wf_" + "b".repeat(26) + "/runs",
    token: "fixture", intent: "fixture-workflow", body: {}
  }, "workflow");
  let clock = 0, held = 0;
  const calls = [];
  const result = await resumeWrite(bound, async request => {
    if (!calls.length) {
      assert.equal(request, bound);
    } else {
      assert.equal(held, 1);
      assert.equal(request.method, "GET");
      assert.equal(request.target, bound.target + "/receipt");
      assert.equal(request.headers["Idempotency-Key"], "fixture-workflow");
      assert.equal(request.payload, undefined);
    }
    calls.push(clock);
    if (clock >= readyAt) return {status: 200, verified: true, code: "ok", receipt: "wfr_" + "a".repeat(26)};
    if (calls.length >= 2 && calls.length <= 4) return {status: 0, code: "transport_error"};
    return {status: 503, code: "service_unavailable", retryAfterMs: calls.length === 5 ? lastHint : 2000};
  }, {
    maxMs, attempts, now: () => clock, random: () => jitter,
    wait: async delay => { assert.equal(held, 0); clock += delay; },
    reserve: async () => { held++; return () => { held--; }; }
  });
  assert.equal(held, 0);
  return {state: result.state, calls};
}

test("reserve the last workflow lookup for writer recovery without an additional request", async () => {
  const r = await delayedWorkflow();
  assert.deepEqual(r, {state: "confirmed", calls: [0, 2000, 3000, 5000, 9000, 24000]});
  const late = await delayedWorkflow({jitter: 0.99});
  assert.equal(late.calls.at(-1), 24247);
  assert.equal(late.state, "confirmed");
  assert.equal((await delayedWorkflow({readyAt: 4000})).calls.at(-1), 5000);
});

test("late workflow lookup respects server hints, shorter budgets and exhaustion", async () => {
  const later = await delayedWorkflow({lastHint: 18000});
  assert.equal(later.calls.at(-1), 27000);
  const blocked = await delayedWorkflow({lastHint: 21000});
  assert.equal(blocked.state, "unconfirmed");
  assert.equal(blocked.calls.length, 5);
  const short = await delayedWorkflow({maxMs: 14000});
  assert.equal(short.state, "unconfirmed");
  assert.equal(short.calls.length, 5);
  const capped = await delayedWorkflow({attempts: 4});
  assert.equal(capped.state, "unconfirmed");
  assert.equal(capped.calls.length, 4);
  assert.equal((await delayedWorkflow({readyAt: Infinity})).state, "unconfirmed");
});
