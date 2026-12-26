#!/usr/bin/env bash
# Tells whether the tests of a commit on main would repeat those of its pull request.
#
#   GH_TOKEN=... scripts/reuse-pr-tests.sh <owner/repo> <commit>
#
# Prints `skip=true` or `skip=false`; the reason goes to stderr. Every doubt means false.
set -uo pipefail

repo="$1"
commit="$2"

run_tests() {
  echo "$1; the tests run" >&2
  echo "skip=false"
  exit 0
}

read_commit() {
  gh api "repos/${repo}/commits/$1" --jq '[.commit.tree.sha, .parents[].sha] | join(" ")'
}

# The checksums change with the dependencies, but not with the version of this package.
checksums() {
  gh api -H "Accept: application/vnd.github.raw" "repos/${repo}/contents/Cargo.lock?ref=$1" | grep '^checksum'
}

info="$(read_commit "${commit}")" || run_tests "the commit cannot be read"
read -r tree base head extra <<<"${info}"
[ -n "${head}" ] && [ -z "${extra}" ] || run_tests "this is not the merge of one pull request"

info="$(read_commit "${head}")" || run_tests "the pull request cannot be read"
[ "${info%% *}" = "${tree}" ] || run_tests "main had changed since the last commit of the pull request"

# CI tests a pull request merged into main. If the branch contains main, that is the branch itself.
status="$(gh api "repos/${repo}/compare/${base}...${head}" --jq .status)" || run_tests "the branches cannot be compared"
[ "${status}" = "ahead" ] || run_tests "the pull request did not contain main"

passed="$(gh api "repos/${repo}/actions/workflows/rust.yml/runs?event=pull_request&head_sha=${head}" \
  --jq '[.workflow_runs[] | select(.conclusion == "success")] | length')" || run_tests "the runs cannot be read"
[ "${passed}" -gt 0 ] 2>/dev/null || run_tests "the tests of the pull request did not pass"

# Pull requests can use only the build caches of main, so new dependencies must be built there once.
before="$(checksums "${base}")" || run_tests "Cargo.lock cannot be read"
after="$(checksums "${commit}")" || run_tests "Cargo.lock cannot be read"
[ "${before}" = "${after}" ] || run_tests "the dependencies changed"

echo "${head} passed the same tests with the same files" >&2
echo "skip=true"
