#!/usr/bin/env bash
# Runs the NixOS VM test (nix/tests/module.nix) as the current user.
#
# `nix build .#checks.x86_64-linux.module` needs the `nixos-test` system
# feature in nix.conf. Without it, build only the test driver and run it here;
# it needs read/write access to /dev/kvm.
#
#   scripts/vm-test.sh                 run the test, log to vm-test.log
#   scripts/vm-test.sh --interactive   Python shell with `machine` (start_all())
set -euo pipefail
cd "$(dirname "$0")/.."

driver=$(nix build --no-link --print-out-paths .#checks.x86_64-linux.module.driver)
state=$(mktemp -d)
trap 'rm -rf "$state"' EXIT
cd "$state"
"$driver/bin/nixos-test-driver" --output_dir . "$@" 2>&1 | tee "$OLDPWD/vm-test.log"
