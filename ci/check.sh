#!/usr/bin/env bash
set -euo pipefail
[ "${CI:-}" = crow ]
: "${CI_ACCEPTANCE_ARTIFACTS:?}"
export PYTHONDONTWRITEBYTECODE=1
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" RUST_TEST_THREADS="${RUST_TEST_THREADS:-2}"
export CARGO_NET_GIT_FETCH_WITH_CLI=true
case "${1:?fixed phase required}" in
  native)
    : "${VALKEY_URL:?}" "${VALKEY_RESTART_SOCKET:?}"
    rustc -Vv
    cargo --version
    sha256sum Cargo.lock
    python3 .github/check-first-party.py --archive
    cargo fmt --all -- --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked -- --nocapture
    sha256sum Cargo.lock
    ;;
  coverage)
    : "${VALKEY_URL:?}" "${VALKEY_RESTART_SOCKET:?}"
    . ci/coverage-env.sh
    cargo llvm-cov --version
    rustc -Vv
    sha256sum Cargo.lock
    cargo llvm-cov --locked --workspace --all-features --branch --no-cfg-coverage --no-cfg-coverage-nightly --ignore-filename-regex '/tests/' --json --output-path "$CI_ACCEPTANCE_ARTIFACTS/coverage.json"
    cargo llvm-cov report --locked --branch --ignore-filename-regex '/tests/' --lcov --output-path "$CI_ACCEPTANCE_ARTIFACTS/coverage.lcov"
    cargo llvm-cov report --locked --branch --ignore-filename-regex '/tests/' --text > "$CI_ACCEPTANCE_ARTIFACTS/coverage.txt"
    python3 .github/check-coverage.py "$CI_ACCEPTANCE_ARTIFACTS/coverage.lcov" "$CI_ACCEPTANCE_ARTIFACTS/coverage.json" "$CI_ACCEPTANCE_ARTIFACTS/coverage.txt"
    sha256sum Cargo.lock
    ;;
  policy)
    python3 .github/check-first-party.py --archive
    cargo deny --version
    cargo deny --locked check advisories
    ;;
  *) exit 2 ;;
esac
