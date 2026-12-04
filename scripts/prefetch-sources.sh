#!/usr/bin/env bash
# Fill in empty `hash = "";` entries in nix/sources.nix by building each
# fixed-output source once and taking the hash Nix reports.
set -u
cd "$(dirname "$0")/.."
f=nix/sources.nix
for attr in $(grep -oE '^  [a-z0-9_-]+ = fetchgit' "$f" | awk '{print $1}'); do
  # only attrs whose hash is still empty
  if ! awk -v a="$attr" '$1==a{s=1} s&&/hash = "";/{print "empty"; exit} s&&/};/{exit}' "$f" | grep -q empty; then
    continue
  fi
  echo ">> $attr"
  out=$(nix build --no-link --impure --expr \
    "let pkgs = (builtins.getFlake \"nixpkgs\").legacyPackages.x86_64-linux; in (import ./$f { inherit (pkgs) fetchgit; }).\"$attr\"" 2>&1)
  h=$(grep -oE 'got: +sha256-[A-Za-z0-9+/=]+' <<<"$out" | awk '{print $2}')
  if [ -z "$h" ]; then echo "$out" | tail -5; continue; fi
  # replace the first empty hash after the attr
  awk -v a="$attr" -v h="$h" '$1==a{s=1} s&&/hash = "";/{sub(/hash = "";/, "hash = \"" h "\";"); s=0} {print}' "$f" > "$f.tmp" && mv "$f.tmp" "$f"
  echo "   $h"
done
