#!/bin/bash
set -euo pipefail
export FERRIS_FETCH_REF=$FERRIS_SANDBOX_REF COMMIT_SHA=FETCH_HEAD FERRIS_JOB_METADATA=off
if [[ -n ${FERRIS_SANDBOX_GIT_URL:-} ]]; then
  export FERRIS_CLONE_URL=$FERRIS_SANDBOX_GIT_URL
  unset FERRIS_GIT_USER FERRIS_GIT_TOKEN
fi
eval "$("${FERRIS_RUNNER:-ferris-runner}" prepare)"
unset FERRIS_GIT_USER FERRIS_GIT_TOKEN
touch /scratch/sandbox-ready
echo "ferris: sandbox ready, $(git rev-parse --short HEAD) in $PWD"
if [[ $# -gt 0 ]]; then
  exec "$@"
fi
trap 'exit 0' TERM
sleep infinity &
wait
