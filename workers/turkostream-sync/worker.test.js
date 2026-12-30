import assert from "node:assert/strict";
import test from "node:test";
import { memoryVaults } from "./local.js";
import worker from "./src/index.js";

const ID = "a1".repeat(32);
const TOKEN = "b2".repeat(32);
const envelope = (rev, text = "x") => JSON.stringify({ version: 1, rev, nonce_b64: "bg==", ciphertext_b64: text });

function client(env = { VAULTS: memoryVaults() }, token = TOKEN) {
  const ask = (method, headers, body, path = `/v1/vault/${ID}`) =>
    worker.fetch(new Request(`https://h.example${path}`, { method, body, headers: { Authorization: `Bearer ${token}`, ...headers } }), env);
  return {
    env,
    ask,
    rows: (query) => env.VAULTS.all.get(ID).db.prepare(query).all(),
    get: (rev) => ask("GET", rev === undefined ? {} : { "If-None-Match": `"${rev}"` }),
    put: (over, body) => ask("PUT", { "If-Match": `"${over}"` }, body ?? envelope(over + 1)),
  };
}

test("a vault is made, read and written over", async () => {
  const c = client();
  assert.equal((await c.get()).status, 404);
  assert.equal((await c.put(0)).status, 204);
  const r = await c.get();
  assert.equal(r.status, 200);
  assert.equal(r.headers.get("ETag"), '"1"');
  assert.equal(await r.text(), envelope(1));
  assert.equal((await c.get(1)).status, 304);
  assert.equal((await c.put(1)).status, 204);
  assert.equal((await c.get(1)).status, 200);
});

test("an old revision is refused", async () => {
  const c = client();
  const early = await c.put(3);
  assert.equal(early.status, 409);
  assert.equal(early.headers.get("ETag"), '"0"');
  await c.put(0);
  await c.put(1);
  const old = await c.put(0);
  assert.equal(old.status, 409);
  assert.equal(old.headers.get("ETag"), '"2"');
  // A body that is refused is read all the same, or the answer gets lost.
  const big = new Request(`https://h.example/v1/vault/${ID}`, { method: "PUT", body: envelope(1, "x".repeat(1024 * 1024)), headers: { Authorization: `Bearer ${TOKEN}`, "If-Match": '"0"' } });
  assert.equal((await worker.fetch(big, c.env)).status, 409);
  assert.ok(big.bodyUsed);
  assert.equal((await c.put(1)).status, 409);
  assert.equal((await c.put(2, envelope(7))).status, 400);
  assert.equal((await c.ask("PUT", {}, envelope(3))).status, 428);
});

test("of two devices at once one wins", async () => {
  const c = client();
  const first = await Promise.all([c.put(0), c.put(0)]);
  assert.deepEqual(first.map((r) => r.status).sort(), [204, 409]);
  assert.equal(first.find((r) => r.status === 409).headers.get("ETag"), '"1"');
  const next = await Promise.all([c.put(1), c.put(1), c.put(1)]);
  assert.deepEqual(next.map((r) => r.status).sort(), [204, 409, 409]);
  for (const r of next) assert.equal(r.headers.get("ETag"), '"2"');
});

test("another token opens nothing, and the token is not kept", async () => {
  const c = client();
  await c.put(0);
  const other = client(c.env, "c3".repeat(32));
  assert.equal((await other.get()).status, 401);
  assert.equal((await other.put(1)).status, 401);
  assert.equal((await client(c.env, "kisa").get()).status, 401);
  const [{ rev, auth }] = c.rows("SELECT * FROM meta");
  assert.equal(rev, 1);
  assert.match(auth, /^[0-9a-f]{64}$/);
  assert.notEqual(auth, TOKEN);
  assert.equal(await (await c.get()).text(), envelope(1));
});

test("an envelope of several chunks comes back whole", async () => {
  const c = client();
  const room = 2 * 1024 * 1024 - envelope(1, "").length;
  // Letters of two bytes, so that chunks end inside one.
  const full = envelope(1, "xğ".repeat(room).slice(0, Math.floor((room * 2) / 3)));
  const pad = 2 * 1024 * 1024 - Buffer.byteLength(full);
  const body = full.replace('"xğ', `"${"y".repeat(pad)}xğ`);
  assert.equal(Buffer.byteLength(body), 2 * 1024 * 1024);
  assert.equal((await c.put(0, body)).status, 204);
  assert.deepEqual(c.rows("SELECT n, length(body) AS size FROM vault_chunks").map((r) => [r.n, r.size]), [0, 1, 2, 3].map((n) => [n, 512 * 1024]));
  assert.ok((await (await c.get()).text()) === body);
  // A shorter one leaves nothing of it behind.
  assert.equal((await c.put(1)).status, 204);
  assert.equal(await (await c.get()).text(), envelope(2));
  assert.equal(c.rows("SELECT n FROM vault_chunks").length, 1);
});

test("a write that fails half way changes nothing", async () => {
  const c = client();
  await c.put(0);
  const { object } = c.env.VAULTS.all.get(ID);
  const exec = object.sql.exec;
  object.sql.exec = (query, ...values) => {
    if (query.startsWith("INSERT INTO vault_chunks") && values[0] === 1) throw new Error("full");
    return exec(query, ...values);
  };
  await assert.rejects(c.put(1, envelope(2, "x".repeat(600 * 1024))));
  object.sql.exec = exec;
  const r = await c.get();
  assert.equal(r.headers.get("ETag"), '"1"');
  assert.equal(await r.text(), envelope(1));
});

test("the limit holds without Content-Length", async () => {
  const c = client();
  let left = 40;
  const body = new ReadableStream({ pull: (to) => (left-- ? to.enqueue(new Uint8Array(64 * 1024)) : to.close()) });
  const headers = { Authorization: `Bearer ${TOKEN}`, "If-Match": '"0"' };
  const r = await worker.fetch(new Request(`https://h.example/v1/vault/${ID}`, { method: "PUT", body, headers, duplex: "half" }), c.env);
  assert.equal(r.status, 413);
});

test("size, shape, path and method", async () => {
  const c = client();
  assert.equal((await c.put(0, envelope(1, "x".repeat(2 * 1024 * 1024)))).status, 413);
  for (const bad of ["", "[]", "null", '{"rev":1}', JSON.stringify({ ...JSON.parse(envelope(1)), not: "x" })]) assert.equal((await c.put(0, bad)).status, 400, bad);
  assert.equal((await c.ask("GET", {}, undefined, "/")).status, 404);
  assert.equal((await c.ask("GET", {}, undefined, "/v1/vault/../x")).status, 404);
  assert.equal((await c.ask("DELETE")).status, 405);
  assert.equal((await c.get()).status, 404);
  assert.equal(c.rows("SELECT name FROM sqlite_master").length, 0, "nothing is kept of a vault that was never written");
});
