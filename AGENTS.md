# cvlk agent instructions

Write comments and documentation in English. Owned code forbids unsafe Rust
(`#![forbid(unsafe_code)]`, `src/lib.rs:2`).

## Build and test (lane: `~/agents/scratch/cbuild <lane> ...`)

- `fmt -p cvlk -- --check` (exit 0)
- `clippy -p cvlk --locked --all-targets -- -D warnings` (exit 0)
- CI-only (GHA `.ci/verify.sh`): `test --locked` needs a disposable Valkey
  (`VALKEY_URL`; `.ci/bin/` helpers start one, CI only) — unit and acceptance
  suites (`real_backend_acceptance`, `throttle_vectors`, `boundary_vectors`,
  `maximum_page`, `load_test`, `restart_disposable_backend`), `cargo deny`.

## Hard invariants (each with its enforcing test)

- Persistence enabled (RDB/AOF) or unknown returns a typed `Warning`, never
  a refusal; warnings are forwarded, never acted on (`docs/CONTRACT.md:17-18`):
  `real_backend_acceptance` (`tests/valkey.rs:204-228`).
- Only a `noeviction` standalone primary opens; cluster mode and evicting
  policies are refused (`docs/CONTRACT.md:28,58`):
  `real_info_config_timeout_and_acl_failures` (`tests/internal/network.rs`).
- Record expiry is decided exclusively by the primary's TIME inside the
  atomic script; cancellation never fences a healthy handle
  (`docs/CONTRACT.md:41`): `boundary_vectors`.
- An uncertain CAS or generation deletion, corruption, or a changed run ID
  fences the handle; reopen rechecks the same run ID and never retries a
  write (`docs/CONTRACT.md:9-14`): `restart_disposable_backend`,
  generation-fence asserts in `real_backend_acceptance`.
- Throttle follows `cthl` GCRA exactly, checked differentially against the
  real governor; denials never consume or extend a bucket
  (`docs/CONTRACT.md:72-76`): `throttle_vectors`.
- Quota keys must be keyed opaque hashes, never a raw IP or pseudonym; every
  `Debug` output is redacted (`docs/CONTRACT.md:77`):
  `RedisNetwork`/`Valkey`/`ThrottleStore([REDACTED])` asserts
  (`tests/valkey.rs:848,889,995`).
- Worst-case batch/page wire work is bounded to 4 MiB (`docs/CONTRACT.md:62`):
  `maximum_page`.

Pointers: `docs/CONTRACT.md`, `docs/COVERAGE.md`.
