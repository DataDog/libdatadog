#!/usr/bin/env bash

# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

export UNCONFIDENCE_THRESHOLD=4.0
export MD_REPORT_ONLY_CHANGES=1
export MD_REPORT_SAMPLE_METRICS=1
export MD_FOLD_WARNINGS=1
export MD_SORT_BY_SCENARIO=1
export MD_EXCLUDE_PARAMS_FROM_REPORT="group,function,value,ci_job_date,ci_job_id,ci_pipeline_id,config"
