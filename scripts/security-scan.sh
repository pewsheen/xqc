#!/usr/bin/env bash
set -euo pipefail

# xQcode local security & supply-chain verification script.
# Usage: ./scripts/security-scan.sh

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT_DIR}"

FAIL=0

echo "==> [1/6] Checking Cargo.lock registry sources (crates.io only)..."
BAD_SOURCES="$(grep -E '^source = ' Cargo.lock | grep -v 'registry+https://github.com/rust-lang/crates.io-index' || true)"
if [[ -n "${BAD_SOURCES}" ]]; then
  echo "FAIL: Non-crates.io dependency sources detected in Cargo.lock:" >&2
  echo "${BAD_SOURCES}" >&2
  FAIL=1
else
  echo "OK: All Cargo.lock packages resolve exclusively from crates.io."
fi

echo "==> [2/6] Checking for wildcard or git dependencies in Cargo.toml files..."
BAD_DEPS="$(grep -rnE '(\=\s*"\*"|git\s*=)' Cargo.toml crates/*/Cargo.toml || true)"
if [[ -n "${BAD_DEPS}" ]]; then
  echo "FAIL: Disallowed wildcard or git dependency found:" >&2
  echo "${BAD_DEPS}" >&2
  FAIL=1
else
  echo "OK: Zero wildcard or git dependencies."
fi

echo "==> [3/6] Checking release bundler enforces --locked..."
if grep -q 'cargo build --release --locked' scripts/bundle-macos.sh; then
  echo "OK: scripts/bundle-macos.sh enforces --locked."
else
  echo "FAIL: scripts/bundle-macos.sh must pass --locked to cargo build." >&2
  FAIL=1
fi

echo "==> [4/6] Scanning workspace for hardcoded secrets/private keys..."
SECRET_HITS="$(grep -rnE '(AKIA[0-9A-Z]{16}|ghp_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9]{32,}|-----BEGIN (RSA |EC |OPENSSH )?PRIVATE KEY-----)' \
  crates/ scripts/ sidecars/ .agents/ README.md 2>/dev/null | grep -v 'scripts/security-scan.sh' || true)"
if [[ -n "${SECRET_HITS}" ]]; then
  echo "FAIL: Potential hardcoded secret detected:" >&2
  echo "${SECRET_HITS}" >&2
  FAIL=1
else
  echo "OK: No hardcoded secrets or private keys found."
fi

echo "==> [5/6] Running cargo-audit (RustSec CVE scan)..."
if command -v cargo-audit >/dev/null 2>&1; then
  cargo audit || FAIL=1
else
  echo "WARN: cargo-audit not installed (install via: cargo install --locked cargo-audit)"
fi

echo "==> [6/6] Running cargo-deny (supply-chain policy: bans, licenses, sources)..."
if command -v cargo-deny >/dev/null 2>&1; then
  cargo deny check bans licenses sources || FAIL=1
else
  echo "WARN: cargo-deny not installed (install via: cargo install --locked cargo-deny)"
fi

if [[ "${FAIL}" -ne 0 ]]; then
  echo "==> SECURITY SCAN FAILED" >&2
  exit 1
fi

echo "==> ALL SECURITY & SUPPLY-CHAIN CHECKS PASSED"
