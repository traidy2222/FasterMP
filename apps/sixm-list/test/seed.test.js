import assert from "node:assert/strict";
import { test } from "node:test";
import { createSyncedStore, setStore, SYNC_PAUSE_MS } from "../lib/store.js";
import { deploymentSeed } from "../lib/seed.js";
import { GET } from "../routes/servers.js";

const row = (k, seen) => ({
  key: k.repeat(64), name: k, port: 42, version: 1, max_players: 8,
  players: [], tags: [], address: null, join: "192.0.2.1:42",
  seen, since: seen, fingerprint: "f".repeat(64),
});
const answer = (...servers) => Response.json({ servers });
function fixture(t) {
  t.mock.method(console, "error", () => {});
  const clock = { sec: 1000, recovered: false };
  clock.copy = (seed, limits) => createSyncedStore({
    now: () => clock.sec * 1000, url: "https://db.invalid", seed, waitMs: 40, limits,
    fetchImpl: async () => clock.recovered ? Response.json({ result: [] }) : Response.error(),
  });
  return clock;
}
const show = async s => (await s.display(false)).servers;
const keys = async s => (await show(s)).map(x => x.name).sort();
const beat = (s, k, sec) => s.put(row(k, sec).key, { ...row(k, sec), time: sec }, 180, { ownerIp: "ip" });

test("cold and short answers merge; local limits, ownership and goodbye are independent", async t => {
  const c = fixture(t);
  let calls = 0;
  const s = c.copy(() => ++calls === 1 ? answer(row("a", 999), row("b", 998)) : answer(row("b", 1060)),
    { maxServers: 2, maxServersPerIp: 1 });
  assert.deepEqual(await keys(s), ["a", "b"]);
  assert.equal(await s.get(row("a").key), null);
  assert.equal((await beat(s, "a", c.sec)).ok, true);
  assert.equal((await beat(s, "c", c.sec)).reason, "ip");
  assert.equal((await show(s)).find(r => r.name === "a").since, 999);
  c.sec += 60;
  assert.deepEqual(await keys(s), ["a", "b"]);
  assert.equal(calls, 2);
  assert.equal((await s.remove(row("b").key, { beatTime: c.sec })).ok, true);
  c.sec += 60;
  assert.deepEqual(await keys(s), ["a"]);
  c.sec += 240;
  assert.deepEqual(await keys(s), []);
});

for (const n of [2, 3]) test(n + " copies: sparse routing and no renewal by circulation", async t => {
  const c = fixture(t);
  const copies = Array.from({ length: n }, (_, i) => c.copy(async () =>
    answer(...(await copies[(i + n - 1) % n].display(true)).servers)));
  for (let i = 0; i <= 20; i++) {
    await beat(copies[i % 10 === 9 ? n - 1 : 0], "a", c.sec);
    for (const copy of copies) assert.deepEqual(await keys(copy), ["a"]);
    c.sec += 30;
  }
  for (let i = 0; i < 6; i++) {
    for (const copy of copies) await show(copy);
    c.sec += 60;
  }
  for (const copy of copies) assert.deepEqual(await keys(copy), []);
});

test("peer failures, oversized streams and malformed snapshots do nothing", async t => {
  const c = fixture(t);
  for (const seed of [
    () => { throw Error("offline"); }, () => answer(), () => new Response("{"),
    () => answer({}), () => answer(row("a", 1031)), () => answer({ ...row("a", 998), join: "elsewhere" }),
    () => answer({ ...row("a", 998), description: "x".repeat(1048576) }),
    () => new Promise(() => {}),
  ]) {
    const s = c.copy(seed);
    await beat(s, "b", c.sec);
    assert.deepEqual(await keys(s), ["b"]);
  }
});

test("a row that can't be used costs itself only, and another copy's clock may be a little ahead", async t => {
  const c = fixture(t);
  const s = c.copy(() => answer(row("a", 1009), { ...row("b", 998), key: "x" }, null, row("d", 998)));
  assert.deepEqual(await keys(s), ["a", "d"]);
  // Seen now at the latest: a clock ahead doesn't keep a row longer.
  assert.equal((await show(s)).find(r => r.name === "a").seen, 1000);
});

test("no loop or host reflection; no waiting on a heartbeat, even on a hung peer", async t => {
  const c = fixture(t);
  const env = { VERCEL_ENV: "production", VERCEL_PROJECT_PRODUCTION_URL: "site.example" };
  assert.equal(typeof deploymentSeed(env), "function");
  assert.equal(deploymentSeed({ ...env, VERCEL_ENV: "preview" }), null);
  assert.equal(deploymentSeed({ ...env, VERCEL_PROJECT_PRODUCTION_URL: "bad.example/path" }), null);
  let calls = 0;
  let release;
  const s = c.copy(async () => {
    calls++;
    await new Promise(resolve => { release = resolve; });
    return GET(new Request("https://fixture.invalid/api/servers?seed=1"));
  });
  setStore(s);
  try {
    const pending = GET(new Request("https://fixture.invalid/api/servers"));
    await new Promise(resolve => setImmediate(resolve));
    assert.equal((await beat(s, "a", c.sec)).ok, true);
    const first = await GET(new Request("https://fixture.invalid/api/servers"));
    assert.equal(first.headers.get("cache-control"), "no-store");
    c.sec += 61;
    release();
    assert.equal((await (await pending).json()).servers.length, 1);
    assert.equal(calls, 1);
    c.recovered = true;
    c.sec += SYNC_PAUSE_MS / 1000;
    assert.deepEqual(await show(s), []);
    assert.equal(calls, 1);
  } finally { setStore(null); }
});

test("a stale peer answer arriving after a goodbye cannot revive the listing", async t => {
  const c = fixture(t);
  let finish;
  const s = c.copy(() => new Promise(resolve => { finish = resolve; }));
  await beat(s, "a", 1000);
  const response = show(s);
  await new Promise(resolve => setImmediate(resolve));
  await s.remove(row("a").key, { beatTime: 1001 });
  finish(answer(row("a", 1000)));
  assert.deepEqual(await response, []);
});
