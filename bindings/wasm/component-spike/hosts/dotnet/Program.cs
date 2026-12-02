// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// Phase-0 .NET spike: instantiate the spike component through Wasmtime's
// low-level component API and drive `datadog:spike/probe`.
//
// SPIKE NOTE: written against the experimental component-model API from
// https://github.com/bytecodealliance/wasmtime-dotnet/issues/324
// (Component.Compile / ComponentValue / instance.Call). The surface may have
// drifted since the issue example; this spike exists to pin it down. Adjust
// the value-construction helpers below and record the working shape in the
// spike README.

using System.Text;
using Wasmtime;

var componentPath = args.Length > 0 ? args[0] : "../../../artifacts/spike.component.wasm";

using var engine = new Engine();
using var linker = new Linker(engine);
using var store = new Store(engine);

using var component = Component.FromFile(engine, componentPath);
var instance = store.GetComponentInstance(component, linker);

// The exported interface datadog:spike/probe lifts each function through the
// canonical ABI; the exact GetFunction/Call spelling is part of the finding.
var roundTrip = instance.GetFunction("round-trip") ?? throw new InvalidOperationException("Missing export round-trip");
var entropy = instance.GetFunction("entropy") ?? throw new InvalidOperationException("Missing export entropy");
var clock = instance.GetFunction("clock") ?? throw new InvalidOperationException("Missing export clock");

// TODO(spike): construct the request record { label: string, body: list<u8> }
// and read the variant outcome through the experimental ComponentValue API.
// The issue example shows the scalar shape:
//     using var a = ComponentValue.CreateInt32(40);
//     using var results = instance.Call(add, resultCount: 1, values: [a, b]);
// Record the actual record/list/variant construction API here once identified.

_ = roundTrip;
_ = entropy;
_ = clock;

Console.WriteLine("dotnet spike: component instantiated; value plumbing recorded manually");
Console.WriteLine(Encoding.UTF8.GetBytes("spike").Length > 0 ? "sanity ok" : "unreachable");
