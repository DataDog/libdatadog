// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Extracts the embedded core module from a WebAssembly Component Model binary.
//
// A component's core-module section (id 1) carries one length-prefixed core module — the
// machine code the component's canonical-ABI adapters lower into. The Endive build-time
// compiler parses core modules only, so the AOT path for a component is: extract the core
// module here, compile it with the compiler CLI, and feed the machine classes to
// ComponentStore's machineFactory at instantiation.
//
// Usage: node scripts/extract-component-core.mjs <component.wasm> <core-module.wasm>

import { readFileSync, writeFileSync } from 'node:fs'

const [input, output] = process.argv.slice(2)
if (!input || !output) throw new Error('Usage: node scripts/extract-component-core.mjs <component.wasm> <core-module.wasm>')

const bytes = readFileSync(input)
if (!(bytes.subarray(0, 8).toString('hex') === '0061736d' + '0d000100')) {
  throw new Error(`Not a component binary (component version marker missing): ${input}`)
}

/** @param {number} at @returns {[number, number]} the value and the next read offset */
function leb (at) {
  let value = 0
  let shift = 0
  for (;;) {
    const byte = bytes[at++]
    value |= (byte & 0x7f) << shift
    if ((byte & 0x80) === 0) return [value >>> 0, at]
    shift += 7
  }
}

const modules = []
let at = 8 // past the magic and the version
while (at < bytes.length) {
  const id = bytes[at]
  const [size, payload] = leb(at + 1)
  const end = payload + size
  if (id === 1) {
    // The core module binary starts directly at the section payload; no inner length prefix.
    const module = bytes.subarray(payload, end)
    if (module.length !== size) throw new Error('Truncated core module section')
    modules.push(module)
  }
  at = end
}
if (modules.length === 0) throw new Error('No core module section found')
// The wasip2 target embeds the guest reactor plus small adapter modules; the reactor is the
// one the AOT compiler must see, and it is by far the largest core module.
const module = modules.reduce((largest, current) => (current.length > largest.length ? current : largest))
if (module.subarray(0, 4).toString('hex') !== '0061736d') {
  throw new Error('Extracted payload does not carry the core module magic')
}
if (modules.length > 1) {
  process.stdout.write(`Component carries ${modules.length} core modules (${modules.map(m => m.length).join(', ')} bytes); extracting the largest\n`)
}
writeFileSync(output, module)
process.stdout.write(`Extracted ${module.length} bytes of core module to ${output}\n`)
