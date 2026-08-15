#!/usr/bin/env node
//
// Golden-corpus generator.
//
// NeDB's matching semantics are defined by its implementation, not by a
// specification, so the only trustworthy oracle is NeDB itself. This script
// runs a corpus of documents and queries through real NeDB 1.8.0 and records
// the answers; `tests/golden_corpus.rs` then requires the Rust matcher to
// reproduce them exactly.
//
// Usage:
//   npm install nedb@1.8.0
//   node tools/golden-corpus/generate.mjs > tests/fixtures/golden.json

import util from "node:util";

// NeDB 1.8.0 predates the removal of `util.isDate`/`isArray`/`isRegExp`, which
// Node dropped in v22/v24. Restoring them is enough to run the real matcher
// under a modern runtime, and none of them affect its semantics.
util.isDate ??= (value) => value instanceof Date;
util.isArray ??= Array.isArray;
util.isRegExp ??= (value) => value instanceof RegExp;

const { default: Datastore } = await import("nedb");

// ---------------------------------------------------------------------------
// Documents: deliberately weighted towards the cases where an intuitive
// implementation and NeDB disagree -- absent fields, nulls, arrays, mixed
// types, nested paths and arrays of subdocuments.
// ---------------------------------------------------------------------------

const documents = [
  { _id: "d01", n: 1, s: "alpha", b: true },
  { _id: "d02", n: 5, s: "beta", b: false },
  { _id: "d03", n: 10, s: "Gamma", b: true },
  { _id: "d04", n: 0, s: "", b: false },
  { _id: "d05", n: -3, s: "delta" },
  { _id: "d06", n: null, s: null },
  { _id: "d07", s: "no-n-field" },
  { _id: "d08", n: "5", s: 5 },
  { _id: "d09", arr: [1, 2, 3] },
  { _id: "d10", arr: [] },
  { _id: "d11", arr: ["a", "b"] },
  { _id: "d12", arr: [1, "a", null] },
  { _id: "d13", arr: null },
  { _id: "d14", nested: { a: { b: 1 } } },
  { _id: "d15", nested: { a: { b: "1" } } },
  { _id: "d16", nested: { a: {} } },
  { _id: "d17", items: [{ name: "x", v: 1 }, { name: "y", v: 9 }] },
  { _id: "d18", items: [{ name: "x", v: 100 }] },
  { _id: "d19", items: [] },
  { _id: "d20", obj: { name: "nedb" } },
  { _id: "d21", obj: { name: "nedb", extra: 1 } },
  { _id: "d22", tags: ["admin", "staff"] },
  { _id: "d23", tags: ["staff"] },
  { _id: "d24", n: 5, s: "beta", tags: ["admin"] },
  { _id: "d25", createdAt: "2024-01-01T00:00:00.000Z" },
  { _id: "d26", createdAt: "2024-06-21T10:30:00.000Z" },
  { _id: "d27", createdAt: "2025-12-31T23:59:59.999Z" },
  { _id: "d28", mixed: [[1], [2]] },
  { _id: "d29", n: 5.5 },
  { _id: "d30", deep: { list: [{ q: 1 }, { q: 2 }] } },
];

// ---------------------------------------------------------------------------
// Queries: every operator the port claims to support, plus the interactions
// between arrays, absent fields and logical combinators.
// ---------------------------------------------------------------------------

const queries = [
  {},

  // equality and type strictness
  { n: 5 },
  { n: "5" },
  { s: "alpha" },
  { b: true },
  { n: null },
  { s: null },
  { obj: { name: "nedb" } },
  { arr: [1, 2, 3] },
  { arr: [3, 2, 1] },

  // comparison
  { n: { $lt: 5 } },
  { n: { $lte: 5 } },
  { n: { $gt: 5 } },
  { n: { $gte: 5 } },
  { s: { $gt: "b" } },
  { s: { $lt: "b" } },
  { n: { $gt: 0, $lt: 10 } },
  { n: { $lt: true } },
  { n: { $gt: null } },
  { createdAt: { $lte: "2024-12-31T00:00:00.000Z" } },
  { createdAt: { $gte: "2024-06-01T00:00:00.000Z" } },

  // negation and absence
  { n: { $ne: 5 } },
  { n: { $ne: null } },
  { s: { $ne: "alpha" } },
  { n: { $exists: true } },
  { n: { $exists: false } },
  { arr: { $exists: true } },

  // membership
  { n: { $in: [1, 5, 10] } },
  { n: { $nin: [1, 5, 10] } },
  { arr: { $in: [1, "a"] } },
  { tags: { $in: ["admin"] } },
  { tags: { $nin: ["admin"] } },

  // arrays
  { arr: 1 },
  { arr: "a" },
  { arr: { $size: 3 } },
  { arr: { $size: 0 } },
  { arr: { $gt: 1 } },
  { mixed: [1] },
  { items: { $elemMatch: { v: { $gt: 5 } } } },
  { items: { $elemMatch: { name: "x" } } },
  { items: { $elemMatch: { v: { $gt: 1000 } } } },

  // dotted paths
  { "nested.a.b": 1 },
  { "nested.a.b": "1" },
  { "nested.a.b": { $exists: true } },
  { "items.name": "y" },
  { "items.0.name": "x" },
  { "items.1.name": "y" },
  { "deep.list.q": 2 },

  // regex
  { s: { $regex: "^a" } },
  { s: { $regex: "a" } },
  { s: { $regex: "^g" } },

  // logical
  { $or: [{ n: 1 }, { n: 10 }] },
  { $and: [{ n: 5 }, { s: "beta" }] },
  { $or: [{ n: { $gt: 5 } }, { s: "alpha" }] },
  { $not: { n: 5 } },
  { n: 5, s: "beta" },
  { $and: [{ tags: { $in: ["admin"] } }, { n: { $exists: true } }] },
  { $or: [{ "nested.a.b": 1 }, { arr: { $size: 3 } }] },
];

// Sorts exercised against the same corpus.
const sorts = [
  { n: 1 },
  { n: -1 },
  { s: 1 },
  { createdAt: -1 },
  { n: 1, s: -1 },
];

// NeDB's `$regex` throws unless it is handed a real `RegExp` object, so a
// string pattern -- the only thing JSON can carry -- produced a 500 from the
// original server on every `$regex` query. The corpus stores the JSON form
// that the Rust implementation accepts, and revives it into a `RegExp` here so
// NeDB can answer the equivalent question.
function reviveRegex(value) {
  if (Array.isArray(value)) {
    return value.map(reviveRegex);
  }
  if (value === null || typeof value !== "object") {
    return value;
  }
  if (typeof value.$regex === "string") {
    const { $regex, $options, ...rest } = value;
    const revived = { ...rest, $regex: new RegExp($regex, $options ?? "") };
    return revived;
  }
  return Object.fromEntries(
    Object.entries(value).map(([key, nested]) => [key, reviveRegex(nested)]),
  );
}

function load() {
  const db = new Datastore();
  return new Promise((resolve, reject) => {
    db.insert(documents, (err) => (err ? reject(err) : resolve(db)));
  });
}

function find(db, query) {
  return new Promise((resolve, reject) => {
    db.find(query, (err, docs) => (err ? reject(err) : resolve(docs)));
  });
}

function findSorted(db, sort) {
  return new Promise((resolve, reject) => {
    db.find({})
      .sort(sort)
      .exec((err, docs) => (err ? reject(err) : resolve(docs)));
  });
}

const db = await load();

const cases = [];
for (const query of queries) {
  const docs = await find(db, reviveRegex(query));
  cases.push({
    query,
    // Sorted so the comparison is order-insensitive; ordering is covered
    // separately by the sort cases.
    matched: docs.map((d) => d._id).sort(),
  });
}

const sortCases = [];
for (const sort of sorts) {
  const docs = await findSorted(db, sort);
  sortCases.push({ sort, order: docs.map((d) => d._id) });
}

process.stdout.write(
  JSON.stringify(
    {
      generator: "nedb@1.8.0",
      generatedAt: new Date().toISOString(),
      documents,
      cases,
      sortCases,
    },
    null,
    2,
  ) + "\n",
);
