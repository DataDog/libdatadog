// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { test } = require('node:test');
const { access, writeFile } = require('node:fs/promises');
const { mappingDigest, verifyMappings, readPublishedProof } = require('./check-trace-mappings.cjs');

async function runGuard(f) {
    const digest = await mappingDigest(f);
    if (digest) await verifyMappings({ ...f, digest });
}

function fixture() {
    const content = Buffer.from('{"concepts":{"http.method":{}},"version":"v1"}\n');
    const digest = createHash('sha256').update(content).digest('hex');
    const state = {
        before: 'old-blob', after: 'new-blob', mode: '100644', proof: `${digest}\n`,
        head: 'head', requests: [], truncated: false, encoding: 'base64',
    };
    const context = {
        repo: { owner: 'DataDog', repo: 'libdatadog' }, eventName: 'pull_request_target',
        payload: { pull_request: { number: 12, head: { sha: 'head' } } }, sha: 'head',
    };
    const github = { rest: {
        pulls: { get: async () => ({ data: {
            state: 'open', head: { sha: state.head }, base: { ref: 'main', sha: 'base' },
        } }) },
        repos: {
            compareCommits: async () => ({ data: { merge_base_commit: { sha: 'ancestor' } } }),
        },
        git: {
            getTree: async ({ tree_sha }) => ({ data: {
                truncated: state.truncated,
                tree: ['head', 'ancestor'].includes(tree_sha)
                    ? [{ path: 'libdd-trace-semantics', type: 'tree', mode: '040000', sha: `${tree_sha}-crate` }]
                    : (tree_sha === 'head-crate' ? state.after : state.before) === null ? [] : [{
                        path: 'mappings.json', type: 'blob', mode: state.mode,
                        sha: tree_sha === 'head-crate' ? state.after : state.before,
                    }],
            } }),
            getBlob: async () => ({ data: {
                content: content.toString('base64'), encoding: state.encoding, size: content.length,
            } }),
        },
    } };
    const readProof = async (key) => {
        state.requests.push(key);
        return state.proof;
    };
    return { state, digest, context, github, readProof };
}

test('accepts only an exact published digest', async () => {
    const f = fixture();
    await runGuard(f);
    assert.deepEqual(f.state.requests, [f.digest]);
});

test('unrelated changes require no published proof', async () => {
    const f = fixture();
    f.state.after = f.state.before;
    assert.equal(await mappingDigest(f), undefined);
    assert.equal(f.state.requests.length, 0);
});

for (const error of ['AccessDenied', 'NoSuchKey', 'network unavailable']) {
    test(`fails closed on ${error}`, async () => {
        const f = fixture();
        f.readProof = async () => { throw new Error(error); };
        await assert.rejects(runGuard(f), new RegExp(error));
    });
}

for (const proof of ['', 'some-other-digest\n', '{"verified":true}']) {
    test(`rejects invalid proof ${JSON.stringify(proof)}`, async () => {
        const f = fixture();
        f.state.proof = proof;
        await assert.rejects(runGuard(f), /published proof/);
    });
}

test('rejects removal or renaming away of the protected file', async () => {
    const f = fixture();
    f.state.after = null;
    await assert.rejects(runGuard(f), /removed/);
});

for (const mode of ['120000', '160000', '100755']) {
    test(`rejects protected file mode ${mode}`, async () => {
        const f = fixture();
        f.state.mode = mode;
        await assert.rejects(runGuard(f), /regular file/);
    });
}

test('does not silently skip a truncated tree response', async () => {
    const f = fixture();
    f.state.truncated = true;
    await assert.rejects(runGuard(f), /truncated/);
});

test('rejects a head that changed before inspection', async () => {
    const f = fixture();
    f.state.head = 'replacement';
    await assert.rejects(runGuard(f), /head changed/);
    assert.equal(f.state.requests.length, 0);
});

test('rejects a head that changed during proof verification', async () => {
    const f = fixture();
    const readProof = f.readProof;
    f.readProof = async (...args) => { f.state.head = 'replacement'; return readProof(...args); };
    await assert.rejects(runGuard(f), /head changed/);
});

test('does not trust a merge-queue push workflow as provenance enforcement', async () => {
    const f = fixture();
    f.context.eventName = 'push';
    f.context.payload = { ref: 'refs/heads/mq-working-branch-main-123' };
    await assert.rejects(runGuard(f), /Unexpected event/);
});

test('refuses unexpected repositories and events', async () => {
    for (const field of ['repository', 'event']) {
        const f = fixture();
        if (field === 'repository') f.context.repo.owner = 'someone-else';
        else f.context.eventName = 'workflow_dispatch';
        await assert.rejects(runGuard(f), /Unexpected/);
    }
});

test('rejects a head changed between inspection and AWS authentication', async () => {
    const f = fixture();
    const digest = await mappingDigest(f);
    f.state.head = 'replacement';
    await assert.rejects(verifyMappings({ ...f, digest }), /head changed/);
    assert.equal(f.state.requests.length, 0);
});

test('reads a bounded proof using authenticated AWS CLI and cleans up', async () => {
    const { digest } = fixture();
    let output;
    const proof = await readPublishedProof(digest, async (command, args, options) => {
        output = args.at(-1);
        assert.equal(command, 'aws');
        assert.deepEqual(args.slice(0, -1), [
            's3api', 'get-object', '--bucket', 'dd-semantic-core-libdatadog-proofs',
            '--key', `sha256/${digest}`, '--range', 'bytes=0-65',
            '--expected-bucket-owner', '486234852809', '--region', 'us-east-1', '--no-cli-pager',
        ]);
        assert.equal(options.timeout, 20000);
        await writeFile(output, `${digest}\n`);
    });
    assert.equal(proof, `${digest}\n`);
    await assert.rejects(access(output), { code: 'ENOENT' });
});

test('cleans up after an authenticated proof read fails', async () => {
    let output;
    await assert.rejects(readPublishedProof(fixture().digest, async (_command, args) => {
        output = args.at(-1);
        await writeFile(output, 'partial');
        throw new Error('AccessDenied');
    }), /AccessDenied/);
    await assert.rejects(access(output), { code: 'ENOENT' });
});

test('rejects malformed digest before requesting proof', async () => {
    for (const digest of ['', '../other-key', 'A'.repeat(64), '0'.repeat(63)]) {
        await assert.rejects(readPublishedProof(digest, async () => {
            assert.fail('must not invoke AWS');
        }), /Invalid mappings digest/);
    }
});
