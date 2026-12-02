// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

import java.security.MessageDigest

plugins {
    java
}

group = "com.datadoghq.libdatadog"
version = "0.1.0"

repositories {
    mavenCentral()
}

// Classpath for the Endive build-time compiler CLI (wasm → JVM classes).
val endiveCompilerCli by configurations.creating

// The AOT input is the Java-specific artifact from scripts/build.mjs (wasm-opt -O1 keeps every
// wasm function below the JVM's 64 KiB single-method code limit, so the Endive AOT compiler
// maps each one to its own JVM method). -Pwasm=/path/to.wasm overrides it.
val aotWasm = providers.gradleProperty("wasm")
    .map { rootDir.resolve(it) }
    .orElse(rootDir.resolve("../../artifacts/remote-config-java.wasm"))

val aotSources = layout.buildDirectory.dir("generated/aot/sources")
val aotClasses = layout.buildDirectory.dir("generated/aot/classes")
val aotWasmDir = layout.buildDirectory.dir("generated/aot/wasm")

// The Component Model artifact's AOT chain (see componentAotCompile): the guest reactor's
// core module, extracted from the component by scripts/extract-component-core.mjs.
val componentCoreWasm = rootDir.resolve("../../artifacts/remote-config-component-core.wasm")
val componentAotSources = layout.buildDirectory.dir("generated/aot-component/sources")
val componentAotClasses = layout.buildDirectory.dir("generated/aot-component/classes")
val componentAotWasmDir = layout.buildDirectory.dir("generated/aot-component/wasm")

dependencies {
    // Endive 1.3.0 baseline: the same runtime version the Typewire Component Model route
    // (io.roastedroot:typewire-* 0.0.1, which declares endive 1.2.0 and tracks the 1.3.0 bump
    // in typewire PR #101) will share on one classpath. Bump verified against the scalar
    // AOT host and the conformance suite.
    implementation("run.endive:runtime:1.3.0")
    implementation("run.endive:wasi:1.3.0")

    // Component Model route (verification baseline): generated host bindings for the
    // datadog:remote-config@0.1.0 WIT world, plus the Typewire runtime they compile against.
    // Gradle resolves endive to the 1.3.0 pin above (typewire 0.0.1 declares 1.2.0), so one
    // classpath carries both the scalar AOT engine and the component bindings.
    implementation("io.roastedroot:typewire-runtime:0.0.1")
    // ComponentHost parses the wasm32-wasip2 component at load time and links its full WASI
    // import set through WasiPreview2 (the wasip2 target embeds more WASI interfaces than the
    // world names; the module's Netty dependencies are provided-scope and not needed).
    implementation("io.roastedroot:typewire-parser:0.0.1")
    implementation("io.roastedroot:typewire-wasi-p2:0.0.1")
    annotationProcessor("io.roastedroot:typewire-bindgen-processor:0.0.1")

    implementation("org.json:json:20250517")
    endiveCompilerCli("run.endive:build-time-compiler-cli-experimental:1.3.0")
}

// The @Bindgen processor reads the WIT world from a wit/ resource on the class path; the
// crate's wit/ tree (remote-config.wit plus the vendored WASI deps) is mirrored there before
// compilation so the guest and the host bindings generate from one source of truth.
val bindgenWit = layout.buildDirectory.dir("bindgen-wit")
val copyWitForBindgen by tasks.registering(Copy::class) {
    from(rootDir.resolve("../../wit"))
    into(bindgenWit.map { it.dir("wit") })
}

sourceSets {
    main {
        // The generated RemoteConfig wrapper compiles with the main sources; the emitted machine
        // classes and the stripped .meta wasm load from the classpath.
        java.srcDir(aotSources)
        resources.srcDir(aotClasses)
        resources.srcDir(aotWasmDir)
        // The component AOT chain (see componentAotCompile): same shape, second artifact.
        java.srcDir(componentAotSources)
        resources.srcDir(componentAotClasses)
        resources.srcDir(componentAotWasmDir)
    }
}

// Gradle itself runs on a modern JDK (17+); all Java compilation targets Java 11 bytecode.
tasks.withType<JavaCompile>().configureEach {
    options.release.set(11)
}

// Ahead-of-time compile the reactor with the Endive build-time compiler CLI: every wasm function
// body becomes JVM bytecode, the stripped module structure is kept in a RemoteConfig.meta wasm,
// and a CompiledModule wrapper source is generated for the main source set.
val aotCompile by tasks.registering(JavaExec::class) {
    group = "build"
    classpath = endiveCompilerCli
    mainClass.set("run.endive.experimental.compiler.cli.Cli")
    argumentProviders.add(CommandLineArgumentProvider {
        listOf(
            aotWasm.get().toString(),
            "--prefix", "com.datadoghq.remoteconfig.poc.RemoteConfig",
            "--source-dir", aotSources.get().toString(),
            "--class-dir", aotClasses.get().toString(),
            "--wasm-dir", aotWasmDir.get().toString()
        )
    })
    inputs.file(aotWasm)
    outputs.dirs(aotSources, aotClasses, aotWasmDir)
}

// Ahead-of-time compile the component reactor's core module with the Endive build-time
// compiler: method splitting keeps oversized functions AOT-compiled instead of falling back
// to the interpreter — the wasip2 reactor has four such functions today — and the interpreter
// fallback is a hard error so a silent demotion cannot ship.
val componentAotCompile by tasks.registering(JavaExec::class) {
    group = "build"
    classpath = endiveCompilerCli
    mainClass.set("run.endive.experimental.compiler.cli.Cli")
    argumentProviders.add(CommandLineArgumentProvider {
        listOf(
            componentCoreWasm.toString(),
            "--prefix", "com.datadoghq.remoteconfig.poc.component.RemoteConfigComponent",
            "--source-dir", componentAotSources.get().toString(),
            "--class-dir", componentAotClasses.get().toString(),
            "--wasm-dir", componentAotWasmDir.get().toString(),
            "--interpreter-fallback", "FAIL",
            "--method-splitting"
        )
    })
    inputs.file(componentCoreWasm)
    outputs.dirs(componentAotSources, componentAotClasses, componentAotWasmDir)
}

tasks.named<JavaCompile>("compileJava") {
    dependsOn(aotCompile, componentAotCompile, copyWitForBindgen)
    // The generated wrapper references the machine class constructor.
    classpath += files(aotClasses)
    // The component AOT wrapper references its machine classes too.
    classpath += files(componentAotClasses)
    // The WIT resource for the @Bindgen processor (see copyWitForBindgen).
    classpath += files(bindgenWit)
}

tasks.named("processResources") {
    // The machine classes and .meta wasm come from aotCompile via the source set resources.
    dependsOn(aotCompile)
    dependsOn(componentAotCompile)
}

// A self-contained jar so the conformance runner can spawn
// `java -jar hosts/java/build/libs/remote-config-host.jar <wasm> <url> <scenario>`.
val fatJar = tasks.register<Jar>("fatJar") {
    archiveFileName.set("remote-config-host.jar")
    duplicatesStrategy = DuplicatesStrategy.EXCLUDE
    manifest {
        attributes("Main-Class" to "com.datadoghq.remoteconfig.poc.Main")
    }
    from(sourceSets.main.get().output)
    from(aotClasses)
    from(aotWasmDir)
    from(componentAotClasses)
    from(componentAotWasmDir)
    dependsOn(aotCompile)
    dependsOn(componentAotCompile)
    dependsOn(configurations.runtimeClasspath)
    doFirst {
        // Stamp the executed jar with the identity of the wasm it embeds.
        val digest = MessageDigest.getInstance("SHA-256")
        aotWasm.get().inputStream().use { input ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
                val read = input.read(buffer)
                if (read < 0) break
                digest.update(buffer, 0, read)
            }
        }
        manifest.attributes(
            "Wasm-Sha256" to digest.digest().joinToString("") { byte -> "%02x".format(byte) })
    }
    from({
        configurations.runtimeClasspath.get()
            .filter { it.name.endsWith(".jar") }
            .map { zipTree(it) }
    }) {
        exclude("module-info.class", "META-INF/LICENSE*", "META-INF/NOTICE*", "META-INF/versions/**/module-info.class")
    }
}

tasks.build {
    dependsOn(fatJar)
}
