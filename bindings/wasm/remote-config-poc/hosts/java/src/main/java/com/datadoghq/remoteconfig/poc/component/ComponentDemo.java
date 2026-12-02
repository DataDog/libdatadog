// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

package com.datadoghq.remoteconfig.poc.component;

import com.datadoghq.remoteconfig.poc.HttpTransport;
import com.datadoghq.remoteconfig.poc.JavaNetHttpTransport;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.ApplyState;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Change;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.ChangedFile;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Completion;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Header;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HostEvent;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpEvent;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.Options;
import com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.PollOutcome;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.math.BigInteger;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.LinkedBlockingQueue;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * The Component Model variant of the CLI demo host: the same scenario actions and output shapes
 * as {@link com.datadoghq.remoteconfig.poc.Main}, driven through the typed bindings generated
 * from {@code wit/remote-config.wit} instead of the scalar JSON ABI. The conformance runner uses
 * both against the same scenarios, so the two ABIs are proven equivalent end to end.
 */
public final class ComponentDemo {

  private ComponentDemo() {}

  /**
   * Runs the scenario from {@code scenarioPath} against the component at {@code componentPath},
   * overriding the options URL with {@code url}. With {@code aot} the guest reactor executes
   * through the Endive AOT machine classes compiled from the component's embedded core module.
   */
  public static void run(
      String componentPath, String url, String scenarioPath, boolean cancelStdin, boolean aot)
      throws Exception {
    try (ComponentHost host =
        aot
            ? ComponentHost.load(Path.of(componentPath), new RemoteConfigComponent())
            : ComponentHost.load(Path.of(componentPath))) {
      HttpTransport transport = new JavaNetHttpTransport();
      JSONObject scenario =
          new JSONObject(Files.readString(Path.of(scenarioPath), StandardCharsets.UTF_8));
      JSONObject optionsJson = scenario.getJSONObject("options");
      optionsJson.put("url", url);
      optionsJson.put("language", "java");
      ComponentClient client = ComponentClient.create(host, options(optionsJson));
      try {
        if (cancelStdin) {
          runCancelFromStdin(client, transport);
        } else {
          for (Object entry : scenario.getJSONArray("actions")) {
            JSONObject action = (JSONObject) entry;
            String kind = action.getString("kind");
            JSONObject outcome;
            if (kind.equals("ack")) {
              JSONObject value = action.getJSONObject("value");
              client.ack(value.getString("path"), applyState(value));
              outcome = new JSONObject().put("acknowledged", true);
            } else if (kind.equals("cancel") || kind.equals("timeout")) {
              outcome = cancelOrTimeout(client, kind);
            } else if (kind.equals("fixture")) {
              outcome = fixture(client, action);
            } else if (kind.equals("poll")) {
              outcome = outcomeJson(client.poll(transport));
            } else {
              throw new IllegalStateException("Unknown scenario action: " + kind);
            }
            System.out.println(outcome);
          }
        }
      } finally {
        client.close();
      }
    }
    System.exit(0);
  }

  /** Drives the {@code --cancel-stdin} mode: cancel an in-flight poll from the console. */
  private static void runCancelFromStdin(ComponentClient client, HttpTransport transport)
      throws Exception {
    LinkedBlockingQueue<Object> wakeups = new LinkedBlockingQueue<>();
    CompletableFuture<JSONObject> pending =
        CompletableFuture.supplyAsync(() -> outcomeJson(client.poll(transport, wakeups)));
    BufferedReader stdin =
        new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
    if (!"cancel".equals(stdin.readLine())) {
      // Drain the abandoned poll first: the close() in the finally below must not touch
      // the store while the poll thread is still inside the guest.
      wakeups.add(ComponentClient.CANCEL_TOKEN);
      try {
        pending.join();
      } catch (CompletionException error) {
        // The cancelled poll failed on its own; the driver error below is the one to report.
      }
      throw new IllegalStateException("Expected cancel command");
    }
    wakeups.add(ComponentClient.CANCEL_TOKEN);
    System.out.println(pending.join());
    // After a cancelled poll the client can poll again.
    client.start();
    client.cancel();
    System.out.println(outcomeJson(client.outcome()));
    System.out.println("{\"restarted\":true}");
  }

  /** Drives the {@code cancel} and {@code timeout} scenario actions without a real network. */
  private static JSONObject cancelOrTimeout(ComponentClient client, String kind) {
    client.start();
    String wanted = kind.equals("timeout") ? "sleep" : "http";
    List<HostEvent> events = client.events();
    Long operationId = null;
    for (HostEvent event : events) {
      String eventKind = kindOf(event);
      if (wanted.equals(eventKind)) {
        operationId = idOf(event);
      }
    }
    if (operationId == null) throw new IllegalStateException("Expected pending operation");
    if (kind.equals("cancel")) {
      client.cancel();
    } else {
      client.complete(operationId, new Completion.Timer());
    }
    JSONObject outcome = outcomeJson(client.outcome());
    // A late completion must be rejected by the guest as a stale operation.
    try {
      client.complete(
          operationId,
          new Completion.Http(
              new com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpReply(
                  200, List.of(), Base64.getDecoder().decode("e30="), null)));
      throw new IllegalStateException("Late completion accepted");
    } catch (com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.RcErrorException
        expected) {
      // Stale or completed operation: exactly what a late completion must report.
    }
    if (findKind(client.events(), "cancel") == null) {
      throw new IllegalStateException("No host cancellation");
    }
    return outcome;
  }

  /** Serves the agentless fixture requests directly through the typed ABI, never over HTTP. */
  private static JSONObject fixture(ComponentClient client, JSONObject action) {
    client.start();
    JSONArray requests = new JSONArray();
    PollOutcome outcome = null;
    for (int step = 0; step < 32 && outcome == null; step++) {
      List<HostEvent> events = client.events();
      boolean hasHttp = findKind(events, "http") != null;
      for (HostEvent event : events) {
        String eventKind = kindOf(event);
        if (eventKind.equals("sleep") && !hasHttp) {
          client.complete(idOf(event), new Completion.Timer());
        }
        if (!eventKind.equals("http")) continue;
        HttpEvent http = ((HostEvent.Http) event).value();
        JSONObject recorded = new JSONObject();
        recorded.put("kind", "http");
        recorded.put("id", http.id());
        recorded.put("method", http.request().method());
        recorded.put("url", http.request().url());
        JSONArray headers = new JSONArray();
        for (Header header : http.request().headers()) {
          headers.put(new JSONArray().put(header.name()).put(header.value()));
        }
        recorded.put("headers", headers);
        recorded.put("body", Base64.getEncoder().encodeToString(http.request().body()));
        requests.put(recorded);
        String path = URI.create(http.request().url()).getPath();
        byte[] body =
            path.equals("/api/v0.1/org")
                ? new byte[0]
                : Base64.getDecoder().decode(action.getString("body"));
        client.complete(
            http.id(),
            new Completion.Http(
                new com.datadoghq.remoteconfig.poc.component.exports.datadog.remoteconfig.client.HttpReply(
                    200, List.of(), body, null)));
      }
      outcome = client.outcome();
    }
    if (outcome == null) throw new IllegalStateException("Fixture did not complete");
    return new JSONObject().put("outcome", outcomeJson(outcome)).put("requests", requests);
  }

  /** Builds the typed options record from the scenario's camelCase options object. */
  private static Options options(JSONObject json) {
    return new Options(
        json.getString("clientId"),
        json.getString("runtimeId"),
        json.getString("service"),
        json.getString("env"),
        json.getString("appVersion"),
        json.getString("language"),
        json.getString("tracerVersion"),
        json.getString("url"),
        BigInteger.valueOf(json.getLong("timeoutMs")),
        json.optString("apiKey", null),
        json.optString("hostname", null),
        json.optString("configRoot", null),
        json.optString("directorRoot", null),
        strings(json, "tags"),
        strings(json, "processTags"),
        strings(json, "products"),
        strings(json, "capabilities"));
  }

  private static List<String> strings(JSONObject json, String key) {
    List<String> values = new ArrayList<>();
    JSONArray array = json.optJSONArray(key);
    if (array != null) {
      for (Object entry : array) values.add((String) entry);
    }
    return values;
  }

  private static ApplyState applyState(JSONObject acknowledgement) {
    int state = acknowledgement.getInt("state");
    if (state == 1) return new ApplyState.Unacknowledged();
    if (state == 2) return new ApplyState.Acknowledged();
    if (state == 3) return new ApplyState.Fail(acknowledgement.optString("error", null));
    throw new IllegalStateException("Invalid apply state: " + state);
  }

  /** Renders one typed outcome in the scalar demo's output shape. */
  private static JSONObject outcomeJson(PollOutcome outcome) {
    if (outcome instanceof PollOutcome.Ok) {
      List<Change> changes = ((PollOutcome.Ok) outcome).value();
      JSONArray array = new JSONArray();
      for (Change change : changes) {
        ChangedFile file = null;
        String kind = null;
        if (change instanceof Change.Add) {
          kind = "add";
          file = ((Change.Add) change).value();
        } else if (change instanceof Change.Update) {
          kind = "update";
          file = ((Change.Update) change).value();
        } else if (change instanceof Change.Remove) {
          kind = "remove";
          file = ((Change.Remove) change).value();
        }
        JSONObject record = new JSONObject();
        record.put("kind", kind);
        record.put("path", file.path());
        // Decimal text, matching the scalar ABI's wire shape and the conformance assertions.
        record.put("version", file.version().toString());
        record.put(
            "contentsBase64",
            file.contents() == null
                ? JSONObject.NULL
                : Base64.getEncoder().encodeToString(file.contents()));
        array.put(record);
      }
      return new JSONObject().put("changes", array);
    }
    return new JSONObject().put("error", ((PollOutcome.Error) outcome).value());
  }

  private static String kindOf(HostEvent event) {
    if (event instanceof HostEvent.Http) return "http";
    if (event instanceof HostEvent.Sleep) return "sleep";
    if (event instanceof HostEvent.Cancel) return "cancel";
    throw new IllegalStateException("Unknown host event: " + event);
  }

  private static Long idOf(HostEvent event) {
    if (event instanceof HostEvent.Http) return ((HostEvent.Http) event).value().id();
    if (event instanceof HostEvent.Sleep) return ((HostEvent.Sleep) event).value().id();
    return ((HostEvent.Cancel) event).value();
  }

  private static HostEvent findKind(List<HostEvent> events, String kind) {
    for (HostEvent event : events) {
      if (kindOf(event).equals(kind)) return event;
    }
    return null;
  }
}
