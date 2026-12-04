// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

const { execFile } = require('node:child_process');
const { mkdtemp, readFile, writeFile, rm } = require('node:fs/promises');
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

async function verifyDetachedSignature(content, signature,
    publicKeyPath = join(__dirname, '../trace-mappings-signing-key.asc')) {
    const publicKey = await readFile(publicKeyPath);
    requireCondition(publicKey.length > 0 && publicKey.length <= 64 * 1024,
        'Invalid trusted mappings public key');
    const directory = await mkdtemp(join(tmpdir(), 'trace-mappings-signature-'));
    const run = promisify(execFile);
    try {
        const key = join(directory, 'public.asc');
        const keyring = join(directory, 'trusted.gpg');
        const message = join(directory, 'mappings.json');
        const detached = join(directory, 'mappings.json.asc');
        await writeFile(key, publicKey);
        await writeFile(message, content);
        await writeFile(detached, signature);
        const options = { timeout: 20000, maxBuffer: 64 * 1024 };
        await run('gpg', ['--no-options', '--batch', '--homedir', directory,
            '--dearmor', '--output', keyring, key], options);
        await run('gpgv', ['--homedir', directory, '--keyring', keyring,
            detached, message], options);
    } finally {
        await rm(directory, { recursive: true, force: true });
    }
}

async function verifyMappings({ github, context, verifySignature = verifyDetachedSignature }) {
    const base = await checkHead(github, context);
    const request = context.repo;
    const head = context.payload.pull_request.head.sha;
    const { data: comparison } = await github.rest.repos.compareCommits({
        ...request, base, head, per_page: 1,
    });

    async function mappings(ref) {
        async function tree(sha) {
            const { data } = await github.rest.git.getTree({ ...request, tree_sha: sha });
            requireCondition(!data.truncated, 'GitHub returned a truncated tree');
            return data.tree;
        }
        const directory = (await tree(ref)).find(entry => entry.path === 'libdd-trace-semantics');
        if (!directory) return [];
        requireCondition(directory.type === 'tree', 'Mappings directory must be a tree');
        return tree(directory.sha);
    }

    // Inspect trees directly: compare/files responses can omit files in large PRs.
    const previous = await mappings(comparison.merge_base_commit.sha);
    const candidate = await mappings(head);
    const names = ['mappings.json', 'mappings.json.asc'];
    const entries = names.map(name => candidate.find(entry => entry.path === name));
    const unchanged = names.every((name, i) => {
        const old = previous.find(entry => entry.path === name);
        return old?.sha === entries[i]?.sha && old?.mode === entries[i]?.mode;
    });
    if (unchanged) {
        await checkHead(github, context);
        return;
    }
    requireCondition(entries[0], 'Protected mappings file was removed');
    requireCondition(entries[1], 'Mappings signature is missing');

    async function blob(entry, limit) {
        requireCondition(entry.type === 'blob' && entry.mode === '100644',
            'Mappings and signature must be regular files');
        const { data } = await github.rest.git.getBlob({ ...request, file_sha: entry.sha });
        requireCondition(data.encoding === 'base64' && data.size > 0 && data.size <= limit,
            'Unexpected mappings blob encoding or size');
        const bytes = Buffer.from(data.content, 'base64');
        requireCondition(bytes.length === data.size, 'Incomplete mappings blob');
        return bytes;
    }
    const content = await blob(entries[0], 1024 * 1024);
    const signature = await blob(entries[1], 16 * 1024);
    await checkHead(github, context);
    await verifySignature(content, signature);
    await checkHead(github, context);
}

module.exports = { verifyMappings, verifyDetachedSignature };
