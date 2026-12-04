// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { mkdtempSync, readFileSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { after, test } = require('node:test');
const { verifyMappings, verifyDetachedSignature } = require('./check-trace-mappings.cjs');

const directory = mkdtempSync(join(tmpdir(), 'trace-mappings-test-'));
after(() => rmSync(directory, { recursive: true, force: true }));
const gpg = (...args) => execFileSync('gpg', [
    '--batch', '--no-options', '--homedir', directory, '--pinentry-mode', 'loopback',
    '--passphrase', '', ...args,
], { stdio: ['ignore', 'pipe', 'pipe'] });
gpg('--quick-generate-key', 'Mappings test <test@example.invalid>', 'rsa2048', 'sign', '0');
const publicKey = join(directory, 'public.asc');
writeFileSync(publicKey, gpg('--armor', '--export'));
const content = Buffer.from('{"concepts":{"http.method":{}},"version":"v1"}\n');
const mappingPath = join(directory, 'mappings.json');
writeFileSync(mappingPath, content);
const signature = gpg('--armor', '--detach-sign', '--output', '-', mappingPath);

function fixture() {
    const state = {
        before: 'old-blob', after: 'new-blob', mode: '100644',
        beforeSignature: undefined, signature: 'signature-blob', signatureMode: '100644',
        content, signatureContent: signature, head: 'head', truncated: false, encoding: 'base64',
    };
    const context = {
        repo: { owner: 'DataDog', repo: 'libdatadog' }, eventName: 'pull_request_target',
        payload: { pull_request: { number: 12, head: { sha: 'head' } } },
    };
    const github = { rest: {
        pulls: { get: async () => ({ data: {
            state: 'open', head: { sha: state.head }, base: { ref: 'main', sha: 'base' },
        } }) },
        repos: { compareCommits: async () => ({ data: {
            merge_base_commit: { sha: 'ancestor' },
        } }) },
        git: {
            getTree: async ({ tree_sha }) => {
                if (['head', 'ancestor'].includes(tree_sha)) return { data: {
                    truncated: state.truncated,
                    tree: [{ path: 'libdd-trace-semantics', type: 'tree', sha: `${tree_sha}-crate` }],
                } };
                const candidate = tree_sha === 'head-crate';
                const mapping = candidate ? state.after : state.before;
                const sig = candidate ? state.signature : state.beforeSignature;
                return { data: { truncated: state.truncated, tree: [
                    ...(mapping ? [{ path: 'mappings.json', type: 'blob', mode: state.mode, sha: mapping }] : []),
                    ...(sig ? [{ path: 'mappings.json.asc', type: 'blob', mode: state.signatureMode, sha: sig }] : []),
                ] } };
            },
            getBlob: async ({ file_sha }) => {
                const bytes = file_sha === state.signature ? state.signatureContent : state.content;
                return { data: {
                    encoding: state.encoding, size: bytes.length, content: bytes.toString('base64'),
                } };
            },
        },
    } };
    return { state, context, github,
        verifySignature: (bytes, sig) => verifyDetachedSignature(bytes, sig, publicKey) };
}

test('accepts exact mappings bytes signed by the trusted key', async () => {
    await verifyMappings(fixture());
});

test('unrelated PRs need no signature or public key', async () => {
    const f = fixture();
    f.state.after = f.state.before;
    f.state.signature = undefined;
    f.verifySignature = () => assert.fail('must not verify unrelated changes');
    await verifyMappings(f);
});

test('rejects a one-byte mapping edit after signing', async () => {
    const f = fixture();
    f.state.content = Buffer.concat([content, Buffer.from(' ')]);
    await assert.rejects(verifyMappings(f));
});

test('rejects a missing detached signature', async () => {
    const f = fixture();
    f.state.signature = undefined;
    await assert.rejects(verifyMappings(f), /signature.*missing/i);
});

test('verifies signature-only changes', async () => {
    const f = fixture();
    f.state.after = f.state.before;
    f.state.beforeSignature = 'previous-signature';
    f.state.signatureContent = Buffer.from('forged');
    await assert.rejects(verifyMappings(f));
});

test('rejects removal of an existing signature', async () => {
    const f = fixture();
    f.state.after = f.state.before;
    f.state.beforeSignature = 'previous-signature';
    f.state.signature = undefined;
    await assert.rejects(verifyMappings(f), /signature.*missing/i);
});

test('rejects mappings deletion', async () => {
    const f = fixture();
    f.state.after = undefined;
    await assert.rejects(verifyMappings(f), /removed/);
});

for (const mode of ['120000', '160000', '100755']) {
    test(`rejects mapping mode ${mode}`, async () => {
        const f = fixture();
        f.state.mode = mode;
        await assert.rejects(verifyMappings(f), /regular file/);
    });
    test(`rejects signature mode ${mode}`, async () => {
        const f = fixture();
        f.state.signatureMode = mode;
        await assert.rejects(verifyMappings(f), /regular file/);
    });
}

for (const field of ['truncated', 'encoding', 'head', 'content', 'signatureContent']) {
    test(`rejects unsafe GitHub response: ${field}`, async () => {
        const f = fixture();
        f.state[field] = { truncated: true, encoding: 'utf8', head: 'replacement',
            content: Buffer.alloc(1024 * 1024 + 1), signatureContent: Buffer.alloc(16 * 1024 + 1) }[field];
        await assert.rejects(verifyMappings(f));
    });
}

test('rejects a head changed during signature verification', async () => {
    const f = fixture();
    const verify = f.verifySignature;
    f.verifySignature = async (...args) => {
        await verify(...args);
        f.state.head = 'replacement';
    };
    await assert.rejects(verifyMappings(f), /head changed/);
});

for (const eventName of ['push', 'pull_request', 'workflow_dispatch']) {
    test(`refuses event ${eventName}`, async () => {
        const f = fixture();
        f.context.eventName = eventName;
        await assert.rejects(verifyMappings(f), /Unexpected event/);
    });
}

test('refuses another repository', async () => {
    const f = fixture();
    f.context.repo.owner = 'someone-else';
    await assert.rejects(verifyMappings(f), /Unexpected repository/);
});

test('fails closed when no trusted production public key has been provisioned', async () => {
    await assert.rejects(verifyDetachedSignature(content, signature, join(directory, 'missing.asc')));
});

test('rejects a signature from a different key', async () => {
    gpg('--quick-generate-key', 'Wrong key <wrong@example.invalid>', 'rsa2048', 'sign', '0');
    const wrongSignature = gpg('--local-user', 'wrong@example.invalid', '--armor',
        '--detach-sign', '--output', '-', mappingPath);
    await assert.rejects(verifyDetachedSignature(content, wrongSignature, publicKey));
});
