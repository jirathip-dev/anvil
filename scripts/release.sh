#!/bin/sh
set -eu

milestone='^v0\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'

fail() {
  echo "release: $*" >&2
  exit 1
}

is_milestone() {
  printf '%s\n' "$1" | grep -Eq "$milestone"
}

notes() {
  section=$(awk -v head="## [$1]" '
    /^## / { inside = index($0, head) == 1; next }
    /^\[[^]]*\]: / { next }
    inside && (started || NF) { started = 1; print }
  ' CHANGELOG.md)
  [ -n "$section" ] || fail "CHANGELOG.md has no notes under '## [$1]'"
  printf '%s\n' "$section"
}

meta() {
  sha=$(git rev-parse HEAD)
  sha7=$(printf '%s' "$sha" | cut -c1-7)
  pre=false
  case "$REF_TYPE/$REF_NAME" in
    branch/main) tag=build-$sha7 ;;
    branch/staging) tag=build-staging-$sha7 pre=true ;;
    tag/*)
      tag=$REF_NAME
      is_milestone "$tag" || fail "$tag is not a v0.x.y tag"
      git merge-base --is-ancestor "$sha" refs/remotes/origin/main || fail "$tag: $sha is not on main"
      crate=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
      [ "v$crate" = "$tag" ] || fail "$tag: the crate version is $crate"
      notes "$crate" > /dev/null
      ;;
    *) fail "releases come from main, staging or a v0.x.y tag, not $REF_TYPE $REF_NAME" ;;
  esac
  printf 'tag=%s\nsha=%s\nprerelease=%s\n' "$tag" "$sha" "$pre"
}

publish() {
  text="anvil $TAG ($SHA)"
  if is_milestone "$TAG"; then text=$(notes "${TAG#v}"); fi
  # A new release stays a draft until every asset is up, so nobody sees one with missing assets.
  # A re-run onto a published release replaces its assets and notes in place.
  gh release view "$TAG" -R "$REPO" > /dev/null 2>&1 ||
    gh release create "$TAG" -R "$REPO" --draft --target "$SHA" --title "$TAG" --notes "$text"
  gh release upload "$TAG" -R "$REPO" --clobber dist/anvil-* dist/SHA256SUMS
  if [ "$PRERELEASE" = true ]; then
    gh release edit "$TAG" -R "$REPO" --draft=false --notes "$text" --prerelease
    return
  fi
  gh release edit "$TAG" -R "$REPO" --draft=false --notes "$text" --latest=false
  published=$(gh api --paginate "repos/$REPO/releases?per_page=100" \
    --jq '.[] | select((.draft or .prerelease) | not) | .tag_name')
  newest=$(printf '%s\n' "$published" "$TAG" | grep -E "$milestone" | sort -V | tail -n 1)
  if [ -z "$newest" ]; then
    # Not simply $TAG: a re-run can publish an older commit after a newer one.
    history=$(git rev-list --topo-order refs/remotes/origin/main)
    newest=$(printf '%s\n' "$history" | sed 's/^\(.\{7\}\).*/build-\1/' | grep -Fx "$published
$TAG" | head -n 1)
  fi
  if [ -n "$newest" ]; then gh release edit "$newest" -R "$REPO" --latest; fi
}

case "${1:-}" in
  meta) meta ;;
  notes) notes "${2:?usage: release.sh notes VERSION}" ;;
  publish) publish ;;
  *) fail "usage: release.sh meta|notes VERSION|publish" ;;
esac
