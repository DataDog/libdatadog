// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

package com.datadoghq.spike;

// Phase-0 Java spike, dynamic route. WasiPreview2.instantiate satisfies
// whatever WASI imports the component declares (the full wasi:cli/io set the
// wasm32-wasip2 target embeds), so no generated bindings and no authoring
// world are needed for this check. Exports are called through the untyped
// ComponentFunction path with canonical-ABI Java values:
//
//   record  -> Map<String, Object> (field label -> value)
//   variant -> VariantValue.of(label, payload), results as VariantValue
//   list<u8> -> ByteList.of(byte[]), lifted results as ByteList
//   u64     -> BigInteger, u32 -> Integer/Long per magnitude
//
// API names verified against endive-cm source: ComponentParser.builder()
// .build().parse(Supplier<InputStream>), WasiPreview2.builder().build(),
// wasi.instantiate(new ComponentStore(), component).instance().export(name)
// .apply(Object...).

import java.io.FileInputStream;
import java.math.BigInteger;
import java.util.List;
import java.util.Map;
import run.endive.cm.abi.ByteList;
import run.endive.cm.abi.VariantValue;
import run.endive.cm.parser.ComponentParser;
import run.endive.cm.runtime.ComponentStore;
import run.endive.cm.types.WasmComponent;
import run.endive.cm.wasi.p2.WasiPreview2;

public final class Main {

  private Main() {}

  public static void main(String[] args) throws Exception {
    String componentPath =
        args.length > 0 ? args[0] : "../../artifacts/spike.component.wasm";

    WasmComponent component =
        ComponentParser.builder().withValidation(false).build().parse(() -> {
          try {
            return new FileInputStream(componentPath);
          } catch (java.io.FileNotFoundException error) {
            throw new IllegalArgumentException(error);
          }
        });

    try (WasiPreview2 wasi = WasiPreview2.builder().build()) {
      var instance = wasi.instantiate(new ComponentStore(), component).instance();
      var probe = instance.exportedInstance("datadog:spike/probe@0.1.0");

      String[] failures = {
        roundTripCheck(probe, "spike", new byte[] {1, 2, 3}),
        roundTripCheck(probe, "", new byte[] {}),
        entropyCheck(probe),
        clockCheck(probe)
      };
      for (String failure : failures) {
        if (failure != null) System.err.println("FAIL " + failure);
      }
      long passed = java.util.Arrays.stream(failures).filter(java.util.Objects::isNull).count();
      if (passed == failures.length) {
        System.out.println("java spike PASS");
      } else {
        System.exit(1);
      }
    }
  }

  /** @return null on success, a description of the failure otherwise */
  private static String roundTripCheck(
      run.endive.cm.runtime.ComponentInstance probe, String label, byte[] body) {
    Object[] result =
        probe
            .export("round-trip")
            .apply(Map.of("label", label, "body", ByteList.of(body)));
    VariantValue outcome = (VariantValue) result[0];
    if (label.isEmpty()) {
      return "error".equals(outcome.label()) ? null : "empty label: expected error, got " + outcome.label();
    }
    if (!"ok".equals(outcome.label())) {
      return "round-trip: expected ok, got " + outcome.label() + ": " + outcome.value();
    }
    byte[] expected = new byte[label.getBytes().length + body.length];
    System.arraycopy(label.getBytes(), 0, expected, 0, label.getBytes().length);
    System.arraycopy(body, 0, expected, label.getBytes().length, body.length);
    byte[] actual = bytes(outcome.value());
    return java.util.Arrays.equals(expected, actual)
        ? null
        : "round-trip: got " + java.util.Arrays.toString(actual)
            + ", want " + java.util.Arrays.toString(expected);
  }

  /** @return null on success, a description of the failure otherwise */
  private static String entropyCheck(run.endive.cm.runtime.ComponentInstance probe) {
    Object[] result = probe.export("entropy").apply(32L);
    byte[] bytes = bytes(result[0]);
    if (bytes.length != 32) return "entropy length: " + bytes.length;
    boolean allZero = true;
    for (byte value : bytes) {
      if (value != 0) allZero = false;
    }
    return allZero ? "entropy is all zeros; wasi:random not linked" : null;
  }

  /** @return null on success, a description of the failure otherwise */
  private static String clockCheck(run.endive.cm.runtime.ComponentInstance probe) {
    Object[] result = probe.export("clock").apply();
    Object value = result[0];
    if (value instanceof BigInteger) {
      return ((BigInteger) value).signum() > 0 ? null : "clock: " + value;
    }
    if (value instanceof Long) {
      return (Long) value > 0 ? null : "clock: " + value;
    }
    return "clock: unexpected type " + value.getClass();
  }

  /** Canonical-ABI list<u8> payload: ByteList or List<Short> depending on direction. */
  private static byte[] bytes(Object listValue) {
    if (listValue instanceof ByteList) return ByteList.toBytes(listValue);
    List<?> list = (List<?>) listValue;
    byte[] bytes = new byte[list.size()];
    for (int index = 0; index < list.size(); index++) {
      bytes[index] = (byte) (short) (Short) list.get(index);
    }
    return bytes;
  }
}
