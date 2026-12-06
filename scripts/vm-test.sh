#!/usr/bin/env bash
# Runs a NixOS VM test from nix/tests as the current user.
#
# `nix build .#checks.x86_64-linux.<test>` needs the `nixos-test` system
# feature in nix.conf. Without it, build only the test driver and run it here;
# it needs read/write access to /dev/kvm.
#
#   scripts/vm-test.sh [module|differential|audio|phone|gatt|pan]  run, log to vm-test-<test>.log
#   scripts/vm-test.sh module --interactive    Python shell (start_all())
# Reports the test writes (*.txt) are copied next to the log.
set -euo pipefail
cd "$(dirname "$0")/.."
test=${1:-module}
shift || true

driver=$(nix build --no-link --print-out-paths ".#checks.x86_64-linux.$test.driver")
state=$(mktemp -d)
trap 'rm -rf "$state"' EXIT
top=$PWD
cd "$state"
rc=0
"$driver/bin/nixos-test-driver" --output_dir . "$@" 2>&1 | tee "$top/vm-test-$test.log" || rc=$?
cp -f ./*.txt "$top/" 2>/dev/null || true
exit $rc
