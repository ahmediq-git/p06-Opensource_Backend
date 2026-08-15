# EZBase server — Rust / CouchDB

A port of `Code/server` (Bun + Hono + NeDB) to Rust (Axum + CouchDB).

The HTTP contract is reproduced deliberately: same paths, same request and
response bodies, same status codes, same socket.io protocol on port 3691. The
published `ezbase-ts` SDK and the existing admin UI work against this server
without modification.

## Running

Install CouchDB once; the server starts and stops it for you.

```sh
brew install couchdb        # macOS
# apt install couchdb       # Debian/Ubuntu
# or https://couchdb.apache.org/

cargo run --release
# admin UI at http://localhost:3690/api/index.html
```

No Docker, no `brew services`, no separate terminal. On boot the server:

1. checks whether something already answers on `COUCHDB_URL` — if so it uses
   that and spawns nothing;
2. otherwise writes a self-contained `./couchdb/etc/local.ini` (own data
   directory, loopback-only bind, `single_node = true` so the system databases
   are created automatically, generated admin credentials persisted to `.env`);
3. launches CouchDB as a child process with `COUCHDB_INI_FILES` pointing at
   that config, so a system-wide CouchDB install is never touched;
4. waits for `/_up`, then serves;
5. on Ctrl-C or `SIGTERM`, sends CouchDB `SIGTERM` and waits for it to flush
   before exiting.

Everything lives under `./couchdb` — delete that directory to start clean.

An externally managed database always wins: if `COUCHDB_URL` is reachable, or
points anywhere other than loopback, nothing is spawned. Set
`EZBASE_MANAGE_COUCHDB=0` to disable supervision entirely and manage CouchDB
yourself (Docker, `brew services`, a production cluster).

Importing an existing NeDB deployment:

```sh
cargo run --release -- migrate ../server/data ../server/files-metadata
```

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `COUCHDB_URL` | `http://127.0.0.1:5984` | CouchDB endpoint |
| `COUCHDB_USER` / `COUCHDB_PASSWORD` | generated into `.env` | CouchDB credentials |
| `EZBASE_MANAGE_COUCHDB` | on | Set to `0` to never spawn CouchDB |
| `EZBASE_COUCHDB_DIR` | `./couchdb` | Managed instance's data/config/logs |
| `COUCHDB_BIN` | auto-detected | Path to the CouchDB launcher |
| `PORT` | `3690` | HTTP port |
| `SOCKET_PORT` | `3691` | socket.io port (the SDK's default) |
| `USER_AUTH_KEY` | generated into `.env` | JWT signing key |
| `EZBASE_TOKEN_TTL_SECS` | `604800` | Token lifetime |
| `EZBASE_STATIC_DIR` | `dist` | Admin UI assets |
| `EZBASE_FILES_DIR` | `./files` | Uploaded file bytes |
| `EZBASE_MAX_UPLOAD_BYTES` | `67108864` | Upload ceiling |
| `EZBASE_DEFAULT_LIST_LIMIT` | unset | Optional ceiling on `/record/list` |
| `EZBASE_EXPOSE_REV` | unset | Return CouchDB `_rev` on records |
| `EZBASE_REALTIME_ALL_EVENTS` | unset | Emit update/delete events, not just creates |
| `EZBASE_STRICT_STRING_RANGE` | unset | Disable string-range pushdown (see below) |
| `EZBASE_OAUTH_SUCCESS_URL` | `http://localhost:5173` | OAuth success redirect |

## Where things went

| Original | Here |
|---|---|
| `database/database_handler.ts` | `store/` — `Store` trait, `store::couch` |
| NeDB query language | `query/` — AST, Mango translation, exact matcher, update operators |
| `utils/rules/constructRulesMemoryObject.ts` | `rules/` |
| `middleware/checkRequestPermissions.ts` | `state::AppState::authorize` + `middleware::require_admin` |
| `middleware/parseAuthHeader.ts` | `middleware::parse_auth_header` |
| `realtime/init.ts` (socket.io + sift) | `realtime/` — CouchDB `_changes` + socketioxide |
| `core/init.ts` scheduler | `jobs.rs` |
| `routers/*.ts` | `api/*.rs` |
| `utils/mails/mailer.ts` | `mailer.rs` |
| `utils/files_helper/*` | `files/` + `api/files.rs` |

### Storage layout

One CouchDB database per collection. User collections are `ez_<name>`; system
state lives in `ezsys_config`, `ezsys_admins`, `ezsys_rules`, `ezsys_indices`,
`ezsys_functions`, `ezsys_files` and `ezsys_unique`. `users`, `logs` and
`user_rules` stay ordinary collections because the record API addresses them.

## Deviations from the original

Everything below is a deliberate, known difference. Nothing else was changed on
purpose.

### Security fixes

| Issue | Original behaviour | Here |
|---|---|---|
| Credential disclosure | `GET /api/admin_ui/settings` returned SMTP password, Azure account key and connection string, OAuth client secret and admin password hashes to **any** caller | Admin-only, and redacted regardless |
| Privilege escalation | Any guest could `POST /api/auth/admin/create` or `DELETE /api/auth/admin/delete` — the middleware whitelisted `/api/auth/admin` for guests | Open only until the first admin exists; admin-only after |
| Unprotected routes | `/api/index/*`, `/api/functions/*`, `/api/schema`, `/api/record/sdk-update`, `/api/record/count` matched none of the middleware's URL substrings | Authorised like everything else |
| Path traversal (read) | `GET /api/files?file_name=../.env` served any readable file, including the one holding `USER_AUTH_KEY` | Stored names validated |
| Path traversal (write) | Registered functions interpolated `outName` / `toBackup` into filesystem paths from an unauthenticated body | Validated at registration and at execution |
| OAuth bypass | The Google `id_token` payload was base64-decoded **without verifying the signature** — a self-made token authenticated as any email | Verified against Google's JWKS |
| Unbounded tokens | JWTs had no expiry and carried the entire user record | `iat`/`exp` added; claims trimmed to id, email and `user_metadata` |
| User deletion | `POST /api/auth/user/delete` was unauthenticated | Self-service or admin |
| Blob storage | `GET /api/files/file_settings` returned Azure credentials; `POST /api/files/sas` minted write-capable SAS URLs for arbitrary blob names, unauthenticated | Not implemented — see below |
| System collections | Record CRUD could write to `config` | `config`, `rules` and `indices` are not writable through the record API |
| Last admin | Deleting the last admin locked everyone out | Refused |

Legacy tokens issued by the Bun server still verify, so cutover does not log
anyone out.

### Azure Blob Storage

Not implemented, as requested. `files::DisabledBlobStore` is the only backend:
it reports storage as disabled, returns a settings object whose credential
fields are empty strings, and refuses to mint SAS URLs. Route shapes are
unchanged, so the admin UI and SDK still function — they see blob storage as
switched off. No Azure credential ever reaches a response.

### Bugs fixed

- `DELETE /api/collections/force/:name` referenced an undefined variable and
  threw on every call.
- `embed=true` on `/api/record/read` iterated a single document as if it were
  an array, so it silently did nothing.
- `DELETE /api/functions/delete_function` called `c.json(...)` inside a NeDB
  callback after the handler had returned, so the request never got a response.
- Request logs recorded `sizeof(c.req)` as the request size and
  `Math.floor(Math.random() * 101)` as the response size.
- File metadata typed every upload from its URL rather than its filename.

### Behaviour preserved even though it looks wrong

These are part of the contract and are reproduced exactly:

- `GET /api/schema/get_schema` reports every field as `<field> : string`,
  because the original computed `typeof key` (the type of the field *name*)
  rather than `typeof value`. One line in `api::misc::field_signature` changes
  this if wanted.
- The SDK sends `queryOptions` to `/api/record/delete` as a bare boolean, which
  NeDB read as an options object with `undefined.multi` — so `deleteRecord(...,
  true)` never deleted more than one document. Only `{ "multi": true }` enables
  a multi-delete.
- `/api/record/sdk-update` echoes the request's `new_record`, not the stored
  document.
- `POST /api/auth/admin/create` returns a token even when the admin already
  exists.
- Several routes answer HTTP 200 with a non-null `error` field.
- `queryOptions.limit: 0` means unlimited.

### Semantic changes forced by CouchDB

- **No update operators.** `$set`/`$push`/`$pull` are applied read-modify-write
  with bounded retry on 409. Commutative modifiers survive concurrency (there
  is a test); `$set` is last-writer-wins.
- **No unique indexes.** Declared unique fields are enforced with reservation
  documents in `ezsys_unique`, keyed by collection/field/value. Sparse, like
  NeDB's.
- **Tombstones.** Deletes leave revisions behind; the log culler compacts after
  each run. Rolling `logs` into one database per day and dropping whole
  databases would be better at high volume, but `logs` is addressable through
  the record API so it stays a single collection.
- **`$where` is rejected** rather than silently ignored — it needs a JS engine,
  and nothing uses it.
- **String regexes now work.** NeDB's `$regex` threw unless handed a real
  `RegExp`, which JSON cannot carry, so `$regex` was unusable through the HTTP
  API. Strings are accepted here. Note that Rust's `regex` crate has no
  lookaround or backreferences; an unsupported pattern logs and matches nothing.

### The one unresolved divergence

Mango selectors are generated as **sound over-approximations**: CouchDB prunes,
then the exact NeDB matcher re-filters, so a wrong document is never returned.
The single case where a document could be *missed* is a string range query
(`$gt`/`$lt` on a string), because CouchDB orders strings by ICU collation
("a" < "B") while JavaScript orders by code unit ("B" < "a").

It is pushed down anyway because the overwhelmingly common case is ISO-8601
timestamps, where the two orders agree. Set `EZBASE_STRICT_STRING_RANGE=1` to
disable the pushdown and scan instead — correct, slower.

## Verification

```sh
cargo test                       # 156 tests, no database required
```

**Golden corpus.** `tests/fixtures/golden.json` is generated by running 30
documents and 58 queries through **real NeDB 1.8.0**
(`tools/golden-corpus/generate.mjs`), and `tests/golden_corpus.rs` requires the
Rust matcher to reproduce every answer. This is what covers the tail of NeDB's
behaviour — absent fields, nulls, array element matching, dotted paths crossing
arrays, cross-type comparisons — rather than just the obvious cases.

Regenerate with:

```sh
npm install nedb@1.8.0
node tools/golden-corpus/generate.mjs > tests/fixtures/golden.json
```

**Integration tests.** `tests/couchdb_integration.rs` covers what cannot be
checked without a server: Mango agreement with the exact matcher, concurrent
`$push` under 409 retry, unique-index reservations, and the changes feed
reporting creates, updates and deletes. All 10 pass against CouchDB 3.5.2.

They **skip silently unless `COUCHDB_URL` is set** — a green `cargo test` on a
machine with no database does not mean they ran.

```sh
# with the server running (it owns CouchDB), using the generated credentials
export $(grep COUCHDB_PASSWORD .env)
COUCHDB_URL=http://127.0.0.1:5984 COUCHDB_USER=ezbase \
  cargo test --test couchdb_integration -- --test-threads=1
```

Running these found a real bug that the unit tests could not: `count` with a
filter pushed a `fields: ["_id"]` projection to CouchDB and then post-filtered
the *projected* documents, which no longer carried the fields the query asked
about, so every filtered count returned 0. A projection is now only pushed down
when the selector is exact.

**Differential harness.** `tools/differential/compare.mjs` drives an identical
request sequence at both servers and diffs the responses, normalising ids,
timestamps and tokens. This is the check that matters most for "faithful", and
it has not been run — it needs both servers up.

```sh
# terminal 1
cd ../server && bun install && bun run dev        # port 3690
# terminal 2
PORT=3790 cargo run                               # port 3790
node tools/differential/compare.mjs \
  --reference http://localhost:3690 --candidate http://localhost:3790
```

## Known gaps

- **The differential harness has not been run.** It needs the Bun server, and
  Bun is not installed on the machine this was written on (`brew install bun`,
  then `cd ../server && bun install && bun run dev`). Until it runs, "the two
  servers are indistinguishable to a client" is an argued claim, not a measured
  one — the golden corpus proves the query semantics and the integration tests
  prove the storage layer, but neither compares HTTP responses side by side.
- Bookmark pagination exists in `FindOptions` but is not yet exposed through
  `/api/record/list`; `offset` still maps to Mango `skip`, which is O(n).
- The `stress` collection is created on demand rather than declared in config.
- The managed CouchDB uses the Erlang node name from the installation's
  `vm.args`, so two managed instances on one machine would collide. Set
  `EZBASE_COUCHDB_DIR` and `COUCHDB_URL` per instance and expect to supply a
  `COUCHDB_ARGS_FILE` if you need that.
