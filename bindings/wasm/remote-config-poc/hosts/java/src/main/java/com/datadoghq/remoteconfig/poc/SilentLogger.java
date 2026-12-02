// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

package com.datadoghq.remoteconfig.poc;

import run.endive.log.Logger;
import run.endive.log.Logger.Level;

/**
 * Discards all Endive/WASI log output.
 *
 * <p>Endive's default logger routes through {@code java.lang.System.getLogger}, which falls back
 * to {@code java.util.logging} and initializes the embedding application's {@code
 * java.util.logging.manager} on whichever thread logs first. An agent that loads the reactor
 * during premain would configure the application's log manager before the application runs;
 * routing to this silent logger keeps the reactor off the application's logging system.
 */
enum SilentLogger implements Logger {
  INSTANCE;

  @Override
  public void log(Level level, String message, Throwable thrown) {}

  @Override
  public boolean isLoggable(Level level) {
    return false;
  }
}
