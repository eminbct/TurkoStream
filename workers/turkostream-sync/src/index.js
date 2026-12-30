// TurkoStream sync server (GPL-3.0-only). Every vault is a Durable Object of its
// own with one encrypted envelope in SQLite. It knows a vault's address, its
// revision, its size and the SHA-256 of its token. It cannot read what is inside
// and logs nothing.

const MAX_BYTES = 2 * 1024 * 1024;
// SQLite in a Durable Object takes 2 MB per row at most.
const CHUNK_BYTES = 512 * 1024;
const PATH = /^\/v1\/vault\/([0-9a-f]{64})$/;
const TOKEN = /^Bearer ([0-9a-f]{64})$/;

const reply = (status, body = null, headers = {}) =>
  new Response(body, { status, headers: { "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff", ...headers } });

const tag = (rev) => `"${rev}"`;

async function sha256(text) {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

// Takes the same time wherever the first difference is.
function same(a, b) {
  let diff = a.length ^ b.length;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i % b.length);
  return diff === 0;
}

// The body, or null when it is over the limit, whatever Content-Length says.
async function read(request) {
  if (Number(request.headers.get("Content-Length") ?? 0) > MAX_BYTES) return null;
  const parts = [];
  let size = 0;
  for await (const part of request.body ?? []) {
    size += part.byteLength;
    if (size > MAX_BYTES) return null;
    parts.push(part);
  }
  return new Blob(parts).arrayBuffer();
}

// Only the envelope's outside is looked at.
function revision(bytes) {
  try {
    const e = JSON.parse(new TextDecoder().decode(bytes));
    const fine = Number.isSafeInteger(e.rev) && Number.isSafeInteger(e.version) && typeof e.nonce_b64 === "string" && typeof e.ciphertext_b64 === "string";
    return fine && Object.keys(e).length === 4 ? e.rev : null;
  } catch {
    return null;
  }
}

export class VaultObject {
  constructor(ctx) {
    this.storage = ctx.storage;
    this.sql = ctx.storage.sql;
  }

  // { rev, auth }, or null for a vault nobody has written. Asking makes no
  // tables, so an address that was only asked for takes no space.
  meta() {
    const made = this.sql.exec("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'").toArray();
    return made.length ? (this.sql.exec("SELECT rev, auth FROM meta").toArray()[0] ?? null) : null;
  }

  async fetch(request) {
    const hash = await sha256(TOKEN.exec(request.headers.get("Authorization") ?? "")?.[1] ?? "");
    return request.method === "GET" ? this.get(request, hash) : this.put(request, hash);
  }

  get(request, hash) {
    const now = this.meta();
    if (!now) return reply(404);
    if (!same(hash, now.auth)) return reply(401);
    const headers = { ETag: tag(now.rev) };
    if (request.headers.get("If-None-Match") === headers.ETag) return reply(304, null, headers);
    const chunks = this.sql.exec("SELECT body FROM vault_chunks ORDER BY n").toArray();
    return reply(200, new Blob(chunks.map((c) => c.body)), { ...headers, "Content-Type": "application/json" });
  }

  async put(request, hash) {
    const match = request.headers.get("If-Match");
    // Taken in before anything is refused: an answer that leaves a large body
    // unread breaks the connection, and the other side never sees it.
    const body = await read(request);
    const rev = body && revision(body);
    // Nothing else runs in here, so of two devices at the same moment one wins.
    // It is written whole or not at all.
    return this.storage.transactionSync(() => {
      const now = this.meta();
      if (now && !same(hash, now.auth)) return reply(401);
      if (match === null) return reply(428);
      const current = tag(now?.rev ?? 0);
      if (match !== current) return reply(409, null, { ETag: current });
      if (!body) return reply(413);
      if (tag(rev - 1) !== match) return reply(400);
      this.sql.exec("CREATE TABLE IF NOT EXISTS meta (id INTEGER PRIMARY KEY CHECK (id = 1), rev INTEGER NOT NULL, auth TEXT NOT NULL)");
      this.sql.exec("CREATE TABLE IF NOT EXISTS vault_chunks (n INTEGER PRIMARY KEY, body BLOB NOT NULL)");
      this.sql.exec("DELETE FROM vault_chunks");
      for (let n = 0; n * CHUNK_BYTES < body.byteLength; n++) {
        this.sql.exec("INSERT INTO vault_chunks (n, body) VALUES (?, ?)", n, body.slice(n * CHUNK_BYTES, (n + 1) * CHUNK_BYTES));
      }
      this.sql.exec("INSERT INTO meta (id, rev, auth) VALUES (1, ?, ?) ON CONFLICT (id) DO UPDATE SET rev = excluded.rev", rev, hash);
      return reply(204, null, { ETag: tag(rev) });
    });
  }
}

export default {
  async fetch(request, env) {
    const id = PATH.exec(new URL(request.url).pathname)?.[1];
    if (!id) return reply(404);
    if (!TOKEN.test(request.headers.get("Authorization") ?? "")) return reply(401);
    if (request.method !== "GET" && request.method !== "PUT") return reply(405, null, { Allow: "GET, PUT" });
    return env.VAULTS.get(env.VAULTS.idFromName(id)).fetch(request);
  },
};
