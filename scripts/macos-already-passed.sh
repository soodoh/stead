#!/usr/bin/env bash
# Whether CI can leave macOS out for a PR because it already passed on an earlier head of the PR, and
# only clean merges of the base came after that head. ci.yml's scope job runs this on the PR's merge
# commit, whose first parent is the base and whose second is the PR's head, with the whole history.
#
# Exit 0 means macOS needn't run. It needs all of this:
#   - CI's macOS job passed in the PR's own run of an earlier head along the head's first-parent chain,
#     and didn't fail on a head after that one, in that run or in one by hand. A job that neither
#     passed nor failed is passed over.
#   - Every commit since that head is a clean merge of the base.
#   - No commit that the base has and that head lacks touches one of the OS-dependent paths.
# Any other exit, including a failed git or API call, means macOS runs.
#
# Usage: GITHUB_REPOSITORY=<owner>/<name> bash scripts/macos-already-passed.sh <os_path>...
# It reads the Actions API with `gh`, which needs `actions: read`.
set -euo pipefail

# The test job's timeout-minutes in ci.yml. GitHub reports a job that hit it as cancelled.
TIME_LIMIT_MINUTES=30
# More base updates in a row than this aren't worth reading.
MAX_HEADS=30

run_macos() {
	echo "macOS runs: $1"
	exit 1
}

# Prints what CI's macOS job last said about a head: passed, failed or none. The callers of a function
# turn `set -e` off inside it, so each command reports its own failure.
verdict() {
	local listing runs run event jobs job_listings=''
	listing=$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?head_sha=$1&per_page=100") || return 1
	runs=$(jq -er '
		if .total_count > (.workflow_runs | length) then error("too many runs")
		else [.workflow_runs[] | "\(.id):\(.event)"] | join(" ") end' <<< "$listing") || return 1
	for run in $runs; do
		event=${run#*:}
		# Every attempt, as a re-run keeps the run's ID. This includes this run's earlier attempts.
		jobs=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/${run%:*}/jobs?filter=all&per_page=100") || return 1
		jobs=$(jq -ec --arg event "$event" '. + {event: $event}' <<< "$jobs") || return 1
		job_listings+=$jobs
	done
	# A job that ran out of time, or had a failed step, failed even though it was cancelled. About a
	# minute short of the limit counts, as the API rounds the times.
	jq -ers --argjson limit $(((TIME_LIMIT_MINUTES - 1) * 60)) '
		[
			.[]
			| .event as $event
			| if .total_count > (.jobs | length) then error("too many jobs") else .jobs[] end
			| select(.name == "Test (macos-latest)")
			| {
					at: (.completed_at // .started_at),
					verdict: (
						# A run by hand tests the head without the base, so its pass is not one of the PR.
						if .conclusion == "success" then
							if $event == "pull_request" then "passed" else "none" end
						elif .conclusion == "skipped" then "none"
						elif .conclusion == "cancelled" or .conclusion == null then
							if any(.steps[]; .conclusion == "failure")
								or ((.runner_name // "") != ""
									and ((.completed_at // (now | todate)) | fromdate) - (.started_at | fromdate) >= $limit)
							then "failed" else "none" end
						else "failed" end
					)
				}
			| select(.verdict != "none")
		]
		| sort_by(.at) | last | .verdict // "none"' <<< "$job_listings" || return 1
}

(($# > 0)) || run_macos "no OS-dependent paths were given"
base=$(git rev-parse --verify --quiet 'HEAD^1') || run_macos "HEAD has no parent"
head=$(git rev-parse --verify --quiet 'HEAD^2') || run_macos "HEAD isn't a PR's merge commit"

# Walk back from the head to the last one that macOS passed.
passed=''
commit=$head
for ((i = 0; i < MAX_HEADS; i++)); do
	result=$(verdict "$commit") || run_macos "couldn't read the CI runs of $commit"
	[[ $result != failed ]] || run_macos "macOS failed on $commit"
	# A pass of the head itself isn't an earlier one.
	if [[ $result == passed && $commit != "$head" ]]; then
		passed=$commit
		break
	fi
	parents=$(git rev-list --parents -n 1 "$commit") || run_macos "couldn't read $commit"
	read -r _ first_parent merged_parent extra_parents <<< "$parents"
	[[ -n $merged_parent && -z $extra_parents ]] ||
		run_macos "$commit, made since macOS last passed, isn't a merge of the base"
	git merge-base --is-ancestor "$merged_parent" "$base" ||
		run_macos "$commit merges a commit that isn't on the base"
	# merge-tree fails on a conflict.
	merged_tree=$(git merge-tree --write-tree "$first_parent" "$merged_parent") ||
		run_macos "$commit isn't a clean merge"
	tree=$(git rev-parse "$commit^{tree}") || run_macos "couldn't read $commit"
	[[ $tree == "$merged_tree" ]] || run_macos "$commit isn't a clean merge"
	commit=$first_parent
done
[[ -n $passed ]] || run_macos "macOS didn't pass on the last $MAX_HEADS heads"

# macOS tested that head merged with some commit of the base, which the API doesn't give. Every commit
# the head lacks is at least what the base gained since. Each is looked at, not only the difference
# between the ends, as a change that was later undone may have been in the tested commit.
gained=$(git rev-list --full-history "$passed..$base" -- "$@") ||
	run_macos "couldn't read what the base gained since $passed"
[[ -z $gained ]] ||
	run_macos "the base gained changes to OS-dependent code since macOS passed on $passed"
echo "macOS needn't run: macOS passed on $passed, and only clean merges of the base came after it"
