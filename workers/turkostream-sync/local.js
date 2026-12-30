// The Worker in plain Node with its vaults in memory: for tests and for trying
// two devices on one computer. Nothing is kept when it stops.
import { createServer } from "node:http";
import { DatabaseSync } from "node:sqlite";
import { pathToFileURL } from "node:url";
import worker, { VaultObject } from "./src/index.js";

const ROW_BYTES = 2_000_000;

// What the Worker uses of a Durable Object's storage, with its limit per row.
function storage(db) {
  return {
    sql: {
      exec(query, ...values) {
        for (const v of values) if ((v.byteLength ?? 0) > ROW_BYTES) throw new Error("string or blob too big: SQLITE_TOOBIG");
        const rows = db.prepare(query).all(...values.map((v) => (v instanceof ArrayBuffer ? new Uint8Array(v) : v)));
        for (const row of rows) for (const k in row) if (row[k] instanceof Uint8Array) row[k] = Uint8Array.from(row[k]).buffer;
        return { toArray: () => rows };
      },
    },
    transactionSync(run) {
      db.exec("BEGIN");
      try {
        const out = run();
        db.exec("COMMIT");
        return out;
      } catch (e) {
        db.exec("ROLLBACK");
        throw e;
      }
    },
  };
}

// Stands in for the Durable Object binding: one object and one database per name.
export function memoryVaults() {
  const all = new Map();
  return {
    all,
    idFromName: (name) => name,
    get(name) {
      if (!all.has(name)) {
        const db = new DatabaseSync(":memory:");
        all.set(name, { db, object: new VaultObject({ storage: storage(db) }) });
      }
      return all.get(name).object;
    },
  };
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const env = { VAULTS: memoryVaults() };
  const port = Number(process.argv[2] ?? 8787);
  createServer(async (req, res) => {
    const parts = [];
    for await (const p of req) parts.push(p);
    const body = req.method === "GET" ? undefined : Buffer.concat(parts);
    const out = await worker.fetch(new Request(`http://127.0.0.1${req.url}`, { method: req.method, headers: req.headers, body }), env);
    console.log(req.method, out.status, parts.reduce((n, p) => n + p.length, 0));
    res.writeHead(out.status, Object.fromEntries(out.headers));
    res.end(Buffer.from(await out.arrayBuffer()));
  }).listen(port, "127.0.0.1", () => console.log(`http://127.0.0.1:${port}`));
}
