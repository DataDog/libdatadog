// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

package com.datadoghq.remoteconfig.poc.component;

import com.datadoghq.remoteconfig.poc.HttpReply;
import com.datadoghq.remoteconfig.poc.HttpTransport;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Acknowledgement;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.ApplyState;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Completion;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Header;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HostEvent;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpEvent;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpRequest;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Options;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.PollOutcome;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.SleepEvent;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

/**
 * A managed client over the Component Model artifact, the typed twin of the scalar
 * {@link com.datadoghq.remoteconfig.poc.RemoteConfigClient}. The loop discipline is the same:
 * guest calls never overlap, transport completions are taken from the wakeups queue at the loop
 * head and completed one at a time, operation ids are never reused, and late or duplicate
 * completions are rejected by the guest as typed {@code rc-error} exceptions.
 *
 * <p>Bodies and config contents cross as {@code list<u8>} values through the canonical ABI —
 * there is no JSON envelope and no base64 hop. HTTP travels through the same pluggable
 * {@link HttpTransport} as the scalar host.
 */
public final class ComponentClient {

  /** Wakeup token callers place on the queue to cancel an in-flight poll. */
  public static final Object CANCEL_TOKEN = new Object();

  private static final long TIMER_KEEPALIVE_SECONDS = 60;

  private final com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Guest client;
  private final Long handle;
  private final ScheduledThreadPoolExecutor scheduler = newTimerScheduler();

  private ComponentClient(
      com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Guest client,
      Long handle) {
    this.client = client;
    this.handle = handle;
  }

  private static ScheduledThreadPoolExecutor newTimerScheduler() {
    ScheduledThreadPoolExecutor executor =
        new ScheduledThreadPoolExecutor(
            1,
            runnable -> {
              Thread thread = new Thread(runnable, "remote-config-component-timers");
              thread.setDaemon(true);
              return thread;
            });
    executor.setKeepAliveTime(TIMER_KEEPALIVE_SECONDS, TimeUnit.SECONDS);
    executor.allowCoreThreadTimeOut(true);
    return executor;
  }

  /** Creates a guest client from the typed options record. */
  public static ComponentClient create(ComponentHost host, Options options) {
    Long handle = host.guest().create(options);
    return new ComponentClient(host.guest(), handle);
  }

  /** Runs one poll with a fresh wakeups queue. See {@link #poll(HttpTransport, BlockingQueue)}. */
  public PollOutcome poll(HttpTransport transport) {
    return poll(transport, new LinkedBlockingQueue<>());
  }

  /**
   * Runs one poll to completion: starts the reactor, drains host events, dispatches HTTP and
   * timers through the transport and the timer scheduler, and completes one operation at a time
   * from the loop head. Returns the typed poll outcome. Callers offering external cancellation
   * pass their own queue and push {@link #CANCEL_TOKEN} on it.
   */
  public PollOutcome poll(HttpTransport transport, BlockingQueue<Object> wakeups) {
    Map<Long, Pending> pending = new LinkedHashMap<>();
    try {
      client.poll(handle);
      while (true) {
        for (HostEvent event : client.events(handle)) {
          if (event instanceof HostEvent.Cancel) {
            Long id = ((HostEvent.Cancel) event).value();
            Pending resource = pending.remove(id);
            if (resource != null) resource.canceller.run();
          } else if (event instanceof HostEvent.Http) {
            HttpEvent http = ((HostEvent.Http) event).value();
            pending.put(http.id(), dispatch(transport, http, wakeups));
          } else if (event instanceof HostEvent.Sleep) {
            SleepEvent sleep = ((HostEvent.Sleep) event).value();
            pending.put(sleep.id(), schedule(sleep, wakeups));
          } else {
            throw new IllegalStateException("Unknown host event: " + event);
          }
        }
        PollOutcome outcome = client.outcome(handle);
        if (outcome != null) return outcome;
        if (pending.isEmpty()) throw new IllegalStateException("Pending guest has no host work");
        Object wake;
        try {
          wake = wakeups.take();
        } catch (InterruptedException interrupted) {
          Thread.currentThread().interrupt();
          throw new IllegalStateException("Poll dispatcher interrupted", interrupted);
        }
        if (wake == CANCEL_TOKEN) {
          client.cancel(handle);
          PollOutcome cancelled = client.outcome(handle);
          if (cancelled == null) throw new IllegalStateException("Cancelled poll has no outcome");
          return cancelled;
        }
        if (!(wake instanceof Long)) {
          throw new IllegalStateException("Unknown wakeup object: " + wake);
        }
        Pending completed = pending.remove((Long) wake);
        if (completed == null) continue; // Stale wake for an operation the guest cancelled.
        client.complete(handle, completed.id, completed.completion.join());
      }
    } catch (RuntimeException error) {
      // A transport failure must not leave a guest future retaining client state.
      try {
        client.cancel(handle);
        client.outcome(handle);
      } catch (RuntimeException ignored) {
        // The poll failed on its own; the original error is the one to report.
      }
      throw error;
    } finally {
      // Cancel still-pending timers so no stale completion races the next poll's queue; the
      // shared scheduler itself stays usable for the client's lifetime.
      for (Pending resource : pending.values()) resource.canceller.run();
    }
  }

  /** Reads the pending outcome without driving it; null while the poll is still running. */
  public PollOutcome outcome() {
    return client.outcome(handle);
  }

  /** Starts a poll without driving it, for hosts that complete operations step by step. */
  public void start() {
    client.poll(handle);
  }

  /** Takes the host operations emitted since the last call. */
  public List<HostEvent> events() {
    return client.events(handle);
  }

  /** Completes one operation by id. */
  public void complete(Long operation, Completion completion) {
    client.complete(handle, operation, completion);
  }

  /** Cancels the active poll; the next outcome reports it as an error, and the client can poll again. */
  public void cancel() {
    client.cancel(handle);
  }

  /** Reports the application state for one config path. */
  public void ack(String path, ApplyState state) {
    client.ack(handle, new Acknowledgement(path, state));
  }

  /** The guest client handle. */
  public Long handle() {
    return handle;
  }

  /** Disposes the guest client; the handle and its timers return to the host. */
  public void close() {
    try {
      client.close(handle);
    } finally {
      scheduler.shutdownNow();
    }
  }

  /** One pending host operation: an in-flight HTTP request or a timer. */
  private static final class Pending {
    final Long id;
    final CompletableFuture<Completion> completion;
    final Runnable canceller;

    Pending(Long id, CompletableFuture<Completion> completion, Runnable canceller) {
      this.id = id;
      this.completion = completion;
      this.canceller = canceller;
    }
  }

  /** Starts the HTTP request described by one event. */
  private Pending dispatch(HttpTransport transport, HttpEvent http, BlockingQueue<Object> wakeups) {
    HttpRequest request = http.request();
    List<String[]> headers = new ArrayList<>(request.headers().size());
    for (Header header : request.headers()) {
      headers.add(new String[] {header.name(), header.value()});
    }
    CompletableFuture<HttpReply> sent =
        transport.send(request.method(), request.url(), headers, request.body());
    CompletableFuture<Completion> completion =
        sent.handle((reply, error) -> {
          if (error != null) {
            Throwable cause = error.getCause() != null ? error.getCause() : error;
            return (Completion) new Completion.Http(typedReply(null, null, String.valueOf(cause)));
          }
          return replyCompletion(reply);
        });
    completion.whenComplete((ignored, error) -> wakeups.add(http.id()));
    return new Pending(http.id(), completion, () -> sent.cancel(true));
  }

  /** Arms the timer described by one sleep event. */
  private Pending schedule(SleepEvent sleep, BlockingQueue<Object> wakeups) {
    CompletableFuture<Completion> completion = new CompletableFuture<>();
    // The timer must enqueue a wakeup itself: the loop blocks on the queue, so completing
    // the future alone would never unblock it.
    ScheduledFuture<?> timer =
        scheduler.schedule(
            () -> {
              completion.complete(new Completion.Timer());
              wakeups.add(sleep.id());
            },
            sleep.milliseconds().longValue(),
            TimeUnit.MILLISECONDS);
    return new Pending(sleep.id(), completion, () -> timer.cancel(false));
  }

  /** Converts one transport reply into the typed HTTP completion the guest expects. */
  private static Completion replyCompletion(HttpReply payload) {
    if (payload.error != null) {
      return new Completion.Http(typedReply(null, null, payload.error));
    }
    if (payload.status == 0) {
      // No status: the reply never arrived as an HTTP response; the guest reports the
      // transport error itself.
      return new Completion.Http(typedReply(null, null, (String) null));
    }
    List<Header> headers = new ArrayList<>(payload.headers.size());
    for (String[] header : payload.headers) {
      headers.add(new Header(header[0], header[1]));
    }
    return new Completion.Http(
        typedReply(payload.status, headers, payload.body));
  }

  private static com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpReply typedReply(
      Integer status, List<Header> headers, String error) {
    List<Header> replyHeaders = headers == null ? List.of() : headers;
    return new com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpReply(
        status, replyHeaders, null, error);
  }

  private static com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpReply typedReply(
      Integer status, List<Header> headers, byte[] body) {
    return new com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpReply(
        status, headers, body, null);
  }
}
