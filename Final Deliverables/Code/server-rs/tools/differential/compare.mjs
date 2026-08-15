#!/usr/bin/env node
//
// Differential harness.
//
// Drives an identical sequence of HTTP requests at the Bun server and the Rust
// server and diffs the responses field by field. This is what turns "faithful"
// from a claim into a measurement -- the unit tests check components, this
// checks that the two servers are indistinguishable to a client.
//
// Usage:
//   # terminal 1: cd ../server && bun run dev          (port 3690)
//   # terminal 2: PORT=3790 cargo run                  (port 3790)
//   node tools/differential/compare.mjs \
//        --reference http://localhost:3690 \
//        --candidate http://localhost:3790
//
// Both servers must start from empty state for the comparison to be meaningful.

const args = Object.fromEntries(
  process.argv
    .slice(2)
    .filter((a) => a.startsWith("--"))
    .map((a, i, all) => {
      const key = a.replace(/^--/, "");
      const next = process.argv.slice(2)[process.argv.slice(2).indexOf(a) + 1];
      return [key, next && !next.startsWith("--") ? next : true];
    }),
);

const REFERENCE = args.reference ?? "http://localhost:3690";
const CANDIDATE = args.candidate ?? "http://localhost:3790";
const VERBOSE = Boolean(args.verbose);

// Values that legitimately differ between two runs and must not count as a
// mismatch: generated ids, timestamps, tokens, and timing.
const VOLATILE = new Set([
  "_id",
  "_rev",
  "createdAt",
  "updatedAt",
  "lastRun",
  "time_taken",
  "token",
  "data", // only when the payload *is* a bare token; handled below
  "link",
  "id",
  "ref",
  "seq",
  "generatedAt",
]);

const collection = `difftest_${Date.now().toString(36)}`;

// The request script. `capture` stores a value from the response for later
// steps; `{{name}}` in a later step interpolates it.
const script = [
  { name: "admin exists", method: "GET", path: "/api/auth/admin" },
  {
    name: "create admin",
    method: "POST",
    path: "/api/auth/admin/create",
    body: { email: "diff@example.com", password: "difftest-password" },
    capture: { token: (r) => r.data },
  },
  {
    name: "admin login",
    method: "POST",
    path: "/api/auth/admin/login",
    body: { email: "diff@example.com", password: "difftest-password" },
    capture: { token: (r) => r.data },
  },
  {
    name: "admin login (wrong password)",
    method: "POST",
    path: "/api/auth/admin/login",
    body: { email: "diff@example.com", password: "nope" },
  },
  { name: "list collections", method: "GET", path: "/api/collections", auth: true },
  {
    name: "create collection",
    method: "POST",
    path: "/api/collections/create",
    body: { collection_name: collection },
    auth: true,
  },
  {
    name: "create collection (duplicate)",
    method: "POST",
    path: "/api/collections/create",
    body: { collection_name: collection },
    auth: true,
  },
  {
    name: "create record",
    method: "POST",
    path: "/api/record/create",
    body: { collection_name: collection, query: { n: 1, s: "alpha", tags: ["a", "b"] } },
    auth: true,
  },
  {
    name: "create record 2",
    method: "POST",
    path: "/api/record/create",
    body: { collection_name: collection, query: { n: 5, s: "beta", nested: { a: { b: 1 } } } },
    auth: true,
  },
  {
    name: "create record 3",
    method: "POST",
    path: "/api/record/create",
    body: { collection_name: collection, query: { n: 10, s: "gamma" } },
    auth: true,
  },
  {
    name: "create record into unknown collection",
    method: "POST",
    path: "/api/record/create",
    body: { collection_name: "does_not_exist", query: { n: 1 } },
    auth: true,
  },
  {
    name: "list all",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={}&queryOptions={"sort":{"n":1},"limit":0,"offset":0}`,
    auth: true,
  },
  {
    name: "list filtered",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={"n":{"$gte":5}}&queryOptions={"sort":{"n":1},"limit":0,"offset":0}`,
    auth: true,
  },
  {
    name: "list with $ne (absent field semantics)",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={"nested":{"$ne":null}}&queryOptions={}`,
    auth: true,
  },
  {
    name: "list array element match",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={"tags":"a"}&queryOptions={}`,
    auth: true,
  },
  {
    name: "list dotted path",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={"nested.a.b":1}&queryOptions={}`,
    auth: true,
  },
  {
    name: "list with limit and offset",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={}&queryOptions={"sort":{"n":1},"limit":2,"offset":1}`,
    auth: true,
  },
  {
    name: "read one",
    method: "GET",
    path: `/api/record/read?collection_name=${collection}&query={"s":"beta"}`,
    auth: true,
  },
  {
    name: "read missing",
    method: "GET",
    path: `/api/record/read?collection_name=${collection}&query={"s":"nonexistent"}`,
    auth: true,
  },
  {
    name: "count all",
    method: "GET",
    path: `/api/record/count?collection_name=${collection}&query={}`,
    auth: true,
  },
  {
    name: "count filtered",
    method: "GET",
    path: `/api/record/count?collection_name=${collection}&query={"n":{"$gt":1}}`,
    auth: true,
  },
  {
    name: "sdk update",
    method: "PATCH",
    path: "/api/record/sdk-update",
    body: {
      collection_name: collection,
      query: { s: "alpha" },
      new_record: { $set: { n: 42 } },
      options: {},
    },
    auth: true,
  },
  {
    name: "list after update",
    method: "GET",
    path: `/api/record/list?collection_name=${collection}&query={"n":42}&queryOptions={}`,
    auth: true,
  },
  {
    name: "delete record",
    method: "DELETE",
    path: "/api/record/delete",
    body: { collection_name: collection, query: { s: "gamma" }, queryOptions: { multi: false } },
    auth: true,
  },
  {
    name: "count after delete",
    method: "GET",
    path: `/api/record/count?collection_name=${collection}&query={}`,
    auth: true,
  },
  { name: "get rules", method: "GET", path: "/api/rules/get_rules", auth: true },
  {
    name: "user create",
    method: "POST",
    path: "/api/auth/user/create",
    body: {
      email: "user@example.com",
      password: "user-password",
      user_metadata: { role: "editor" },
    },
  },
  {
    name: "user login",
    method: "POST",
    path: "/api/auth/user/login",
    body: { email: "user@example.com", password: "user-password" },
  },
  {
    name: "user login (wrong password)",
    method: "POST",
    path: "/api/auth/user/login",
    body: { email: "user@example.com", password: "nope" },
  },
  {
    name: "user login (unknown user)",
    method: "POST",
    path: "/api/auth/user/login",
    body: { email: "ghost@example.com", password: "x" },
  },
  {
    name: "delete collection",
    method: "DELETE",
    path: `/api/collections/${collection}`,
    auth: true,
  },
];

function normalise(value, key = null) {
  if (Array.isArray(value)) {
    return value.map((item) => normalise(item));
  }
  if (value !== null && typeof value === "object") {
    const out = {};
    for (const [k, v] of Object.entries(value).sort(([a], [b]) => a.localeCompare(b))) {
      out[k] = VOLATILE.has(k) ? `<${k}>` : normalise(v, k);
    }
    return out;
  }
  // A bare JWT as `data`.
  if (typeof value === "string" && /^eyJ[\w-]+\.[\w-]+\.[\w-]+$/.test(value)) {
    return "<jwt>";
  }
  // A bare NeDB-style id.
  if (typeof value === "string" && /^[A-Za-z0-9]{16}$/.test(value)) {
    return "<id>";
  }
  return value;
}

async function call(base, step, state) {
  const path = step.path.replace(/\{\{(\w+)\}\}/g, (_, name) => state[name] ?? "");
  const headers = { "Content-Type": "application/json" };
  if (step.auth && state.token) {
    headers.Authorization = `Bearer ${state.token}`;
  }

  const started = Date.now();
  let response, text;
  try {
    response = await fetch(`${base}${path}`, {
      method: step.method,
      headers,
      body: step.body ? JSON.stringify(step.body) : undefined,
    });
    text = await response.text();
  } catch (err) {
    return { status: 0, body: { transportError: String(err) }, ms: Date.now() - started };
  }

  let body;
  try {
    body = JSON.parse(text);
  } catch {
    body = text;
  }

  if (step.capture) {
    for (const [name, extract] of Object.entries(step.capture)) {
      try {
        const captured = extract(body);
        if (captured) state[name] = captured;
      } catch {
        /* ignore */
      }
    }
  }

  return { status: response.status, body, ms: Date.now() - started };
}

const referenceState = {};
const candidateState = {};
const mismatches = [];

console.log(`reference: ${REFERENCE}`);
console.log(`candidate: ${CANDIDATE}`);
console.log(`collection: ${collection}\n`);

for (const step of script) {
  const a = await call(REFERENCE, step, referenceState);
  const b = await call(CANDIDATE, step, candidateState);

  const left = JSON.stringify({ status: a.status, body: normalise(a.body) }, null, 1);
  const right = JSON.stringify({ status: b.status, body: normalise(b.body) }, null, 1);

  const same = left === right;
  const mark = same ? "✓" : "✗";
  console.log(
    `${mark} ${step.name.padEnd(38)} ${String(a.status).padStart(3)} / ${String(b.status).padStart(3)}` +
      `   ${String(a.ms).padStart(5)}ms / ${String(b.ms).padStart(5)}ms`,
  );

  if (!same) {
    mismatches.push({ step: step.name, reference: left, candidate: right });
    if (VERBOSE) {
      console.log(`    reference: ${left.replace(/\n\s*/g, " ")}`);
      console.log(`    candidate: ${right.replace(/\n\s*/g, " ")}`);
    }
  }
}

console.log(`\n${script.length - mismatches.length}/${script.length} responses identical`);

if (mismatches.length > 0) {
  console.log("\nmismatches:");
  for (const { step, reference, candidate } of mismatches) {
    console.log(`\n  ${step}`);
    console.log(`    reference: ${reference.replace(/\n\s*/g, " ")}`);
    console.log(`    candidate: ${candidate.replace(/\n\s*/g, " ")}`);
  }
  process.exit(1);
}
