# Original disposable Valkey lifecycle candidate

Source preparation only. No worker job or local Cargo execution has occurred.
The original GitHub workflow remains unchanged, including its real Docker service
restart. For the proposed Crow native/coverage route, `valkey-run.py` starts a
real maintained Valkey process on owned loopback and supervises one exact restart
through a private Unix socket. The Rust fixture uses this socket only when the
Crow runner explicitly supplies it; the existing Docker path is retained.

The actual `INFO server` run_id must change before restart acknowledgement.
The SAME private directory and actual RDB survive that restart: the original
suite intentionally enables persistence and saves old-incarnation records to
prove reusing a saved scope can recover bytes while a fresh scope starts empty.
No fake Docker executable, in-memory replacement or skipped restart is used.
The directory is removed after the test process exits. Native and coverage each
get an independent real service, preserving the original two-job semantics.

The child `check.sh` retains the original fmt, strict Clippy, test including
doctest, exact native line/branch coverage and advisory commands. Coverage alone
sources the qualified nightly setup; native remains stable. Original first-party
policy now supports archive and external metadata input with all original
self-tests retained. No coverage checker or exclusion was changed.

Required before dispatch: qualified maintained Valkey server/CLI closure from the
shared CI owner, explicit environment receipt, original Memory released on main,
one actual refreshed candidate lock, fixed full acceptance adapter and allocated
worker slot. The supervisor and restart adapter themselves still require the
real remote lifecycle test; neither syntax checks nor a supplied socket prove it.
