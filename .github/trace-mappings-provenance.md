# Trace mappings provenance

The guard checks the exact bytes of `libdd-trace-semantics/mappings.json` against
a digest published by Semantic Core after production publication. It reads Git
trees at a pinned PR head, including deletions and file-mode changes. It never
executes PR code or sends a GitHub token to the proof service. Unrelated PRs pass
without contacting the proof service.

Proof objects contain only a SHA-256 digest and newline, at
`s3://dd-semantic-core/libdatadog-mappings/sha256/<digest>`. They contain no mappings
or credentials. A missing, unreadable, or mismatched proof fails the check.

## Activation prerequisites

Keep Semantic Core's `LIBDATADOG_MAPPINGS_ENABLED=false` until these are complete:

1. Configure a dedicated AWS web-identity role for proof publication. Its GitLab
   OIDC trust must match audience `sts.amazonaws.com` and subject
   `project_path:ddoghq/semantic-core:ref_type:branch:ref:main`. Verify that main is
   protected and that branch/fork pipelines cannot assume this role. Grant it
   `s3:PutObject` and the ACL permission needed by `bucket-owner-full-control`,
   restricted to `arn:aws:s3:::dd-semantic-core/libdatadog-mappings/sha256/*`.
2. Restrict that prefix in the bucket policy so other runner roles cannot write,
   overwrite, change ACLs, or delete proof objects. An allow on the new role alone
   does not remove existing write access. Permit anonymous `s3:GetObject` for
   this prefix. Have the infrastructure owner verify the effective policies.
3. Set the protected Semantic Core CI variable
   `LIBDATADOG_MAPPINGS_PROOF_ROLE_ARN`. The producer uses a separate GitLab OIDC
   token and removes inherited AWS credentials when publishing proof. Validate
   a main-pipeline proof upload and an anonymous read before enabling PRs.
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
