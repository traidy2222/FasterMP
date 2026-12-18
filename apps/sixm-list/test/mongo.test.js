// The list's copies sharing through MongoDB Atlas: lib/mongo.js with lib/store.js copyRows.

import assert from "node:assert/strict";
import { test } from "node:test";

import { createMongoBackend } from "../lib/mongo.js";
import { MONGO_SYNC_EVERY_MS, MONGO_SYNC_PAUSE_MS, copyRows, createSyncedStore } from "../lib/store.js";

// A stand-in for Atlas: the few collection calls the backend makes.
function atlas() {
  const data = { lists: new Map(), icons: new Map() };
  const state = { data, down: false, connects: 0, writes: 0, before: null };
  const fail = () => { if (state.down) throw new Error("connection refused"); };
  const copy = (doc) => (doc ? structuredClone(doc) : null);
  function collection(name) {
    const docs = data[name];
    return {
      async createIndex() {},
      async findOne({ _id }) { fail(); return copy(docs.get(_id)); },
      async insertOne(doc) {
        fail();
        if (docs.has(doc._id)) throw Object.assign(new Error("duplicate key"), { code: 11000 });
        docs.set(doc._id, copy(doc));
        state.writes++;
      },
      async updateOne(filter, { $set }, opts = {}) {
        fail();
        // Another copy writing between this one's read and write.
        if (state.before) { const f = state.before; state.before = null; await f(); }
        const doc = docs.get(filter._id);
        if (!doc) {
          if (!opts.upsert) return { matchedCount: 0 };
          docs.set(filter._id, { _id: filter._id, ...structuredClone($set) });
          state.writes++;
          return { matchedCount: 0, upsertedCount: 1 };
        }
        if ("v" in filter && doc.v !== filter.v) return { matchedCount: 0 };
        Object.assign(doc, structuredClone($set));
        state.writes++;
        return { matchedCount: 1 };
      },
    };
  }
  state.connect = async () => {
    state.connects++;
    return { async connect() { fail(); }, db: () => ({ collection }) };
  };
  return state;
}

const at = { ms: 2_000_000 };
const backend = (db) => createMongoBackend({ prefix: "sixm:", copyRows, connect: db.connect, now: () => at.ms, waitMs: 500 });
const make = (db) => createSyncedStore({
  backend: backend(db), now: () => at.ms, syncEveryMs: MONGO_SYNC_EVERY_MS, pauseMs: MONGO_SYNC_PAUSE_MS,
});
const beat = (store, key, ip = "192.0.2.1") => {
  const time = Math.floor(at.ms / 1000);
  return store.put(key, { key, time, seen: time, players: [] }, 180, { ownerIp: ip, beatTime: time, nowSec: time });
};
const names = async (store) => (await store.all()).map((s) => s.key).sort();
const shared = (db) => db.data.lists.get("sixm:synced")?.rows.map(([k]) => k).sort() ?? [];

test("two copies agree within seconds through Atlas", async () => {
  const db = atlas();
  const one = make(db);
  const two = make(db);
  await beat(one, "a");
  await one.all();
  assert.deepEqual(await names(two), ["a"]);
  at.ms += 1_000;
  await beat(two, "b");
  at.ms += MONGO_SYNC_EVERY_MS + 1;
  await two.all();
  assert.deepEqual(await names(one), ["a", "b"]);
  assert.deepEqual(shared(db), ["a", "b"]);
  assert.equal(db.connects, 2, "one connection per copy, kept");
});

test("a goodbye reaches the other copy and isn't brought back", async () => {
  const db = atlas();
  const one = make(db);
  const two = make(db);
  await beat(one, "a");
  await one.all();
  assert.deepEqual(await names(two), ["a"]);
  at.ms += 2_000;
  assert.equal((await one.remove("a", { beatTime: Math.floor(at.ms / 1000) })).ok, true);
  at.ms += MONGO_SYNC_EVERY_MS + 1;
  assert.deepEqual(await names(two), []);
  assert.equal(JSON.parse(db.data.lists.get("sixm:synced").rows.find(([k]) => k === "a")[1]).gone, true);
});

test("a copy that wrote meanwhile isn't overwritten: the loser reads again", async () => {
  const db = atlas();
  const one = make(db);
  const two = make(db);
  await beat(one, "a");
  await one.all();
  await two.all();
  at.ms += 1_000;
  await beat(two, "b");
  await beat(one, "c");
  // While two copies its row, one's copy lands first.
  db.before = async () => {
    at.ms += MONGO_SYNC_EVERY_MS + 1;
    await one.all();
  };
  at.ms += MONGO_SYNC_EVERY_MS + 1;
  await two.all();
  assert.deepEqual(shared(db), ["a", "b", "c"]);
  assert.deepEqual(await names(two), ["a", "b", "c"]);
});

test("Atlas down: the list goes on from memory and catches up a minute later", async (t) => {
  t.mock.method(console, "error", () => {});
  const db = atlas();
  db.down = true;
  const store = make(db);
  assert.equal((await beat(store, "a")).ok, true);
  assert.deepEqual(await names(store), ["a"]);
  db.down = false;
  at.ms += MONGO_SYNC_PAUSE_MS + 1;
  await beat(store, "a");
  await names(store);
  assert.deepEqual(shared(db), ["a"]);
});

test("the shared caps hold across copies", async () => {
  const db = atlas();
  const limits = { maxServers: 2, maxServersPerIp: 1 };
  const mk = () => createSyncedStore({ backend: backend(db), now: () => at.ms, limits, syncEveryMs: MONGO_SYNC_EVERY_MS });
  const one = mk();
  const two = mk();
  await beat(one, "a", "192.0.2.1");
  await one.all();
  await beat(two, "b", "192.0.2.1"); // same owner as a: one per address
  await beat(two, "c", "192.0.2.2");
  at.ms += MONGO_SYNC_EVERY_MS + 1;
  await two.all();
  assert.deepEqual(shared(db), ["a", "c"]);
});

test("icons are kept for their time and then not given", async () => {
  const db = atlas();
  const b = backend(db);
  await b.setIcon("h1", "cG5n", 60);
  assert.equal(await b.getIcon("h1"), "cG5n");
  assert.equal(await b.getIcon("nope"), null);
  at.ms += 61_000;
  assert.equal(await b.getIcon("h1"), null, "expired, even before Atlas deletes it");
});

test("a broken document is read as empty rows, not a crash", async () => {
  const db = atlas();
  db.data.lists.set("sixm:synced", { _id: "sixm:synced", v: 3, rows: [["a", 5], "x", null, ["b", "not json"]] });
  const store = make(db);
  await beat(store, "c");
  assert.deepEqual(await names(store), ["c"]);
  assert.deepEqual(shared(db), ["c"]);
  assert.equal(db.data.lists.get("sixm:synced").v, 4);
});

test("copyRows keeps a newer version, refuses an expired one and reports changes", () => {
  const row = (k, time, until, extra = {}) => [k, JSON.stringify({ value: { key: k, time }, until, owner: "o", ...extra })];
  const old = [row("a", 1, 9_999)];
  assert.equal(copyRows(old, [], 100, 10, 10, 20).changed, false);
  const newer = copyRows(old, [row("a", 2, 9_999)], 100, 10, 10, 20);
  assert.equal(newer.changed, true);
  assert.equal(JSON.parse(newer.rows.get("a")).value.time, 2);
  assert.equal(copyRows(old, [row("a", 0, 9_999)], 100, 10, 10, 20).changed, false, "older loses");
  assert.equal(copyRows(old, [], 10_000, 10, 10, 20).rows.size, 0, "expired");
  assert.equal(copyRows([row("a", 1, 9_999, { owner: 5 })], [], 100, 10, 10, 20).rows.size, 0, "foreign");
});

// The port against the real Lua: the same random rows through COPY on Redis and through copyRows.
const REDIS_URL = (process.env.UPSTASH_REDIS_REST_URL || "").trim().replace(/\/+$/, "");
const REDIS_TOKEN = (process.env.UPSTASH_REDIS_REST_TOKEN || "").trim();

test("copyRows agrees with the COPY script on real Redis", {
  skip: REDIS_URL && REDIS_TOKEN ? false : "set UPSTASH_REDIS_REST_URL and UPSTASH_REDIS_REST_TOKEN to run",
}, async () => {
  const { COPY } = await import("../lib/store.js");
  const redis = async (cmd) => {
    const r = await fetch(REDIS_URL, { method: "POST", headers: { Authorization: `Bearer ${REDIS_TOKEN}`, "Content-Type": "application/json" }, body: JSON.stringify(cmd) });
    const { result, error } = await r.json();
    if (error) throw new Error(error);
    return result;
  };
  let seed = 7;
  const rand = (n) => { seed = (seed * 1103515245 + 12345) % 2147483648; return seed % n; };
  const now = 1_000;
  for (let round = 0; round < 200; round++) {
    const cap = 1 + rand(5), per = 1 + rand(3), limit = cap + 1 + rand(4);
    const row = () => {
      const k = `k${rand(8)}`;
      const m = { value: { key: rand(10) ? k : "other", time: rand(6) }, until: now - 5 + rand(20), owner: `o${rand(3)}` };
      if (rand(3) === 0) { m.gone = true; m.owner = ""; }
      return [k, rand(25) ? JSON.stringify(m) : "{not json"];
    };
    const old = new Map();
    for (let i = rand(8); i > 0; i--) { const [k, raw] = row(); old.set(k, raw); }
    const incoming = Array.from({ length: rand(8) }, row);
    const key = `sixm-test:copy:${round}`;
    await redis(["DEL", key]);
    if (old.size) await redis(["HSET", key, ...[...old].flat()]);
    const flat = await redis(["EVAL", COPY, "1", key, ...[now, cap, per, limit].map(String), ...incoming.flat()]);
    const lua = new Map();
    for (let i = 0; i < flat.length; i += 2) lua.set(flat[i], flat[i + 1]);
    const js = copyRows([...old], incoming, now, cap, per, limit).rows;
    assert.deepEqual([...js].sort(), [...lua].sort(), `round ${round}: cap ${cap} per ${per} limit ${limit}`);
    await redis(["DEL", key]);
  }
});
