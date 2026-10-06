# Implemented Valkey contract

cvlk implements cmmr::Store unchanged, including bounds, exclusive deadlines,
CAS, generation fences and expiring continuations. It also implements the existing
cthl::Store through ThrottleStore. No domain admission, profile schema, crypto,
Tor/Veilid records or persistent SQL state belongs here.

`Valkey::open(Arc<Network>, Scope, Limits, Clock)` checks the supplied primary.
Checking → Ready. An uncertain CAS or generation deletion fences the handle as
Unavailable; cancellation or a lost reply from get/page/maintain/throttle leaves
it Ready. A quota attempt can still consume allowance, so never refund or blindly
retry a lost result. Corruption or a changed server run ID always fences it. Explicit reopen rechecks the same server run ID;
it never retries a write. Close is terminal for that handle. Inspect current
record revisions after reopening to reconcile unknown outcomes. A lost reply may
have committed; no blind token regeneration or automatic quota refund occurs.

Persistence enabled (RDB/AOF) or unknown returns typed Warning values, as required
by the updated operating decision. Forward startup/reopen warnings to the operator.
The adapter neither enables persistence nor disables provider caching. A fresh
service incarnation in Scope prevents reopened service processes from reading old
presence even if a provider retains data. All processes in one running service
share that incarnation; allocating and distributing fresh incarnations is the
service's responsibility. Restart never authenticates or restores members here.

The service owns TLS/authentication and connection setup. RedisNetwork uses that
single multiplexed connection, bounded I/O timeouts and no retry worker. Network
is injectable for delay, cancellation and lost-reply tests. Only a primary with
`noeviction` is accepted: silently evicting a live throttle bucket would create
quota. Missing permission to verify eviction policy is Unavailable. An operator can use
RedisNetwork::inspect at startup/maintenance for distinct typed unsafe-eviction,
unsupported-topology, invalid-server-identity and unavailable diagnostics. These
never carry raw INFO, configuration, connection data or member identifiers. This is
independent of the warn-only persistence policy. Health/config diagnostics run at startup, explicit reopen, and the service's
bounded maintenance probe (at most the configured heartbeat interval).
Run ID and eviction mode are verified inside every atomic script; there are no
extra INFO/CONFIG round trips on the operation path. Production Script objects
are cached, so redis-rs can use EVALSHA without rebuilding their hashes.
Eviction is verified through INFO memory, so a managed-service ACL hiding CONFIG
can still open with PersistenceUnknown. Storage layout keys are versioned as v1.

Record expiry is decided exclusively by the primary's TIME inside the atomic
script. The supplied application clock is only a conservative input-validation
bound; it never extends a lease or supplies the shared high-water mark. Concurrent
handles with clock skew cannot create false ClockRegression errors. A per-scope
expiring server-time high-water mark still refuses a regressing primary clock. Every
record uses SET PXAT. Index/generation/catalog keys expire by their maximum live
member deadline; every membership carries its own deadline, pruned before reads
and updates. No separate naked index write is exposed. Readers verify current
record/index membership and deadline even if physical cleanup is delayed.
`maintain` cleans the expiration catalog; native Valkey expiry removes payloads.

Records and indexes are scoped with validated colon-free names and one hash tag.
Scripts are bounded by configured batch/page/record limits and validate expected
revisions, capacity and affected key types before mutation. Lua script atomicity
provides one CAS winner and no visible orphan index. Redis errors fail closed.
This first adapter targets a single primary (including managed primary endpoints),
not Redis Cluster routing; it creates dynamic same-slot index keys in scripts.
Startup requires `server_mode:standalone` from [Valkey INFO](https://valkey.io/commands/info/) and refuses cluster mode explicitly.

Each record is one metadata object containing a maintained data-encoding URL-safe unpadded base64
payload. Lua decodes that object once; there is no nested JSON byte-array body.
The constructor bounds worst-case batch and page wire work to 4 MiB, including
base64 expansion and all bounded metadata. URL-safe encoding avoids Lua cjson
slash-escaping expansion (its upstream encoder escapes every slash); maximum
binary-value vectors include all-255 payloads to exercise this bound. Oversized configurations fail before
network use. The 2 MiB binary maximum-value page has a five-second contract test;
this is bounded regression evidence, not the Crow production scale qualification.

ThrottleStore is namespace-bound to the scoped community, uses an independent
bounded expiring bucket catalog, refuses policy conflicts on recovering buckets,
and never evicts active buckets. Generation deletion cannot remove quota. The
atomic script follows cthl's GCRA semantics; time pairs preserve nanoseconds while
TIME has microsecond resolution. It is checked differentially against cthl's real
governor-backed MemoryStore. Full recovery must be shorter than Limits.ttl_ms;
unsupported durations fail closed. Denials do not consume or extend a bucket.
No application clock is used for distributed throttle decisions. The quota owner
must pass keyed opaque hashes as keys, never a raw IP, address or pseudonym;
hex encoding is reversible and is not privacy protection.

Records contain opaque bytes and no encryption implementation; callers must seal
private data. No request/body logging is installed. Errors and Debug redact
inputs, credentials and backend details. Limits are trusted service configuration,
and scope handles are capabilities, not an authorization endpoint.

CI uses a disposable Valkey service without external accounts. Shared vectors
cover storage semantics; additional tests cover races, pre/post-commit loss,
cancellation after commit, corruption, native TTL cleanup, service incarnation,
RDB/AOF warnings, eviction refusal, exact throttle behavior and contention, and
2,000-record write/page/delete load, real CONFIG-hidden ACLs and an actual
disposable backend restart. Upstream Attend/Lookup integration belongs to
their later implementation layer and is not claimed here.

Malformed adapter replies and record identity/deadline/index inconsistencies
fence the handle as Unavailable. Reopen rechecks the same backend incarnation;
callers then reconcile actual current records. Tests corrupt replies only after
the real production script executes in disposable Valkey. They never replace
storage logic or mint admission authority. Revision and quota-key encoding uses
the maintained data-encoding implementation.

The shared server clock fence expires with its original maximum live deadline.
The real test transport can replace only TIME to drive deterministic boundaries;
production uses the primary clock unchanged.

## Deployment incarnation and request supervision

The Forum deployment configuration owns one opaque service incarnation for each
community rollout. Every serverless instance of that rollout receives the same
value alongside the community and its configured publishing root. These are
service configuration, never member state or records fetched from the feed.
Cold starts retain the rollout value; coordinated service reset or Valkey restart
requires a new value, fencing and draining the old rollout before accepting
admission in the new one. The deployer distributes it atomically with the new
configuration; mixed incarnations may not serve one live community.

Reusing an old incarnation after backend restart is a caller error: persisted,
still-live bytes can reappear. The real RDB-enabled restart vector demonstrates
that error, the old handle's run-ID refusal, and an empty new incarnation. The
adapter cannot infer a deployment boundary from a fresh connection; it never
pretends otherwise. No record by itself authorizes admission.

The door must supervise mutation futures independently of HTTP cancellation.
After an uncertain mutation, cvtl::reopen rechecks the same run ID and the caller
reconciles current revisions before resuming. A changed backend instead requires
the coordinated reset above. No implicit retry, fallback or quota refund exists.
This documents the required deployment port; a deployed controller is not claimed.

`Store::check_current` atomically checks a bounded set of exact committed revisions and exclusive authority deadlines. It never renews a record, token or index. Missing, changed or expired entries refuse the whole read; Memory holds its existing mutex, and Valkey checks all conditions in one existing primary Lua invocation. The common real-backend conformance scenario exercises successful two-record reads, foreign scopes, mutations, missing rows, invalid bounds and exclusive expiry.
