#!/usr/bin/env bash
# Incremental Floss build for debugging the Nix derivation:
# runs the derivation's phases once in ./build-floss, then only ninja.
#   scripts/dev-build-floss.sh            # configure (once) + build, keep going on errors
#   scripts/dev-build-floss.sh reconfigure
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD/build-floss
[ "${1:-}" = reconfigure ] && rm -rf "$root"
exec nix develop .#floss --command bash -c '
  set -e; source $stdenv/setup
  root='"$root"'
  export NIX_BUILD_TOP=$root NIX_BUILD_CORES=$(nproc)
  if [ ! -e $root/.configured ]; then
    mkdir -p $root && cd $root
    runPhase unpackPhase; runPhase patchPhase; runPhase configurePhase
    echo $PWD > $root/.srcdir; touch $root/.configured
  fi
  cd $(cat $root/.srcdir)
  ninja -j$NIX_BUILD_CORES -C $root/output/out/Default bt:tools >/dev/null
  ninja -k 0 -j$NIX_BUILD_CORES -C $root/output/out/Default bt:all 2>&1 | tee $root/ninja.log | grep -E "error:|^FAILED" | sort | uniq -c | sort -rn | head -60 || true
  if [ "${STAGE:-}" = rust ]; then
    staging=$root/staging; output=$root/output
    export CARGO_TARGET_DIR=$output CXX_ROOT_PATH=$staging/bt CROS_SYSTEM_API_ROOT=$staging/system_api
    export CXX_OUTDIR=$output/out/Default GRPC_RUST_PLUGIN_PATH=$(command -v grpc_rust_plugin)
    export RUSTFLAGS="-L $output/out/Default -C link-arg=-Wl,--allow-multiple-definition -A improper_ctypes_definitions -A improper_ctypes -A unknown_lints"
    cd $staging/bt && cargo build --release --offline -j $NIX_BUILD_CORES 2>&1 | tee $root/cargo.log | grep -E "^(error|warning: unused)" -A12 | head -150 || true
  fi
'
