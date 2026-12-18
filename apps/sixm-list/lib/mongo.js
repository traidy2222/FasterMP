// The list's shared database on MongoDB Atlas (MONGODB_URI), for
// createSyncedStore in lib/store.js. It does what Upstash's COPY script does,
// without Lua: the listings are one document, read, merged by `copyRows` and
// written back only if nobody wrote it meanwhile (its version `v`), else read
// again. Icons are documents of their own that Atlas deletes when they run out.
//
// Atlas has no monthly allowance of commands, so copies sync every few seconds
// (MONGO_SYNC_EVERY_MS) instead of every minute.

/** How long one database step waits at most. A cold start also connects (TLS, SRV lookup). */
export const MONGO_WAIT_MS = 4_000;
/** Writes that lost to another copy's before this one gives up until the next sync. */
const TRIES = 5;

function within(promise, ms) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("database: no answer")), ms);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

/** Only well-formed [key, raw JSON] pairs: anything else in the document is skipped. */
function pairs(rows) {
  return Array.isArray(rows)
    ? rows.filter((r) => Array.isArray(r) && r.length === 2 && typeof r[0] === "string" && typeof r[1] === "string")
    : [];
}

export function createMongoBackend({ uri, prefix, copyRows, dbName = "fastermp", waitMs = MONGO_WAIT_MS,
  connect, now = () => Date.now() }) {
  let opened = null;

  async function open() {
    const client = connect
      ? await connect()
      : new (await import("mongodb")).MongoClient(uri, {
        appName: "fastermp-list",
        serverSelectionTimeoutMS: waitMs,
        connectTimeoutMS: waitMs,
        socketTimeoutMS: waitMs * 2,
        maxPoolSize: 5,
      });
    await client.connect();
    const db = client.db(dbName);
    const icons = db.collection("icons");
    // Atlas deletes an icon once `expireAt` has passed (checked about once a minute).
    await icons.createIndex({ expireAt: 1 }, { expireAfterSeconds: 0 }).catch(() => {});
    return { lists: db.collection("lists"), icons };
  }

  function collections() {
    if (!opened) {
      opened = within(open(), waitMs);
      // A failed connection is tried again at the next sync, not kept.
      opened.catch(() => { opened = null; });
    }
    return opened;
  }

  const id = prefix + "synced";

  return {
    kind: "mongo",
    async copy(ms, cap, per, limit, ops) {
      const { lists } = await collections();
      for (let i = 0; i < TRIES; i++) {
        const doc = await within(lists.findOne({ _id: id }), waitMs);
        const { rows, changed } = copyRows(pairs(doc?.rows), ops, ms, cap, per, limit);
        const result = [...rows].flat();
        if (!changed && doc) return result;
        const next = [...rows];
        if (!doc) {
          try {
            await within(lists.insertOne({ _id: id, v: 1, rows: next }), waitMs);
            return result;
          } catch (e) {
            if (e?.code === 11000) continue; // another copy made it first
            throw e;
          }
        }
        const v = Number.isInteger(doc.v) ? doc.v : 0;
        const done = await within(lists.updateOne({ _id: id, v: doc.v }, { $set: { rows: next, v: v + 1 } }), waitMs);
        if (done.matchedCount === 1) return result;
      }
      throw new Error("database: busy");
    },
    async setIcon(hash, b64, seconds) {
      const { icons } = await collections();
      await within(icons.updateOne(
        { _id: prefix + hash },
        { $set: { png: b64, expireAt: new Date(now() + seconds * 1000) } },
        { upsert: true },
      ), waitMs);
    },
    async getIcon(hash) {
      const { icons } = await collections();
      const doc = await within(icons.findOne({ _id: prefix + hash }), waitMs);
      // Atlas removes expired icons only now and then.
      if (!doc || typeof doc.png !== "string" || !(doc.expireAt instanceof Date) || doc.expireAt.getTime() <= now()) {
        return null;
      }
      return doc.png;
    },
  };
}
