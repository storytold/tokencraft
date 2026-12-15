#!/usr/bin/env bash
set -euo pipefail

[[ "$RELEASE_REVISION" =~ ^[a-f0-9]{40}$ ]]
workflows=(ci.yml release-cutover.yml)
if [[ "$GITHUB_EVENT_NAME" == workflow_dispatch ]]; then
  workflows+=(container-smoke.yml)
fi

latest_run() {
  local workflow=$1 event=$2
  gh api --method GET "repos/$GITHUB_REPOSITORY/actions/workflows/$workflow/runs" \
    -f branch=main -f event="$event" -f head_sha="$RELEASE_REVISION" -f per_page=1 |
    jq -c --arg revision "$RELEASE_REVISION" --arg repository "$GITHUB_REPOSITORY" --arg event "$event" '
      if (.workflow_runs | type) != "array" then error("Missing release check results") else .workflow_runs[0] end |
      if . == null then .
      elif .head_sha != $revision or .head_branch != "main" or .event != $event or
        .head_repository.full_name != $repository then error("Unexpected release check run")
      else . end'
}

while true; do
  remote_main=$(git ls-remote --exit-code "https://github.com/$GITHUB_REPOSITORY.git" refs/heads/main)
  read -r revision _ <<< "$remote_main"
  if [[ "$revision" != "$RELEASE_REVISION" ]]; then
    echo 'A newer commit is already on main. Skipping this release.'
    exit 0
  fi

  ready=true
  container_run=''
  for workflow in "${workflows[@]}"; do
    run=$(latest_run "$workflow" push)
    if [[ "$GITHUB_EVENT_NAME" == workflow_dispatch && "$workflow" != ci.yml ]]; then
      dispatched=$(latest_run "$workflow" workflow_dispatch)
      run=$(jq -cn --argjson push "$run" --argjson dispatched "$dispatched" '
        [$push, $dispatched] | map(select(. != null)) | max_by([.created_at, .id])')
    fi
    result=$(jq -er 'if . == null or .status != "completed" then "waiting" else .conclusion end' <<< "$run")
    case "$result" in
      success)
        if [[ "$workflow" == container-smoke.yml ]]; then
          container_run=$run
        fi
        ;;
      waiting) ready=false ;;
      *)
        echo "::error::$workflow concluded $result for $RELEASE_REVISION. Production release stopped."
        exit 1
        ;;
    esac
  done
  if [[ "$ready" == true ]]; then
    if [[ -n "$container_run" ]]; then
      metadata=$(jq -er '
        [.id, .run_attempt] |
        if all(.[]; type == "number" and . > 0 and floor == .) then @tsv
        else error("Missing verified container run identity") end' <<< "$container_run")
      read -r container_id container_attempt <<< "$metadata"
      printf 'container_run_id=%s\ncontainer_run_attempt=%s\n' "$container_id" "$container_attempt" >> "$GITHUB_OUTPUT"
    fi
    echo 'current=true' >> "$GITHUB_OUTPUT"
    break
  fi
  sleep 60
done
