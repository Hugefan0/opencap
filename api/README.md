# OpenTag API contract

`openapi.json` is the committed OpenAPI 3.1 contract of the admin + configuration API
(ADR-0002: both engines served it; ADR-0010: the UI uses only `/api/v1`). It is **frozen**: a file edited by hand
together with the routes (it was generated from the Python FastAPI app until the Python engine was removed, D-157).
The Rust test `engine/crates/opentag-api/tests/api/openapi_drift.rs` fails when a route the engine serves is not in it, and
when an operation it describes is not served.

The running server does not serve this document.

## Compatibility rules (v1)

- **Additive only inside `/api/v1`.** New routes, new optional query parameters, new response fields and new
  enum values are allowed; the minor version in `info.version` grows. Clients must ignore unknown fields.
- **Never, inside v1:** removing or renaming a route, a field or a parameter; making an optional field
  required; changing a type, a status code or the meaning of a field; tightening validation of a request.
  These need `/api/v2` and one release with both. One change has broken this rule: 3.0.0 replaced the API tokens by user
  accounts (RFC 0005). It was the owner's decision; there was no release with both.
- **Legacy paths** (`/channels`, `/devices/{id}`, `/devices/{id}/values`, `POST /devices/{id}/read-once`,
  `POST /reload`) are aliases of the `/api/v1` runtime routes, marked `deprecated`; they stay for at least
  one release after the first tagged release and are then removed in the first non-additive change.
- **Open routes** (nobody has to sign in): `/health`, `/health/ready`, `/health/live`, `/metrics`, `/api/v1/auth-info`,
  `/api/v1/about`, `POST /api/v1/login`, and `/api/v1/setup` on the computer of the engine while there is no account.
- **Signing in** (since 3.0.0, RFC 0005): `POST /api/v1/login` with `{name, password}` answers with a `session`, which goes with
  each request as the header `X-OpenTag-Session`. It ends when somebody signs out (`POST /api/v1/logout`), after 12 hours without a
  request, after 30 days, when the engine starts again, and when the password, the role or the state of the account changes. A script
  can send HTTP Basic with each request instead (`curl -u name:password`). `Bearer` gets a 401 with the reason `tokens_are_gone`.
  After 5 wrong passwords for one name from one address the answer is 429 with `Retry-After`. While there is no account, requests to
  a loopback host name may read when the API listens on this computer only; on the network nothing but the open routes is answered.
- **Accounts** (since 3.0.0, RFC 0005): `/api/v1/users` for an admin, `PUT /api/v1/account/password` for everybody who is signed in.
  There is no `If-Match`: the last change wins. An account whose password somebody else has chosen can do nothing but choose its own,
  see who it is (`whoami`) and sign out. With `api.manage_users: command_line` in `node.yaml` the API changes no account but the
  caller's own password.
- **WebSocket:** `GET /api/v1/ws` is the live-values feed (protocol `opentag.v1`, D-067). OpenAPI cannot describe
  WebSocket messages, so the operation documents the upgrade (101 and the refusals) and its `x-websocket` block
  points to the message schemas (`Ws*` in `components.schemas`). A browser offers its session as the subprotocol
  `opentag.session.<session>`. The feed ends within 2 s with its session or its account, with the close code 4401. The same additive rules apply to the messages:
  new message types and fields may appear, clients ignore what they do not know.
- **Errors** always have the body `{"detail": ...}` (`Error`): a string, or for 422 a list of
  `{loc, msg, type}`. Status codes: 401 (nobody is signed in), 403 (role), 404, 409 (conflict), 412 (stale
  `If-Match`), 422 (invalid change, nothing written), 428 (`If-Match` missing), 413, 408 (the body did not arrive within 60 s),
  429 (try later), 503 (no config directory or read-only config, or `users.json` cannot be read), 400 (`reload failed, old
  config kept`). The refusals of the accounts and of the PLC writes have a `reason` beside it, for programs.
- **Device ids** are `<channel>/<device>` and contain `/` (and often spaces): in a path, send them as is
  (`{device_id}` accepts slashes); URL-encode spaces.
- **Request bodies** of configuration writes are described in the contract (since 1.2.0, #89): each `POST`/`PUT`/`PATCH`
  has a `requestBody` pointing to a `Config*` component. Those are the definitions `GET /api/v1/project/schema` serves
  (the config models), plus per-route variants: on create, what the URL determines (`id`, `channel`) is not required;
  a `PATCH` is a JSON merge patch (RFC 7386) with no `required`, where `null` removes a key. The server validates with
  the config loader's rules, not with these schemas, so a 422 keeps its resource-relative `loc`s (D-064). It also
  accepts what pydantic coerces (e.g. `"502"` for an integer); clients should send the documented types.
- The Rust engine must pass the same contract; the dual-engine acceptance suite (#42) will run
  `tests/unit/test_openapi_contract.py`-style checks against both.
- **Driver catalogue and collections** (since 1.4.0, #129): `GET /api/v1/drivers` and `/api/v1/drivers/{name}` describe
  each implemented driver (JSON Schema of `params`, dtypes, address examples); a device write whose `params` break that
  schema is a 422 with `loc` under `params` (D-081). The list routes `/channels`, `/devices` and `/devices/{id}/tags`
  take `q`, `sort`, `order`, `limit` and `offset`, and answer with `total`, `limit` (null when not given) and `offset`
  next to the list.
- **Output streams** (since 1.7.0, RFC 0006, D-215): `GET /api/v1/streams` (list with `revision`, `supported`),
  `POST /api/v1/streams`, `GET`/`PUT`/`DELETE /api/v1/streams/{id}` and `GET /api/v1/connections` (the node's connections: name,
  type, `address` and the streams that use each; no user name, no secret). Reads: any role; writes: admin, `If-Match` required, a 422 `loc`
  is `["streams", id, ...field path]`. These are the routes that change the streams of a project; `whoami.streams_writable` says whether the caller may use them. A stream is the
  `StreamSpec` of `schema/project.schema.json`.
- **Connections of the streams** (since 3.0.0, D-746, D-747). Reads: any role; the rest: admin. `POST /api/v1/connections`, `GET`/`PUT`/`DELETE
  /api/v1/connections/{name}` and `POST /api/v1/connections/_test`. They write `node.yaml`, so a standby takes them. `If-Match` as everywhere;
  a 422 `loc` is `["body", field]`. The body is flat: `name`, `type`, the settings, and the secrets `user`, `password` or `token` as they are.
  A secret that is left out (or `""`) is kept, `null` takes it away; an answer has only `set` and `kept_by` (`ui`, `environment` or null) for each.
  A kept secret does not go to another server: 422 "type the password again". `DELETE` is 409 while a stream uses the connection.
  `_test` is 200 with `ok`, `message` and `elapsed_ms` whether it works or not, and 409 when two tests are running.
  `GET /api/v1/connections` has `file_dirs` now, the folders a file connection may write to.
- **Stream preview** (since 1.8.0, RFC 0006, D-217): `POST /api/v1/streams/_preview` (admin) takes a draft `stream` and an optional `frame`
  and returns what the stream would send now: the selected tag paths, the frame (live values, or synthetic, or the one you
  supplied), the shaped messages and the errors by stage with line and column. A faulty draft is a 200 with `ok: false`; nothing
  is stored, sent or audited. The id `_preview` cannot clash with a stream id (ids never start with `_`).
- **Project migration** (removed): the v1 layout is no longer read, so `POST /api/v1/project/migrate` is gone; a project is always one `project.json` plus `node.yaml`.
- **Derived tags** (since 1.11.0, D-261): `GET|POST /api/v1/derived` and `GET|PUT|PATCH|DELETE /api/v1/derived/{id}` edit the
  `derived` list of the project (docs/spec/derived-tags.md) under the rules of the streams routes: admin for writes,
  `If-Match` (428, 412), one audited atomic write of `project.json`, 422 with a `loc` `["derived", id, ...field]` for an input
  that is not a tag, a virtual device that is a device of the project, a cycle or a depth above 8, 409 when a tag you delete is an input of another. `PATCH` is an RFC 7386 merge patch of the stored tag. The change takes
  effect at the next reload.
- **Browse and tag generation** (since 1.10.0, D-240): `GET|POST /api/v1/devices/{id}/browse` (admin) lists the address
  space of a device (`ab_logix`: the controller's tag list; `opcua_client`: the server's nodes) below `parent`, `depth`
  levels, as `nodes` with `id`, `parent`, `kind` (`folder`/`tag`), `address`, `dtype`, `has_children` and `present` (a tag of
  the device already reads it). `POST /api/v1/devices/browse` does the same for a device config that is not saved. A driver
  without a browse service answers 409 with the reason. `POST /api/v1/devices/{id}/tags:generate` adds many tags in one
  audited change from a `template` (name counter, address ranges, `step: auto`) or from browsed `tags`; `dry_run` is
  **true** unless set false, lists every tag as `new`, `replace`, `duplicate` or `invalid` and returns the `revision` for
  `If-Match`. Browsing reads and lists only (ADR-0008); nothing is written to a PLC.
- **Search for devices** (since 3.1.0, D-755): `POST /api/v1/channels/{channel}/discover` with `{driver, range, timeout_ms?}`
  asks each address of a range who is there and answers 202 at once; `GET` tells how far the search is and who has answered,
  `DELETE` ends it. All three are for an admin, also the read: it lists what is in the network of the plant. The engine runs
  one search at a time and keeps the last one: `state` is `idle`, `running`, `done`, `cancelled` or `failed`. 409 for a
  driver whose `supports_discovery` is false (a field of the driver catalogue since 3.1.0), while a search is running, and on
  a node that is not the active one of its pair; 503 when the start cannot be recorded in the audit log. Nothing is added by
  it: a device is created with `POST /api/v1/channels/{channel}/devices`, from the `name`, `driver`, `host`, `port` and
  `params` of the answer. There is no `If-Match`, since the project does not change.
- **Settings, history and roles** (since 3.2.0, D-760 to D-763): `/api/v1/node/settings`, `/api/v1/config/versions`, `/api/v1/roles` and `POST /api/v1/writes/on`.
  Every operation says in `x-permission` which permissions of the role of the caller open it (any one of the list); without it anybody who is signed in
  may, or everybody. "Admin" in this file means the built-in role that has all of them.
- **Access by station** (since 3.3.0, D-764): a user has `stations` in the place of `role`, and `/whoami` answers with `stations` and `permissions_at`. `x-station` says what an
  operation takes at one station; without it such an account gets 403. Another station answers 404 and is left out of the lists.
- **Jobs** (D-784): a `POST` with `Prefer: respond-async` answers 202 with `Location: /api/v1/jobs/{id}`; today the browse of a device.
  `/api/v1/plugins/{kind}/{name}` is reserved: no kind yet, no route.
- **Device settings** (D-243): channel and device writes answer 422, one `detail` entry per field, for a port, rate,
  timeout, retry or demotion value no device can run with, for `params` the driver refuses, and for a new device named like
  a REST path; tag writes refuse a negative `scan_ms`. Only what the write sets or changes is judged.
