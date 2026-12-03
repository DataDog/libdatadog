# Trace mappings provenance

The guard checks the exact bytes of `libdd-trace-semantics/mappings.json` against
a digest published by Semantic Core after production publication. It reads Git
trees at a pinned PR head, including deletions and file-mode changes. It never
executes PR code. Unrelated PRs pass without acquiring AWS credentials or
contacting S3.

Proof objects contain only a SHA-256 digest and newline, at
`s3://dd-semantic-core-libdatadog-proofs/sha256/<digest>`. They contain no mappings
or credentials. The bucket is private with all four Block Public Access settings
enabled. The workflow obtains a 15-minute GitHub OIDC session for
`arn:aws:iam::486234852809:role/libdatadog-trace-mappings-proof-reader`, restricted
to `s3:GetObject` on 64-character proof keys. AWS CLI signs the read, verifies the
bucket owner, and retrieves at most 66 bytes. A missing, unreadable, or mismatched
proof fails the check; there is no anonymous fallback.

## Activation prerequisites

Keep Semantic Core's `LIBDATADOG_MAPPINGS_ENABLED=false` until these are complete:

1. Apply [cloud-inventory PR #4621](https://github.com/ddoghq/cloud-inventory/pull/4621),
   which provisions the private bucket, trusted Semantic Core CI Identity, and
   read-only GitHub OIDC role. The reader reuses libdatadog's existing main-branch
   trust policy with audience `sts.amazonaws.com`; branch/fork refs are excluded.
   Have the infrastructure owner verify the effective policies and trust.
2. Update the producer in Semantic Core PR #1259 to use
   `ci-identities-ci-job-client assume-role -- <command>` for proof publication
   as `ci@ddoghq@semantic-core@trusted-jobs`. Its protected-ref registry must
   remain restricted to main. Upload to the new bucket with `If-None-Match: *`
   and no ACL. Direct GitLab web-identity authentication is not supported by
   this broker-managed role. This producer integration remains a prerequisite.
3. Verify main-pipeline creation and the guard's authenticated read, and reject
   anonymous reads, non-main identities, overwrites, deletes, and other writers.
4. After this workflow lands on libdatadog main, have a DataDog organization
   administrator install [the ruleset](trace-mappings-ruleset.json), targeting
   only libdatadog main. Use GitHub's **Require workflows to pass before merging**
   rule, sourced from this workflow on `refs/heads/main`. Requiring a check name
   alone permits another workflow to spoof that name. The JSON is an activation
   payload; committing it does not install the ruleset.
5. Verify an authorized mappings PR passes; a one-byte mutation, deletion, and a
   PR that replaces the workflow with a passing no-op must remain unmergeable.
   Reopen existing PRs if necessary to trigger the newly required workflow.
   Then enable the producer.

Verify Datadog's merge-queue path with the rule active before rollout: GitHub's
required-workflow rule also blocks direct pushes. Do not give the queue a bypass
that defeats this guard. The workflow does not use a candidate-controlled queue
push workflow as its authority. Adding GitHub's native merge queue later requires
supporting its `merge_group` event before enabling that queue.

This proves that the proposed **content** was published by the trusted producer.
It does not attest who opened the PR or prevent replay of an older published
artifact. Semantic Core reconciles immutable PRs and closes superseded ones;
normal review requirements still apply.

Test locally with `node --test .github/scripts/check-trace-mappings.test.cjs`.

References: [required workflows](https://docs.github.com/en/enterprise-cloud@latest/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets#require-workflows-to-pass-before-merging),
[ruleset workflow events](https://docs.github.com/en/enterprise-cloud@latest/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/troubleshooting-rules#supported-ruleset-workflow-events).
