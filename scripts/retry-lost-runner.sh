#!/bin/sh
# Re-runs a run that is red only because GitHub never gave its jobs a hosted runner.
# `decide` prints the verdict on the run as it is now; `watch` acts on it, waiting $WAITS (minutes, one per retry).
set -eu

lost='The job was not acquired by Runner of type hosted'

fail() {
  echo "retry-lost-runner: $*" >&2
  exit 1
}

api() {
  for pause in 10 30 60 0; do
    if body=$(gh api "$@"); then
      printf '%s\n' "$body"
      return
    fi
    sleep "$pause"
  done
  fail "gh api $1 keeps failing"
}

load() {
  body=$(api "repos/$REPO/actions/runs/$RUN_ID")
  fields=$(printf '%s\n' "$body" | jq -r '[.status, .conclusion // "none", .event, .run_attempt, .head_branch // "-",
    .head_sha, (.path | split("@")[0] | split("/") | last)] | join(" ")')
  read -r status conclusion event attempt branch sha workflow << END
$fields
END
}

# "retry", or "stop: " and why.
decide() {
  case $event in
    push | schedule | workflow_dispatch) ;;
    *) echo "stop: a $event run is not retried" && return ;;
  esac
  [ "$status/$conclusion" = completed/failure ] || { echo "stop: the run is $status/$conclusion" && return; }

  jobs=$(api "repos/$REPO/actions/runs/$RUN_ID/jobs?per_page=100")
  bad=$(printf '%s\n' "$jobs" | jq -r '.jobs[] | select(.conclusion | IN("success", "skipped", "neutral") | not)
    | "\(.id) \(.steps | length) \(.name)"')
  [ -n "$bad" ] || { echo "stop: no failed job" && return; }
  while read -r id steps name; do
    [ "$steps" = 0 ] || { echo "stop: '$name' ran and failed" && return; }
    notes=$(api "repos/$REPO/check-runs/$id/annotations")
    printf '%s\n' "$notes" | jq -e --arg lost "$lost" '[.[] | select(.annotation_level == "failure") | .message]
      | length > 0 and all(startswith($lost))' > /dev/null ||
      { echo "stop: '$name' did not fail for want of a runner" && return; }
  done << END
$bad
END

  [ "$attempt" -le "$retries" ] || { echo "stop: attempt $attempt was the last of $((retries + 1))" && return; }

  # Runs of one branch share a concurrency group, so an old commit's `ci` would cancel the newer one. A nightly or a
  # release of an older commit is still promotion evidence; those wait for the group to be free instead (`others`).
  case $workflow in
    nightly.yml | release.yml) ;;
    *)
      refs=$(api "repos/$REPO/git/matching-refs/heads/$branch")
      head=$(printf '%s\n' "$refs" | jq -r --arg ref "refs/heads/$branch" '.[] | select(.ref == $ref) | .object.sha')
      [ "$head" = "$sha" ] || { echo "stop: $sha is no longer the head of $branch" && return; }
      ;;
  esac
  echo retry
}

# How many other runs of this workflow on this branch are waiting or running.
others() {
  runs=$(api --method GET "repos/$REPO/actions/workflows/$workflow/runs" -f "branch=$branch" -f per_page=50)
  printf '%s\n' "$runs" | jq --argjson id "$RUN_ID" \
    '[.workflow_runs[] | select(.id != $id and .status != "completed")] | length'
}

proceed() {
  verdict=$(decide)
  echo "$workflow run $RUN_ID, attempt $attempt: $verdict"
  [ "$verdict" = retry ] || exit 0
}

# Asks again after an error, unless the run has moved on: the request may have been taken all the same.
rerun() {
  for pause in 10 30 60 0; do
    if gh api --method POST "repos/$REPO/actions/runs/$RUN_ID/rerun-failed-jobs" > /dev/null; then return; fi
    sleep "$pause"
    load
    [ "$status/$attempt" = "completed/$seen" ] || return 0
  done
  fail "the re-run request keeps failing"
}

# A run re-run with the workflow token may not start this workflow again, so this one job sees every retry through.
watch() {
  seen=0
  while :; do
    load
    until [ "$status" = completed ] && [ "$attempt" -gt "$seen" ]; do
      sleep 60
      load
    done
    seen=$attempt
    proceed
    minutes=$(printf '%s\n' "$WAITS" | cut -d ' ' -f "$attempt")
    echo "waiting $minutes minutes"
    sleep "$((minutes * 60))"
    while :; do
      load
      [ "$status/$attempt" = "completed/$seen" ] || { echo "someone else re-ran it" && continue 2; }
      proceed
      busy=$(others)
      [ "$busy" != 0 ] || break
      echo "$busy other $workflow runs on $branch are active"
      sleep 60
    done
    rerun
    echo "re-ran the failed jobs"
    [ "$seen" -lt "$retries" ] || exit 0
  done
}

: "${REPO:?}" "${RUN_ID:?}" "${WAITS:?}"
retries=$(printf '%s\n' "$WAITS" | wc -w | tr -d ' ')
case "${1:-}" in
  decide)
    load
    decide
    ;;
  watch) watch ;;
  *) fail "usage: retry-lost-runner.sh decide|watch" ;;
esac
