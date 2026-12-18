// The list's shared database on MongoDB Atlas (MONGODB_URI), for
// createSyncedStore in lib/store.js. It does what Upstash's COPY script does,
// without Lua: in one transaction it reads every listing (one document each,
// so the list has no size limit of its own), merges this copy's changes in
// with `copyRows`, writes only the rows that changed and bumps a marker
// document. Two copies writing at once both write the marker, so one of them
// fails and runs again on the newer rows. Icons are documents of their own
// that Atlas deletes when they run out.
//
// Atlas has no monthly allowance of commands, so copies sync every few seconds
// (MONGO_SYNC_EVERY_MS) instead of every minute.

/** How long one database step waits at most. A cold start also connects (TLS, SRV lookup). */
export const MONGO_WAIT_MS = 4_000;
/** Transactions that lost to another copy's before this one gives up until the next sync. */
const TRIES = 5;
/** After the icons' expiry index couldn't be made, how long until it is tried again. */
export const INDEX_RETRY_MS = 10 * 60_000;
/** How often a copy deletes run-out icons itself, whether or not the index exists. */
export const ICON_SWEEP_MS = 60 * 60_000;

function within(promise, ms) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("database: no answer")), ms);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

const retryable = (e) => typeof e?.hasErrorLabel === "function" &&
  (e.hasErrorLabel("TransientTransactionError") || e.hasErrorLabel("UnknownTransactionCommitResult"));

export function createMongoBackend({ uri, prefix, copyRows, dbName = "fastermp", waitMs = MONGO_WAIT_MS,
  connect, now = () => Date.now() }) {
  let opened = null;
  let indexed = false;
  let nextIndexTry = 0;
  let nextSweep = 0;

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
    try {
      await client.connect();
    } catch (e) {
      await client.close().catch(() => {});
      throw e;
    }
    const db = client.db(dbName);
    return { client, marks: db.collection("lists"), rows: db.collection("listings"), icons: db.collection("icons") };
  }

  function collections() {
    if (!opened) {
      const attempt = open();
      opened = within(attempt, waitMs);
      opened.catch(() => {
        opened = null;
        // A connection that comes up after we stopped waiting is nobody's: close it.
        attempt.then((c) => c.client.close().catch(() => {}), () => {});
      });
    }
    return opened;
  }

  const id = prefix + "synced";
  const rowId = (k) => `${id}:${k}`;

  /** Run `work(session)` as one transaction, again when it lost to another copy's. */
  async function transaction(client, work) {
    const session = client.startSession();
    try {
      for (let i = 0; i < TRIES; i++) {
        session.startTransaction({ readConcern: { level: "snapshot" }, writeConcern: { w: "majority" } });
        try {
          const result = await work(session);
          await within(session.commitTransaction(), waitMs);
          return result;
        } catch (e) {
          await session.abortTransaction().catch(() => {});
          if (!retryable(e)) throw e;
        }
      }
      throw new Error("database: busy");
    } finally {
      await session.endSession().catch(() => {});
    }
  }

  /** The icons' expiry index, made once; tried again now and then if Atlas refused it. */
  async function ensureIndex(icons) {
    if (indexed || now() < nextIndexTry) return;
    try {
      await within(icons.createIndex({ expireAt: 1 }, { expireAfterSeconds: 0 }), waitMs);
      indexed = true;
    } catch (e) {
      nextIndexTry = now() + INDEX_RETRY_MS;
      console.error(`icons: no expiry index yet (${e?.message || e}); run-out icons are deleted hourly`);
    }
  }

  /** Run-out icons deleted by this copy, at most hourly: bounded even without the index. */
  async function sweep(icons) {
    if (now() < nextSweep) return;
    nextSweep = now() + ICON_SWEEP_MS;
    await within(icons.deleteMany({ expireAt: { $lte: new Date(now()) } }), waitMs).catch(() => {});
  }

  return {
    kind: "mongo",
    async copy(ms, cap, per, limit, ops) {
      const { client, marks, rows } = await collections();
      return transaction(client, async (session) => {
        const docs = await within(rows.find({ set: id }, { session }).toArray(), waitMs);
        const old = docs.filter((d) => typeof d.k === "string" && typeof d.raw === "string").map((d) => [d.k, d.raw]);
        const { rows: kept, changed } = copyRows(old, ops, ms, cap, per, limit);
        if (changed) {
          const was = new Map(old);
          const writes = [];
          for (const [k, raw] of kept) {
            if (was.get(k) !== raw) {
              writes.push({ replaceOne: { filter: { _id: rowId(k) }, replacement: { set: id, k, raw }, upsert: true } });
            }
          }
          const gone = docs.filter((d) => !kept.has(d.k)).map((d) => d._id);
          if (gone.length) writes.push({ deleteMany: { filter: { _id: { $in: gone } } } });
          if (writes.length) await within(rows.bulkWrite(writes, { session, ordered: true }), waitMs);
          // Every writing copy writes this one document, so two at once can't both commit.
          await within(marks.updateOne({ _id: id }, { $inc: { v: 1 } }, { upsert: true, session }), waitMs);
        }
        return [...kept].flat();
      });
    },
    async setIcon(hash, b64, seconds) {
      const { icons } = await collections();
      await ensureIndex(icons);
      await within(icons.updateOne(
        { _id: prefix + hash },
        { $set: { png: b64, expireAt: new Date(now() + seconds * 1000) } },
        { upsert: true },
      ), waitMs);
      await sweep(icons);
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
