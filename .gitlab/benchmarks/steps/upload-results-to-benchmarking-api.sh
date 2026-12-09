#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

PROJECT=libdatadog

# Result dirs upload independently; a failed upload still fails the job.
UPLOAD_PARALLELISM="${UPLOAD_PARALLELISM:-8}"

set -ex

function upload_results_to_api() {
  set -ex

  local PREFIX=$1
  local BASELINE_PREFIX=$2
  local CONVERTED_JSON="$PREFIX.converted.json"
  local BP_API_UPLOADED_JSON="$PREFIX.bp-api-uploaded.json"

  if [ ! -f "$CONVERTED_JSON" ]; then
    echo "FAIL! ${CONVERTED_JSON} was not found, uploading failed!"
    return
  fi
  
  # Exclude unneeded metrics
  #if [ -n '$KEEP_METRICS' ]; then
  #  benchmark_analyzer filter_metrics \
  #    --keepmetrics='$KEEP_METRICS' \
  #    --outpath="$BP_API_UPLOADED_JSON" "$CONVERTED_JSON"
  #else
  cp "$CONVERTED_JSON" "$BP_API_UPLOADED_JSON"
  #fi

  # Replace -- with / to improve display in BP UI.
  # k6 can't use / in scenario names, so we need to do this trick here.
  sed -i "s#--#/#g" "$BP_API_UPLOADED_JSON"

  # Find baseline commit sha and pipeline id from baseline JSON file
  if [ -f "${BASELINE_PREFIX}.converted.json" ]; then
    BASELINE_COMMIT_SHA=$(cat "${BASELINE_PREFIX}.converted.json" | jq -c '.benchmarks[0].parameters.git_commit_sha' | tr -d '''"' )
    BASELINE_CI_PIPELINE_ID=$(cat "${BASELINE_PREFIX}.converted.json" | jq -c '.benchmarks[0].parameters.ci_pipeline_id' | tr -d '''"' )
  fi

  # Upload to BP API
  STATUSCODE=$(curl --retry 3 --retry-max-time 60 -s --output /dev/stderr --write-out "%{http_code}" --form file=@"$BP_API_UPLOADED_JSON" "https://benchmarking-service.us1.prod.dog/benchmarks/upload/$PROJECT?baseline_commit_sha=$BASELINE_COMMIT_SHA&baseline_ci_pipeline_id=$BASELINE_CI_PIPELINE_ID")
  if test $STATUSCODE -ne 200; then
    echo "ERROR! Failed uploading $BP_API_UPLOADED_JSON to Benchmarking Platform service!" >&2
    exit 1
  else
    echo "SUCCESS! Uploaded $BP_API_UPLOADED_JSON to Benchmarking Platform service!"
  fi
}

cd "$ARTIFACTS_DIR"
upload_failures=0
pids=()
for fcandidate in candidate/**/*.converted.json; do
    # If no file exists, this check prevents trying to upload "candidate-*.converted.json" -- file that can't exist too!
    [ -e "$fcandidate" ] || continue

    fcandidate=$(echo "$fcandidate" | sed "s#$ARTIFACTS_DIR/##g" | sed "s#\\.converted\\.json##g")
    fbaseline=$(echo "$fcandidate" | sed "s#candidate#baseline#g")

    (
      if [[ -f "$fbaseline.converted.json" ]]; then
        upload_results_to_api "$fbaseline" ""
        upload_results_to_api "$fcandidate" "$fbaseline"
      else
        upload_results_to_api "$fcandidate" ""
      fi
    ) &

    # Wait on the oldest launched pid rather than counting jobs: jobs -rp only
    # lists running jobs, so statuses are lost when several uploads finish
    # between a count and a wait -n.
    pids+=($!)
    if (( ${#pids[@]} >= UPLOAD_PARALLELISM )); then
      wait "${pids[0]}" || upload_failures=$((upload_failures + 1))
      pids=("${pids[@]:1}")
    fi
done

for pid in "${pids[@]}"; do
  wait "$pid" || upload_failures=$((upload_failures + 1))
done

if (( upload_failures > 0 )); then
  echo "ERROR! ${upload_failures} benchmark upload(s) failed." >&2
  exit 1
fi

for fcandidate in candidate*.bp-api-uploaded.json; do
  [ -e "$fcandidate" ] || continue

  CANDIDATE_COMMIT_SHA=$(cat "$fcandidate" | jq -c '.benchmarks[0].parameters.git_commit_sha' | tr -d '''"' )
  CANDIDATE_CI_PIPELINE_ID=$(cat "$fcandidate" | jq -c '.benchmarks[0].parameters.ci_pipeline_id' | tr -d '''"' )
  
  echo ""
  echo "------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------"
  echo ""
  echo ""
  echo "See the results in BP UI: https://benchmarking.us1.prod.dog/benchmarks?benchmarkGroupPipelineId=$CANDIDATE_CI_PIPELINE_ID&benchmarkGroupSha=$CANDIDATE_COMMIT_SHA"
  echo ""
  echo ""
  echo "------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------"
  echo ""
  
  break
done
