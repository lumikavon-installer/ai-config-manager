#!/usr/bin/env sh
set -eu

case "$#:$*" in
  0:|1:--desktop) ;;
  *) printf 'Usage: sh %s [--desktop]\n' "$0" >&2; exit 2 ;;
esac

script_directory=$(dirname "$0")
CDPATH= cd "$script_directory/.."
npm ci
npm test -- --run
npm run build
cargo test --locked
cargo test --locked --manifest-path=integrations/rust/Cargo.toml
cargo test --locked --manifest-path=src-tauri/settings-tests/Cargo.toml
cargo fmt --all -- --check
if [ "${1-}" = --desktop ]; then
  cargo test --locked -p ai-config-manager
else
  printf '\nDesktop tests skipped. Pass --desktop to run them with native GUI dependencies installed.\n'
fi
printf '\nVerification checks passed. See docs/acceptance.md for native OS acceptance.\n'
