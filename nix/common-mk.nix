# Helpers for building against ChromeOS common-mk with GN.
{ lib }:

{
  # GN `use={...}` contents. common-mk reads every flag in COMMON_MK_USES
  # (build.py) unconditionally, so all of them must be defined.
  use = extra:
    let
      defaults = lib.genAttrs [
        "asan" "coverage" "cros_host" "cros_debug" "floss_rootcanal"
        "function_elimination_experiment" "fuzzer" "lto_experiment" "msan"
        "profiling" "proto_force_optimize_speed" "tcmalloc" "test" "ubsan"
      ] (_: false);
    in
    lib.concatStringsSep " "
      (lib.mapAttrsToList (k: v: "${k}=${lib.boolToString v}") (defaults // extra));
}
