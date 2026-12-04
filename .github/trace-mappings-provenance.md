# Trace mappings provenance

Changes to `libdd-trace-semantics/mappings.json` must include a detached OpenPGP
signature in `libdd-trace-semantics/mappings.json.asc`. Semantic Core signs the
exact production-published bytes with `gpg-vault`, using a dedicated,
non-exportable Vault key. Only Semantic Core's `trusted-jobs` CI identity may use
that key; its protected-ref registry must remain limited to `main`.

The guard executes trusted `main` code and reads the proposed Git trees and blobs
through GitHub's API at the event's pinned PR head. It never executes PR code.
It checks both mappings and signature changes, rejects deletions and unsafe file
modes, bounds blob sizes, and rechecks the PR head around verification.

Verification uses `gpg` and `gpgv` with an isolated temporary home and only the
public key in `.github/trace-mappings-signing-key.asc` from trusted `main`.
The PR cannot supply its own trusted key. No Vault/AWS credentials or proof-store
reads are needed. Missing keys, missing signatures and invalid signatures fail
closed. Unrelated PRs need no key or signature verification.

## Activation

Keep Semantic Core's `LIBDATADOG_MAPPINGS_ENABLED=false` until:

1. SDLC Security provisions `crypto/ci/keys/ddoghq_semantic-core_trusted-jobs_libdatadog-mappings`
   in build-stable Vault as a non-exportable RSA-4096 key, verifies the existing
   `ci-identities-crypto-sign` policy restricts access to the trusted Semantic Core
   identity. The producer uses `ci-identities-ci-job-client vault env --` to
   obtain a Vault token only for signing; it preserves legacy AWS artifact reads.
   No Emissary routing or IAM role changes are needed. Broad legacy runner
   permissions must not grant access to this key. No S3 proof infrastructure is needed.
2. Export the real public key in an authorized environment with the same identity
   metadata used by the producer:

   ```sh
   export GPG_USER_ID='Semantic Core libdatadog mappings'
   export GPG_USER_EMAIL='package@datadoghq.com'
   export GPG_USER_COMMENT=''
   gpg-vault export-public-key crypto/ci/keys/ddoghq_semantic-core_trusted-jobs_libdatadog-mappings \
     > trace-mappings-signing-key.asc
   ```

   Verify its fingerprint with the key provisioner, then add it as
   `.github/trace-mappings-signing-key.asc` through normal review. The production
   key is deliberately absent until provisioned; no test key is trusted.
3. Deploy Semantic Core's signed producer and this workflow on libdatadog main.
   Have a DataDog organization administrator install `trace-mappings-ruleset.json`
   targeting libdatadog main, using **Require workflows to pass before merging**,
   sourced from `.github/workflows/trace-mappings-provenance.yml` on
   `refs/heads/main`. Committing the JSON does not activate the rule. Requiring
   only a check name permits another workflow to spoof it.
4. Verify trusted CI can sign and untrusted jobs/legacy runner identities cannot.
   Verify an authorized PR passes; a one-byte edit, signature replacement,
   deletion, and a PR replacing the workflow or public key with its own must
   remain unmergeable. Verify the actual Datadog merge-queue path without a bypass.
   Reopen existing PRs if needed to trigger the required workflow. Close any
   unsigned pre-rollout automation PRs before enabling distribution.

Then enable the producer. Disable it to pause new proposals; keep enforcement.
GitHub's native merge queue would require `merge_group` support before activation.

## Rotation and scope

Use a new dedicated Vault key for rotation. Add its independently verified public
key to the trusted key file, switch the producer's key path, replace outstanding
PRs as needed, and remove the old public key when it should no longer be accepted.
For compromise, remove the old public key and rerun affected open PR checks;
disabling signing in Vault alone does not revoke signatures verified offline.

This verifies published content, not the identity of the PR author. Older valid
signed mappings can be replayed; freshness enforcement is outside this check.
Normal review requirements still apply.

Test with `node --test .github/scripts/check-trace-mappings.test.cjs` (GnuPG required).
