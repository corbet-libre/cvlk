# cvlk — Valkey

Production implementation of [cmmr's storage port](https://github.com/corbet-foss/cmmr)
and [cthl's Store](https://github.com/corbet-foss/cthl). The service supplies one
`redis::aio::MultiplexedConnection`; scoped adapters share it. See
[the implemented contract](docs/CONTRACT.md).

`Valkey::open(network, scope, limits, clock)` returns a checked handle.
Inspect `warnings()` at startup: persistence enabled or unavailable configuration
produces a warning, never a persistence-based refusal. The service must present
these warnings. No configuration is changed. `reopen()` verifies a fenced handle
and returns current warnings before callers reconcile uncertain writes.

Candidates surveyed: [redis-rs](https://github.com/redis-rs/redis-rs),
[Valkey GLIDE](https://github.com/valkey-io/valkey-glide) and
[Fred](https://github.com/aembke/fred.rs). redis-rs supplies a small Rust-native,
async multiplexed connection and Lua scripts without adding a second pool or
runtime. [Valkey expiry](https://valkey.io/commands/set/) and scripts supply atomic
record/index transitions. The old cfrm `discovery_valkey.rs` COMMIT/FETCH mechanism
informed the live reads, atomic index updates and shared connection; its SQL
authority, domain checks and connection creation are deliberately left with their
owners. Existing cthl defines quota policy; this adapter implements its atomic
GCRA storage operation with shared backend time and differential tests.

Real disposable Valkey CI runs the single cmmr conformance suite, faults,
contention, expiry, configuration tests, throttle vectors and a 2,000-record load
exercise. This is a native server adapter; devices use cmmr's wasm-compatible port.
No service deployment or registry publication.

## Scope

### Purpose

cvlk provides production storage for the forum's expiring records on managed Valkey.

### Owns

- Implements the `cmmr` storage port over a single supplied Valkey connection: expiring scoped records, atomic revision replacement, and expiry-bound indexes.
- Implements the `cthl` storage port (ThrottleStore) over the same connection.
- Reports a warning, without refusing startup, when persistence is enabled or the persistence configuration cannot be inspected.

### Never

- Writes records without a positive, bounded expiry.
- Revives expired attendance, admits on backend errors, evicts active throttle state to create quota, or treats restored provider data as live authenticated attendance.
- Changes server configuration or logs record bodies.

### States

- Connection: Closed to Checking to Ready, with a warning when persistence is on or unknown; disconnect, backend error, or ambiguous write moves to Unavailable until reopen and reconciliation.
- Each key: Absent to Live (revision and deadline) to Expired or Deleted.

### Test obligations

- Startup against disposable Valkey with persistence enabled warns; restricted configuration inspection warns and permits startup.
- Reads at expiry are absent; concurrent revision races have one winner; atomic batches leave no orphan index; scopes stay isolated.
- Service or backend restart requires fresh authenticated attendance and never resurrects old generations.
- Lost replies, cancellation after commit, corruption, and server changes fence the handle.

## Continuous verification

Dependency updates follow main and are tested against one CI-resolved lockfile.
Line and branch coverage target 100%; failures remain blocking. See
[the coverage contract](docs/COVERAGE.md) for measurement and exclusions.

The shared primary clock owns expiry; read cancellation does not fence service.
Payloads use bounded base64 wire objects, with a 4 MiB worst-case page/batch budget.
Deployment incarnation and mutation supervision requirements are in
[the contract](docs/CONTRACT.md#deployment-incarnation-and-request-supervision).
