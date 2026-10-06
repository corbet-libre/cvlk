#!/usr/bin/env bash
set -euo pipefail
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-always}"

# shellcheck disable=SC1091
. "$PWD/.ci/bin/valkey-helpers.sh"

# Disposable Valkey fixture (config-file shape): one owned server per phase,
# same config and data dir across the job-owned `docker restart` below, so the
# restart gate observes real persistence (RDB) with a new run ID.
# VALKEY_CONTAINER is the opaque current-job ID only; .ci/bin/docker refuses
# anything else. No Docker daemon, no host service.
# Both launches detach stdio to /dev/null + the job log and close inherited
# job lock fds 8/9 in the server child, so capturing callers (the test binary
# uses Command::output()) always see pipe EOF.
start_valkey() {
  VALKEY_TMP="$(mktemp -d)"
  export VALKEY_TMP
  VALKEY_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
  export VALKEY_PORT
  printf 'port %s\nbind 127.0.0.1\nprotected-mode yes\ndir %s\ndbfilename dump.rdb\nsave ""\nappendonly no\n' "$VALKEY_PORT" "$VALKEY_TMP" > "$VALKEY_TMP/valkey.conf"
  export VALKEY_CONF="$VALKEY_TMP/valkey.conf"
  export VALKEY_PIDFILE="$VALKEY_TMP/valkey.pid"
  export VALKEY_STARTTICKFILE="$VALKEY_TMP/valkey.starttick"
  valkey-server "$VALKEY_CONF" --daemonize no --logfile "$VALKEY_TMP/valkey.log" \
    0</dev/null >>"$VALKEY_TMP/valkey.log" 2>&1 8>&- 9>&- &
  echo "$!" > "$VALKEY_PIDFILE"
  record_server_identity "$!" "$VALKEY_STARTTICKFILE"
  for _ in $(seq 1 50); do
    if valkey-cli -p "$VALKEY_PORT" ping >/dev/null 2>&1; then break; fi
    sleep 0.2
  done
  valkey-cli -p "$VALKEY_PORT" ping
  export VALKEY_URL="redis://127.0.0.1:${VALKEY_PORT}/"
  export VALKEY_CONTAINER="cvlk-disposable-${VALKEY_PORT}"
  export PATH="$PWD/.ci/bin:$PATH"
}
stop_valkey() {
  if [ -n "${VALKEY_PIDFILE:-}" ] && [ -f "$VALKEY_PIDFILE" ] \
    && [ -n "${VALKEY_STARTTICKFILE:-}" ] && [ -f "$VALKEY_STARTTICKFILE" ]; then
    pid="$(cat "$VALKEY_PIDFILE")"
    expected_tick="$(cat "$VALKEY_STARTTICKFILE")"
    # Only signal the owned server (PID + start tick); then confirm exit
    # BEFORE deleting the data dir, so no live server ever loses its files.
    if is_owned_server "$pid" "$expected_tick"; then
      kill "$pid" 2>/dev/null || true
      for _ in $(seq 1 100); do
        proc_alive "$pid" || break
        sleep 0.1
      done
      if proc_alive "$pid"; then
        kill -9 "$pid" 2>/dev/null || true
        sleep 0.5
      fi
      if proc_alive "$pid"; then
        echo "cvlk fixture: owned server PID $pid did not exit; keeping $VALKEY_TMP" >&2
        return 1
      fi
    fi
  fi
  if [ -n "${VALKEY_TMP:-}" ] && [ -d "$VALKEY_TMP" ]; then
    rm -rf "$VALKEY_TMP"
  fi
  unset VALKEY_PIDFILE VALKEY_STARTTICKFILE VALKEY_CONF VALKEY_PORT VALKEY_TMP VALKEY_URL VALKEY_CONTAINER || true
}
cleanup_valkey() { stop_valkey; }
trap cleanup_valkey EXIT

start_valkey
python3 .github/check-first-party.py
rustc --version
cargo metadata --locked --all-features --format-version 1 > dependency-metadata.json
python3 .github/check-first-party.py
cargo fmt --all
git diff --exit-code -- '*.rs' > format.patch
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked -- --nocapture
stop_valkey

python3 .github/check-first-party.py

start_valkey
rustup run nightly rustc --version
NIGHTLY_RUSTC="$(rustup which --toolchain nightly rustc)"
NIGHTLY_CARGO="$(rustup which --toolchain nightly cargo)"
NIGHTLY_BIN="$(dirname "$NIGHTLY_RUSTC")"
export RUSTC="$NIGHTLY_RUSTC"
export CARGO="$NIGHTLY_CARGO"
export PATH="$NIGHTLY_BIN:$PATH"
export RUSTUP_TOOLCHAIN=nightly
"$NIGHTLY_CARGO" llvm-cov --version
# Bug 2 isolation: coverage data must not reuse the shared cargo target
# across jobs (stale checkout paths fail the next gate); scope the
# coverage target to this job only. Native gates keep the shared warm
# target; outer traps and services are untouched.
(
coverage_target="$(mktemp -d)"
case "$coverage_target" in ""|"$PWD"/*) echo 'unsafe coverage target' >&2; exit 2;; esac
trap 'rm -rf -- "$coverage_target"' EXIT
export CARGO_TARGET_DIR="$coverage_target"
"$NIGHTLY_CARGO" llvm-cov --locked --workspace --all-features --branch --no-cfg-coverage --no-cfg-coverage-nightly --ignore-filename-regex '/tests/' --json --output-path coverage.json
"$NIGHTLY_CARGO" llvm-cov report --locked --branch --ignore-filename-regex '/tests/' --lcov --output-path coverage.lcov
"$NIGHTLY_CARGO" llvm-cov report --locked --branch --ignore-filename-regex '/tests/' --text > coverage.txt
)
python3 .github/check-coverage.py coverage.lcov coverage.json coverage.txt
