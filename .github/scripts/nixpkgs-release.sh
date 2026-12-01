#!/usr/bin/env bash
# Point flake.nix's nixpkgs input at the latest stable NixOS release, if it
# tracks an older one.
#
#   nixpkgs-release.sh [path/to/flake.nix]
#
# Prints "<release before> <release after>" (e.g. "26.05 26.11"); the two are
# equal when there was nothing to bump. Only the input URL is edited; locking it
# is left to `nix flake update`.
#
# "Released" means nixpkgs carries the YY.MM tag: it is created on release day,
# while the nixos-YY.MM branch already exists during the beta weeks before. The
# branch must exist too, as that is what the input points at.
set -euo pipefail

flake=${1:-flake.nix}
repo=https://github.com/NixOS/nixpkgs
input='github:NixOS/nixpkgs/nixos-'
release='[0-9]{2}\.(05|11)'

# `|| true`: no match is reported below, with a message, rather than by grep's status.
current=$({ grep -oE "${input}${release}" "$flake" || true; } | sed "s|${input}||" | sort -u)
if [ -z "$current" ] || [ "$(wc -l <<<"$current")" -ne 1 ]; then
  echo "expected exactly one ${input}YY.MM input in $flake, found: ${current:-none}" >&2
  exit 1
fi

# Assigned rather than piped from process substitutions, so a failed ls-remote
# fails the script instead of reading as "no releases".
tags=$(git ls-remote --tags --refs "$repo" 'refs/tags/[0-9][0-9].*')
branches=$(git ls-remote --heads "$repo" 'refs/heads/nixos-[0-9][0-9].*')
tagged=$({ grep -oE "refs/tags/${release}\$" <<<"$tags" || true; } | cut -d/ -f3 | sort)
branched=$({ grep -oE "refs/heads/nixos-${release}\$" <<<"$branches" || true; } | cut -d- -f2 | sort)
latest=$(comm -12 <(echo "$tagged") <(echo "$branched") | sort -V | tail -n 1)
if [ -z "$latest" ]; then
  echo "found no tagged NixOS release with a nixos-YY.MM branch" >&2
  exit 1
fi

newest=$(printf '%s\n%s\n' "$current" "$latest" | sort -V | tail -n 1)
if [ "$newest" != "$current" ]; then
  sed -i "s|${input}${current}\"|${input}${latest}\"|" "$flake"
  grep -qF "\"${input}${latest}\"" "$flake" || { echo "failed to rewrite the input in $flake" >&2; exit 1; }
fi
echo "$current $newest"
