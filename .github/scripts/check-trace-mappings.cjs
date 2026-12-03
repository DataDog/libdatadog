// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

const { createHash } = require('node:crypto');
const { execFile } = require('node:child_process');
const { mkdtemp, readFile, rm } = require('node:fs/promises');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { promisify } = require('node:util');

function requireCondition(condition, message) {
    if (!condition) throw new Error(message);
}

async function checkHead(github, context) {
    const { owner, repo } = context.repo;
    requireCondition(owner === 'DataDog' && repo === 'libdatadog', 'Unexpected repository');
    requireCondition(context.eventName === 'pull_request_target', 'Unexpected event');
    const request = { owner, repo };
    const pull_number = context.payload.pull_request.number;
    const head = context.payload.pull_request.head.sha;
    const { data: pr } = await github.rest.pulls.get({ ...request, pull_number });
    requireCondition(pr.state === 'open' && pr.head.sha === head, 'PR head changed; rerun the guard');
    requireCondition(pr.base.ref === 'main', 'Unexpected PR base');
    return pr.base.sha;
}

async function mappingDigest({ github, context }) {
    const base = await checkHead(github, context);
    const request = context.repo;
    const head = context.payload.pull_request.head.sha;

    const { data: comparison } = await github.rest.repos.compareCommits({
        ...request, base, head, per_page: 1,
    });

    async function mapping(ref) {
        async function tree(sha) {
            const { data } = await github.rest.git.getTree({ ...request, tree_sha: sha });
            requireCondition(!data.truncated, 'GitHub returned a truncated tree');
            return data.tree;
        }
        const directory = (await tree(ref)).find(entry => entry.path === 'libdd-trace-semantics');
        if (!directory) return undefined;
        requireCondition(directory.type === 'tree', 'Mappings directory must be a tree');
        return (await tree(directory.sha)).find(entry => entry.path === 'mappings.json');
    }

    // Inspect trees directly: compare/files responses can omit files in large PRs.
    const previous = await mapping(comparison.merge_base_commit.sha);
    const candidate = await mapping(head);
    if (previous?.sha === candidate?.sha && previous?.mode === candidate?.mode) {
        await checkHead(github, context);
        return;
    }
    requireCondition(candidate, 'Protected mappings file was removed');
    requireCondition(candidate.type === 'blob' && candidate.mode === '100644',
        'Mappings must be a regular file');
    const { data: blob } = await github.rest.git.getBlob({ ...request, file_sha: candidate.sha });
    requireCondition(blob.encoding === 'base64' && blob.size <= 1024 * 1024,
        'Unexpected mappings blob encoding or size');
    const content = Buffer.from(blob.content, 'base64');
    requireCondition(content.length === blob.size, 'Incomplete mappings blob');
    await checkHead(github, context);
    return createHash('sha256').update(content).digest('hex');
}

async function readPublishedProof(digest, run = promisify(execFile)) {
    requireCondition(/^[a-f0-9]{64}$/.test(digest), 'Invalid mappings digest');
    const directory = await mkdtemp(join(tmpdir(), 'trace-mappings-proof-'));
    try {
        const output = join(directory, 'proof');
        // Read one extra byte so trailing data cannot be accepted as a valid proof.
        await run('aws', [
            's3api', 'get-object', '--bucket', 'dd-semantic-core-libdatadog-proofs',
            '--key', `sha256/${digest}`, '--range', 'bytes=0-65',
            '--expected-bucket-owner', '486234852809', '--region', 'us-east-1', '--no-cli-pager',
            output,
        ], { timeout: 20000, maxBuffer: 64 * 1024 });
        return await readFile(output, 'utf8');
    } finally {
        await rm(directory, { recursive: true, force: true });
    }
}

async function verifyMappings({ github, context, digest, readProof = readPublishedProof }) {
    requireCondition(/^[a-f0-9]{64}$/.test(digest), 'Invalid mappings digest');
    await checkHead(github, context);
    requireCondition(await readProof(digest) === `${digest}\n`,
        'No matching published proof from Semantic Core for these mappings');
    await checkHead(github, context);
}

module.exports = { mappingDigest, verifyMappings, readPublishedProof };
