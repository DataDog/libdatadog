// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

const { createHash } = require('node:crypto');

function requireCondition(condition, message) {
    if (!condition) throw new Error(message);
}

async function verifyMappings({ github, context, fetch = globalThis.fetch }) {
    const { owner, repo } = context.repo;
    requireCondition(owner === 'DataDog' && repo === 'libdatadog', 'Unexpected repository');
    requireCondition(context.eventName === 'pull_request_target', 'Unexpected event');
    const request = { owner, repo };
    const pull_number = context.payload.pull_request.number;
    const head = context.payload.pull_request.head.sha;
    async function checkHead() {
        const { data: pr } = await github.rest.pulls.get({ ...request, pull_number });
        requireCondition(pr.state === 'open' && pr.head.sha === head, 'PR head changed; rerun the guard');
        requireCondition(pr.base.ref === 'main', 'Unexpected PR base');
        return pr.base.sha;
    }
    const base = await checkHead();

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
        await checkHead();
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
    const digest = createHash('sha256').update(content).digest('hex');
    const url = `https://dd-semantic-core.s3.amazonaws.com/libdatadog-mappings/sha256/${digest}`;
    // This request is unauthenticated; never forward the GitHub token to S3.
    const response = await fetch(url, { redirect: 'error', signal: AbortSignal.timeout(15000) });
    requireCondition(response.status === 200 && await response.text() === `${digest}\n`,
        'No matching published proof from Semantic Core for these mappings');
    await checkHead();
}

module.exports = { verifyMappings };
