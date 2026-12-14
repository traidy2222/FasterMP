// Public, display-only hints. Never consulted by heartbeat admission or Redis.
import { listingOf } from "./listing.js";
import { readBoundedBody } from "./limits.js";

const DISPLAY_SECONDS = 360;
const MAX_BYTES = 1_048_576;
const INTERVAL = 60_000;
// Two copies' clocks may differ this much: such a row counts as seen now.
const CLOCK_SKEW = 30;

// Deployment configuration only. In particular, never use the incoming host.
export function deploymentSeed({ VERCEL_ENV, VERCEL_PROJECT_PRODUCTION_URL: host } = process.env) {
  if (VERCEL_ENV !== "production" || !host || !/^[a-z0-9.-]+$/i.test(host)) return null;
  return signal => fetch(`https://${host}/api/servers?seed=1`, {
    signal, redirect: "error", headers: { "x-sixm-seed": "1" },
  });
}

// Reconstruct only public fields. An implicit address is present only in join.
// A row that can't be used is null: it costs itself, not the others.
function decode(p, sec) {
  const host = typeof p?.join === "string" && /^\[?([a-zA-Z0-9.:-]{1,253})\]?:\d+$/.exec(p.join);
  if (!host || typeof p.key !== "string" || !/^[0-9a-f]{64}$/.test(p.key) ||
      !Number.isSafeInteger(p.seen) || !Number.isSafeInteger(p.since) ||
      p.since < 0 || p.since > p.seen || p.seen > sec + CLOCK_SKEW ||
      !Array.isArray(p.players) || !Array.isArray(p.tags)) return null;
  const row = listingOf(p, host[1]);
  if (typeof row === "string" || row.join !== p.join) return null;
  return { ...row, key: p.key, seen: Math.min(p.seen, sec), since: Math.min(p.since, sec) };
}

export function publicHints({ now, maxServers, seed, waitMs = 400 }) {
  const notes = new Map();
  let next = 0;
  let cacheAfter = seed ? Infinity : 0;
  let generation = 0;
  const seconds = () => Math.floor(now() / 1000);
  function prune() {
    const cutoff = seconds() - DISPLAY_SECONDS;
    for (const [k, row] of notes) if (row.seen <= cutoff) notes.delete(k);
  }

  function remember(row, local = true) {
    if (row.seen <= seconds() - DISPLAY_SECONDS) return;
    const old = notes.get(row.key);
    if (!old && notes.size >= maxServers) {
      if (!local) return;
      notes.delete(notes.keys().next().value);
    }
    if (!local && (!old || row.seen > old.seen)) cacheAfter = 0;
    const latest = old && (old.seen > row.seen || (!local && old.seen === row.seen)) ? old : row;
    notes.set(row.key, { ...latest, since: Math.min(old?.since ?? row.since, row.since) });
  }

  async function refresh(gone) {
    if (!seed || now() < next) return;
    next = now() + INTERVAL;
    cacheAfter = Math.min(cacheAfter, next);
    const version = generation;
    const controller = new AbortController();
    const read = async () => {
      const response = await seed(controller.signal);
      if (!response.ok) return [];
      const data = JSON.parse(await readBoundedBody(response, MAX_BYTES));
      if (!Array.isArray(data?.servers) || data.servers.length > maxServers) return [];
      const sec = seconds();
      return data.servers.map(row => decode(row, sec)).filter(Boolean);
    };
    let timer;
    try {
      const timeout = new Promise(resolve => { timer = setTimeout(() => resolve([]), waitMs); });
      const rows = await Promise.race([read(), timeout]);
      if (version !== generation) return;
      prune();
      for (const row of rows) if (!gone.has(row.key)) remember(row, false);
    } catch {
      // A partial, broken or unavailable peer never replaces our list.
    } finally {
      clearTimeout(timer);
      controller.abort();
    }
  }

  return {
    refresh, remember,
    forget: key => notes.delete(key),
    reset() { generation++; notes.clear(); cacheAfter = seed ? Infinity : 0; },
    show(local) {
      prune();
      const rows = new Map(local.map(row => [row.key, row]));
      for (const [k, note] of notes) {
        const own = rows.get(k);
        if (own) rows.set(k, { ...(note.seen > own.seen ? note : own), since: Math.min(own.since, note.since) });
        else if (rows.size < maxServers) rows.set(k, note);
      }
      return { servers: [...rows.values()], cacheable: now() >= cacheAfter && rows.size > 0 };
    },
  };
}
