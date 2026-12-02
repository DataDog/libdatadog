// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

package com.datadoghq.remoteconfig.poc.component;

import io.roastedroot.typewire.runtime.Bindgen;

/**
 * Generates the typed host-side bindings for the {@code datadog:remote-config/client@0.1.0}
 * Component Model interface from the crate's {@code wit/remote-config.wit} at compile time. The
 * bindings live in this package to stay clear of the scalar-ABI host classes, which use several
 * of the same names ({@code HttpReply}, {@code Acknowledgement}, ...) by design: the shapes are
 * the migration's before and after.
 */
@Bindgen(world = "remote-config")
final class ComponentBindings {}
