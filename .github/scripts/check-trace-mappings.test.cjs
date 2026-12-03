// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { test } = require('node:test');
const { verifyMappings } = require('./check-trace-mappings.cjs');

function fixture() {
    const content = Buffer.from('{"concepts":{"http.method":{}},"version":"v1"}\n');
    const digest = createHash('sha256').update(content).digest('hex');
    const state = {
        before: 'old-blob', after: 'new-blob', mode: '100644', proof: `${digest}\n`,
        status: 200, head: 'head', requests: [], truncated: false, encoding: 'base64',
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
    const fetch = async (url, options) => {
        state.requests.push({ url, options });
        return { status: state.status, text: async () => state.proof };
    };
    return { state, digest, context, github, fetch };
}

test('accepts only an exact published digest at the fixed trusted endpoint', async () => {
    const f = fixture();
    await verifyMappings(f);
    assert.equal(f.state.requests[0].url,
        `https://dd-semantic-core.s3.amazonaws.com/libdatadog-mappings/sha256/${f.digest}`);
    assert.equal(f.state.requests[0].options.redirect, 'error');
    assert.equal(f.state.requests[0].options.headers, undefined);
});

test('unrelated changes require no published proof', async () => {
    const f = fixture();
    f.state.after = f.state.before;
    await verifyMappings(f);
    assert.equal(f.state.requests.length, 0);
});

for (const status of [301, 403, 404, 500]) {
    test(`fails closed when the proof endpoint returns ${status}`, async () => {
        const f = fixture();
        f.state.status = status;
        await assert.rejects(verifyMappings(f), /published proof/);
    });
}

for (const proof of ['', 'some-other-digest\n', '{"verified":true}']) {
    test(`rejects invalid proof ${JSON.stringify(proof)}`, async () => {
        const f = fixture();
        f.state.proof = proof;
        await assert.rejects(verifyMappings(f), /published proof/);
    });
}

test('rejects removal or renaming away of the protected file', async () => {
    const f = fixture();
    f.state.after = null;
    await assert.rejects(verifyMappings(f), /removed/);
});

for (const mode of ['120000', '160000', '100755']) {
    test(`rejects protected file mode ${mode}`, async () => {
        const f = fixture();
        f.state.mode = mode;
        await assert.rejects(verifyMappings(f), /regular file/);
    });
}

test('does not silently skip a truncated tree response', async () => {
    const f = fixture();
    f.state.truncated = true;
    await assert.rejects(verifyMappings(f), /truncated/);
});

test('rejects a head that changed before inspection', async () => {
    const f = fixture();
    f.state.head = 'replacement';
    await assert.rejects(verifyMappings(f), /head changed/);
    assert.equal(f.state.requests.length, 0);
});

test('rejects a head that changed during proof verification', async () => {
    const f = fixture();
    const fetch = f.fetch;
    f.fetch = async (...args) => { f.state.head = 'replacement'; return fetch(...args); };
    await assert.rejects(verifyMappings(f), /head changed/);
});

test('does not trust a merge-queue push workflow as provenance enforcement', async () => {
    const f = fixture();
    f.context.eventName = 'push';
    f.context.payload = { ref: 'refs/heads/mq-working-branch-main-123' };
    await assert.rejects(verifyMappings(f), /Unexpected event/);
});

test('refuses unexpected repositories and events', async () => {
    for (const field of ['repository', 'event']) {
        const f = fixture();
        if (field === 'repository') f.context.repo.owner = 'someone-else';
        else f.context.eventName = 'workflow_dispatch';
        await assert.rejects(verifyMappings(f), /Unexpected/);
    }
});

test('propagates network failure rather than approving without proof', async () => {
    const f = fixture();
    f.fetch = async () => { throw new Error('network unavailable'); };
    await assert.rejects(verifyMappings(f), /network unavailable/);
});
