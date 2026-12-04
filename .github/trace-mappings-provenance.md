# Trace mappings provenance

Changes to `libdd-trace-semantics/mappings.json` must match the exact bytes of
Semantic Core's current `prod/stable/apm-rc-mappings.json` in the existing private
`dd-semantic-core-context` bucket. The guard validates the proposed version field,
downloads a fixed bucket/key, and compares SHA-256 hashes. A hash or source URL
supplied by the PR is never trusted. No signatures, signing keys, or new bucket
are needed.

The workflow runs code from trusted `main`. It detects changes using Git trees,
including deletions and mode changes, and verifies the proposed merge result
without checking out or executing PR code. It rejects missing files, symlinks,
executable files, files over 1 MiB, unavailable source artifacts and hash mismatches.
It pins the event's PR head and checks the live head and current main again after
verification. Unrelated PRs skip artifact downloads and AWS authentication.

AWS access uses GitHub OIDC and the read-only
`arn:aws:iam::486234852809:role/libdatadog-semantic-core-mappings-reader` role,
restricted to libdatadog's `main` workflow context. It permits only `s3:GetObject`
on that single object. The bucket policy grants the same role and action on the
same object across accounts. The bucket owner is fixed to `464622532012`; the
OIDC reader role remains in `486234852809`.

## Activation

Keep Semantic Core's `LIBDATADOG_MAPPINGS_ENABLED=false` until:

1. Apply the read-only role from cloud-inventory #4621 first, then its context
   bucket policy grant. Verify this workflow can download the current object and
   cannot write, list the bucket, or read other objects. Verify a PR-context OIDC
   token cannot assume the role; the trusted `pull_request_target` workflow uses the base branch context.
2. Merge Semantic Core's producer and this workflow into their default branches.
   The producer and guard use the same current object and copy its bytes unchanged.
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

This enforces equality with the current published Semantic Core artifact at
verification time, regardless of who opens the PR. It does not prove that the PR
itself was created by the pipeline. After the source advances, older mapping PRs
fail their next check; the producer replaces superseded open PRs without rewriting
reviewed branches, including when only published metadata changes. A bucket update
does not trigger GitHub CI or invalidate an already successful check, so this is
not a guarantee of matching the latest artifact at merge time. Re-run the check
or use the replacement PR when a source update supersedes an open PR.

The trust boundary includes Semantic Core's publication credentials, artifact
bucket writers, trusted main code and repository administrators. An attacker who
can overwrite the authoritative artifact can defeat this comparison. Signing with
an independently protected key would address that additional threat; this check
intentionally relies on the existing publication path. Normal reviews still apply.

Focused local validation covers published bytes, tampering, unavailable artifacts,
unsafe file modes, version validation, races and combined merge results. The CI job
has no separate mock test harness.
