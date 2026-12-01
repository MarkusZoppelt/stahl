#!/usr/bin/env bash
# Moves Rune and rune-kit to one new revision everywhere they are pinned (the app's Cargo.toml and
# ios/rust's), and refreshes both lockfiles to match. With no argument it takes the tip of Rune's
# dev branch. Run from anywhere, in a shell with cargo:
#
#   nix develop -c scripts/update-rune.sh [rev]
#
# Rune builds against patched copies of some crates (its own `[patch.crates-io]`). Cargo doesn't
# inherit a dependency's patches, so each workspace here carries the same list, at the same
# revision, between the markers below. This script rewrites that block from Rune's list at the new
# revision, so a crate Rune starts or stops patching follows on its own.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
repo=https://github.com/anomalyco/rune
manifests=("$root/Cargo.toml" "$root/ios/rust/Cargo.toml")
begin="# BEGIN Rune's patches: written by scripts/update-rune.sh, don't edit by hand."
end="# END Rune's patches."

new="${1:-$(git ls-remote "$repo" refs/heads/dev | cut -f1)}"
if ! [[ "$new" =~ ^[0-9a-f]{40}$ ]]; then
  echo "not a full commit hash: '$new'" >&2
  exit 2
fi

old="$(grep -oE "anomalyco/rune\", rev = \"[0-9a-f]{40}\"" "$root/Cargo.toml" | head -n1 | grep -oE '[0-9a-f]{40}')"

# The crates Rune patches from its own vendor directory, at the new revision.
patched="$(
  curl -fsSL "https://raw.githubusercontent.com/anomalyco/rune/$new/Cargo.toml" |
    awk '/^\[patch\.crates-io\]/ { p = 1; next } /^\[/ { p = 0 } p && /path = "vendor\// { print $1 }'
)"
if [ -z "$patched" ]; then
  echo "found no [patch.crates-io] entries in Rune's Cargo.toml at $new" >&2
  exit 1
fi
block="$(
  echo "$begin"
  echo "[patch.crates-io]"
  for crate in $patched; do
    echo "$crate = { git = \"$repo\", rev = \"$new\" }"
  done
  echo "$end"
)"

before="$(cat "${manifests[@]}" | cksum)"
for manifest in "${manifests[@]}"; do
  perl -pi -e "s/\Q$old\E/$new/g" "$manifest"
  # Drop the old block, then add the new one at the end.
  BEGIN_MARK="$begin" END_MARK="$end" perl -0pi -e \
    's/\n*\Q$ENV{BEGIN_MARK}\E.*?\Q$ENV{END_MARK}\E\n?/\n/s' "$manifest"
  printf '\n%s\n' "$block" >> "$manifest"
  if grep -E "anomalyco/rune\", rev = \"" "$manifest" | grep -vq "$new"; then
    echo "$manifest pins Rune at a revision other than $old; fix it by hand" >&2
    exit 1
  fi
done
if [ "$(cat "${manifests[@]}" | cksum)" = "$before" ]; then
  echo "Rune is already at $new"
  exit 0
fi

# Take the new revision of every Rune crate and patch. A crate already in the lockfile moves only
# if the new revision needs it to.
for manifest in "${manifests[@]}"; do
  cargo update --quiet --manifest-path "$manifest" -p rune
done

if [ "$old" = "$new" ]; then
  echo "Rune: ${new:0:7}, its patches brought in line"
else
  echo "Rune: ${old:0:7} -> ${new:0:7}"
  echo "$repo/compare/$old...$new"
fi
echo
echo "Patched from Rune: $(echo $patched | sed 's/ /, /g')"
