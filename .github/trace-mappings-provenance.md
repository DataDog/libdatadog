# Trace mappings provenance

Changes to `libdd-trace-semantics/mappings.json` must match the exact bytes of
Semantic Core's `apm-rc-mappings.VERSION.json` in the existing private
`dd-semantic-core-prod` bucket. The guard reads the version from the proposed
mappings, validates its format, downloads that version from a fixed bucket and
key prefix, and compares SHA-256 hashes. A hash or source URL supplied by the PR
is never trusted. No signatures, signing keys, or new bucket are needed.

The workflow runs code from trusted `main`. It detects changes using Git trees,
including deletions and mode changes, and verifies the proposed merge result
without checking out or executing PR code. It rejects missing files, symlinks,
executable files, files over 1 MiB, unavailable source artifacts and hash mismatches.
It pins the event's PR head and checks the live head and current main again after
verification. Unrelated PRs skip artifact downloads and AWS authentication.

AWS access uses GitHub OIDC and the read-only
`arn:aws:iam::486234852809:role/libdatadog-semantic-core-mappings-reader` role,
restricted to libdatadog's `main` workflow context. It permits only `s3:GetObject`
on versioned APM RC mapping objects. The bucket owner and AWS account are fixed.

## Activation

Keep Semantic Core's `LIBDATADOG_MAPPINGS_ENABLED=false` until:

1. Apply the read-only role from cloud-inventory #4621. Verify this workflow can
   download an existing artifact and cannot write, list the bucket, or read other
   artifact types. Verify a PR-context OIDC token cannot assume the role; the
   trusted `pull_request_target` workflow uses the base branch context.
2. Merge Semantic Core's producer and this workflow into their default branches.
   The producer copies production-served bytes unchanged; the matching versioned
   artifact must remain available in the existing bucket.
3. Have a DataDog organization administrator install `trace-mappings-ruleset.json`
   targeting libdatadog main. It requires the workflow from `refs/heads/main`,
   preventing a PR from substituting a passing check, and requires branches to be
   up to date before merging. **The latter applies to every PR targeting main.**
   It closes the race where main changes after a successful check. Committing the
   JSON does not activate either rule. A required check name alone is insufficient.
4. Verify an authorized mappings PR passes. Verify tampering, deletion, unsafe
   modes, a PR replacing the guard, and two individually published updates whose
   merge combines into unpublished content remain unmergeable. Verify the actual
   Datadog merge path honors both rules without bypassing them. The GitHub native
   merge queue is not supported by this workflow; do not enable it without adding
   trusted `merge_group` verification and corresponding OIDC access.
5. Close pre-rollout automation PRs and reopen existing PRs if needed to trigger
   the required workflow. Enable distribution only after the above checks pass.

Disable the producer to pause new proposals; keep enforcement active.

## Trust and scope

This enforces equality with a published Semantic Core artifact, regardless of who
opens the PR. It accepts older published versions; it does not require the latest
version or prove that the PR itself was created by the pipeline. The versioned
archive is written by Semantic Core's main publication pipeline before production
promotion, so archive presence alone does not prove successful production rollout.

The trust boundary includes Semantic Core's publication credentials, artifact
bucket writers, trusted main code and repository administrators. An attacker who
can overwrite the authoritative artifact can defeat this comparison. Signing with
an independently protected key would address that additional threat; this check
intentionally relies on the existing publication path. Normal reviews still apply.

Focused local validation covers published bytes, tampering, unavailable artifacts,
unsafe file modes, version validation, races and combined merge results. The CI job
has no separate mock test harness.
