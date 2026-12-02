// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('../', import.meta.url))
const toolchain = readFileSync(`${root}/rust-toolchain.toml`, 'utf8').match(/^channel = "([^"]+)"/m)[1]
const rustc = execFileSync('rustup', ['which', '--toolchain', toolchain, 'rustc'], { encoding: 'utf8' }).trim()
const env = { ...process.env, RUSTC: rustc }
const llvmBin = process.env.LLVM_BIN ?? (process.platform === 'darwin'
  ? `${process.arch === 'arm64' ? '/opt/homebrew' : '/usr/local'}/opt/llvm/bin/`
  : '')
env.CC_wasm32_wasip1 ??= `${llvmBin}clang`
env.AR_wasm32_wasip1 ??= `${llvmBin}llvm-ar`
// The Component Model artifact builds for wasm32-wasip2 with the same LLVM tools, which the
// TUF cryptography dependency needs to build ring for that target.
env.CC_wasm32_wasip2 ??= `${llvmBin}clang`
env.AR_wasm32_wasip2 ??= `${llvmBin}llvm-ar`
const wasmOpt = process.env.WASM_OPT ?? 'wasm-opt'
const optimizerVersion = execFileSync(wasmOpt, ['--version'], { encoding: 'utf8' }).trim()
if (!/^wasm-opt version 133\b/.test(optimizerVersion)) throw new Error('Binaryen wasm-opt version 133 is required')
const wasmTools = process.env.WASM_TOOLS ?? 'wasm-tools'
const wasmToolsVersion = execFileSync(wasmTools, ['--version'], { encoding: 'utf8' }).trim()
if (!/^wasm-tools 1\.258\.0\b/.test(wasmToolsVersion)) throw new Error('wasm-tools version 1.258.0 is required')
execFileSync(process.execPath, ['scripts/generate.mjs'], { cwd: root, stdio: 'inherit' })
execFileSync('rustup', ['run', toolchain, 'cargo', 'build', '--target', 'wasm32-wasip1', '--release', '--locked'], {
  cwd: root, env, stdio: 'inherit'
})
// The Component Model artifact: wasm32-wasip2 emits a component directly (no adapter or
// componentization step), exporting datadog:remote-config/client@0.1.0 behind the
// `component` feature. No Binaryen pass: wasm-opt's component support is weaker than its
// core-module support, and the release profile already optimizes for size.
execFileSync('rustup', ['run', toolchain, 'cargo', 'build', '--target', 'wasm32-wasip2', '--release', '--locked', '--features', 'component'], {
  cwd: root, env, stdio: 'inherit'
})
// Metadata resolves with the component feature so the license list covers the union of the
// scalar (wasm32-wasip1) and Component Model (wasm32-wasip2) artifacts.
const metadata = JSON.parse(execFileSync('rustup', ['run', toolchain, 'cargo', 'metadata', '--locked', '--format-version', '1', '--features', 'component'], {
  cwd: root, env, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024
}))
const licenses = metadata.packages.filter(entry => entry.source).map(entry =>
  [entry.name, entry.version, entry.license, entry.repository ?? ''].map(value => JSON.stringify(value ?? '')).join(',')
).sort()
writeFileSync(`${root}/LICENSE-3rdparty.csv`, 'name,version,license,repository\n' + licenses.join('\n') + '\n')
mkdirSync(`${root}/artifacts`, { recursive: true })
const source = `${root}/target/wasm32-wasip1/release/libdd_remote_config_wasm_poc.wasm`
const artifact = `${root}/artifacts/remote-config.wasm`
// Node and Wasmtime run the wasm as-is, so their artifact only needs the smallest binary.
execFileSync(wasmOpt, [source, '-Oz', '--converge', '--enable-mutable-globals',
  '--enable-nontrapping-float-to-int', '--enable-bulk-memory', '--enable-sign-ext',
  '--enable-reference-types', '--enable-multivalue', '--disable-gc', '-o', artifact], { stdio: 'inherit' })
// The Endive AOT compiler maps every wasm function to one JVM method, and wasm-opt's
// -Oz/--converge inlining grows a function past the JVM's 64 KiB method limit, which would
// silently push it to the interpreter. The Java artifact uses -O1, which keeps every
// function small enough for one JVM method.
const javaArtifact = `${root}/artifacts/remote-config-java.wasm`
execFileSync(wasmOpt, [source, '-O1', '--enable-mutable-globals',
  '--enable-nontrapping-float-to-int', '--enable-bulk-memory', '--enable-sign-ext',
  '--enable-reference-types', '--enable-multivalue', '--disable-gc', '-o', javaArtifact], { stdio: 'inherit' })
const componentArtifact = `${root}/artifacts/remote-config.component.wasm`
execFileSync('cp', [`${root}/target/wasm32-wasip2/release/libdd_remote_config_wasm_poc.wasm`, componentArtifact])
// The import check: the component must export the client interface and import WASI only.
// wasm-tools is required, not optional: the check is the gate on the component artifact.
{
  const componentWit = execFileSync(wasmTools, ['component', 'wit', componentArtifact], { encoding: 'utf8' })
  if (!/^  export datadog:remote-config\/client@0\.1\.0;$/m.test(componentWit)) {
    throw new Error('Component artifact does not export datadog:remote-config/client@0.1.0')
  }
  for (const match of componentWit.matchAll(/^  import (?!wasi:)(.+);$/gm)) {
    throw new Error(`Component artifact imports ${match[1]}`)
  }
}
// Extract the guest reactor's embedded core module: the Endive build-time compiler parses
// core modules only, so the component's AOT path runs over this extraction (the wasip2
// target also embeds small adapter modules; the reactor is by far the largest).
const componentCore = `${root}/artifacts/remote-config-component-core.wasm`
execFileSync(process.execPath, ['scripts/extract-component-core.mjs', componentArtifact, componentCore], { stdio: 'inherit' })
const bytes = readFileSync(artifact)
const componentBytes = readFileSync(componentArtifact)
const manifest = {
  abiVersion: JSON.parse(readFileSync(`${root}/abi.json`)).version,
  worldVersion: 'datadog:remote-config@0.1.0',
  sourceBase: execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root, encoding: 'utf8' }).trim(),
  target: 'wasm32-wasip1',
  rustToolchain: toolchain,
  optimizer: optimizerVersion,
  sha256: createHash('sha256').update(bytes).digest('hex'),
  bytes: bytes.length,
  component: {
    target: 'wasm32-wasip2',
    sha256: createHash('sha256').update(componentBytes).digest('hex'),
    bytes: componentBytes.length,
    // The embedded core module the AOT path compiles; its hash pairs the artifact with its
    // machine classes (see hosts/java's componentAotCompile task).
    coreSha256: createHash('sha256').update(readFileSync(componentCore)).digest('hex')
  }
}
writeFileSync(`${root}/artifacts/manifest.json`, JSON.stringify(manifest, null, 2) + '\n')
process.stdout.write(`Shared artifact: ${manifest.sha256} (${manifest.bytes} bytes)\n`)
const javaBytes = readFileSync(javaArtifact)
process.stdout.write(`Java AOT artifact: ${createHash('sha256').update(javaBytes).digest('hex')} (${javaBytes.length} bytes)\n`)
process.stdout.write(`Component artifact: ${manifest.component.sha256} (${manifest.component.bytes} bytes)\n`)
process.stdout.write(`Component core module: ${manifest.component.coreSha256}\n`)
execFileSync('dotnet', ['build', 'hosts/dotnet/RemoteConfigPoc.csproj', '-c', 'Release', '--nologo', '-p:RestoreLockedMode=true'], {
  cwd: root, stdio: 'inherit'
})
// The Java host AOT-compiles the final artifact into JVM bytecode at build time.
execFileSync('./gradlew', ['-q', '--no-daemon', 'build'], { cwd: `${root}/hosts/java`, stdio: 'inherit' })
