# Implemented Valkey contract

cvlk implements cmmr::Store unchanged, including bounds, exclusive deadlines,
CAS, generation fences and expiring continuations. It also implements the existing
cthl::Store through ThrottleStore. No domain admission, profile schema, crypto,
Tor/Veilid records or persistent SQL state belongs here.

`Valkey::open(Arc<Network>, Scope, Limits, Clock)` checks the supplied primary.
Checking → Ready; transport loss, cancellation after send, corruption or a changed
server run ID → Unavailable. Explicit reopen rechecks the same server run ID;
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
quota. Missing permission to verify eviction policy is Unavailable. This is
independent of the warn-only persistence policy. Health/config drift is checked
before each operation; run ID and eviction mode are also verified inside each atomic script.
Eviction is verified through INFO memory, so a managed-service ACL hiding CONFIG
can still open with PersistenceUnknown. Storage layout keys are versioned as v1.

Record clocks are injected Unix milliseconds. The script takes the later of
injected time and shared server TIME, so network delays cannot revive already
expired writes. A per-scope expiring high-water mark rejects regression. Every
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

ThrottleStore is namespace-bound to the scoped community, uses an independent
bounded expiring bucket catalog, refuses policy conflicts on recovering buckets,
and never evicts active buckets. Generation deletion cannot remove quota. The
atomic script follows cthl's GCRA semantics; time pairs preserve nanoseconds while
TIME has microsecond resolution. It is checked differentially against cthl's real
governor-backed MemoryStore. Full recovery must be shorter than Limits.ttl_ms;
unsupported durations fail closed. Denials do not consume or extend a bucket.
No application clock is used for distributed throttle decisions.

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

The record clock fence is retained until the original physical expiry even if
the injected clock first advances beyond that expiry. Its retention condition
uses server TIME, while its high-water value records injected time. Moving the
injected clock backward cannot revive a payload still awaiting native expiry.
This never extends the original maximum live deadline or adds persistent state.
