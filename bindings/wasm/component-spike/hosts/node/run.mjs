// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Phase-0 Node spike: jco transpile -> generated ES modules -> built-in
// WebAssembly engine. Proves a WASI 0.2-line component with list<u8> payloads
// runs on stock Node with no host code beyond the shim package.
//
// Recorded findings (jco 1.42.0):
//   - transpile CLI: jco transpile <component> -o out --name spike
//     (the transpile() JS API failed inside its vendored bindgen; the CLI is
//     the reliable path)
//   - WASI imports are auto-wired to @bytecodealliance/preview2-shim subpaths
//     (cli/clocks/io/random) — no --map flags needed
//   - exports land at `probe` (named after the exported interface), with
//     camelCase functions; variant results are { tag, val } objects; u64
//     results arrive as bigint; the component imports the full wasi set
//     (cli/streams/etc.) that the wasip2 target declares, all satisfied by
//     the shim.

import { execFileSync } from 'node:child_process'
import { mkdirSync, rmSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const root = new URL('../../', import.meta.url)
const component = fileURLToPath(new URL('artifacts/spike.component.wasm', root))
const outDir = fileURLToPath(new URL('./out/', import.meta.url))

rmSync(outDir, { recursive: true, force: true })
mkdirSync(outDir, { recursive: true })
execFileSync('./node_modules/.bin/jco', ['transpile', component, '-o', outDir, '--name', 'spike'], { stdio: 'inherit' })

const spike = await import('./out/spike.js')
const probe = spike.probe ?? spike['datadog:spike/probe@0.1.0']
if (!probe) throw new Error(`no probe export; got ${Object.keys(spike).join(', ')}`)

const failures = []
/** @param {string} name @param {unknown} actual @param {unknown} expected */
function expect (name, actual, expected) {
  if (JSON.stringify(actual) === JSON.stringify(expected)) return
  failures.push(`${name}: got ${JSON.stringify(actual)}, want ${JSON.stringify(expected)}`)
}

const label = 'spike'
const body = new Uint8Array([1, 2, 3])
const echoed = probe.roundTrip({ label, body })
if (echoed?.tag === 'ok') {
  const want = [...new TextEncoder().encode(label), ...body]
  expect('round-trip', [...echoed.val], want)
} else {
  failures.push(`round-trip: unexpected outcome ${JSON.stringify(echoed)}`)
}

const empty = probe.roundTrip({ label: '', body })
if (empty?.tag !== 'error') failures.push(`empty label: expected error variant, got ${JSON.stringify(empty)}`)

const entropy = new Uint8Array(probe.entropy(32))
if (entropy.length !== 32) failures.push(`entropy length: ${entropy.length}`)
if (entropy.every(byte => byte === 0)) failures.push('entropy is all zeros; wasi:random not linked')

const clock = probe.clock()
if (!(typeof clock === 'bigint' || typeof clock === 'number') || clock <= 0) {
  failures.push(`clock: got ${typeof clock} ${String(clock)}`)
}

for (const line of failures) console.error(`FAIL ${line}`)
if (failures.length === 0) console.log('node spike PASS')
else process.exitCode = 1
