// Reading a webhook's body as the events route writes it (B6.4, B6.5), past
// what the recorded case covers.

import { toJson } from "@bufbuild/protobuf";
import { describe, expect, test } from "vitest";
import { SessionEventSchema } from "../src/gen/aura/runtime/v1/runtime_pb.js";
import { DeliveryError, webhook } from "../src/index.js";

const ENVELOPE =
  '"session_id":"cs_17da359a8f64504a9a8460d7dd8b6450","run_id":"01a26c27-6715-78c0-b5c4-cfbcdeffeec5","id":"01a26c27-7bfd-7ae2-a1f7-5034f1d1ce85","seq":34,"at":1797110856701';

function agentBody(payload: string): string {
  return `{${ENVELOPE},"payload":{"kind":"agent","event":{"agent":{"agent_id":"main"},"payload":${payload}}}}`;
}

function lifecycleBody(event: string): string {
  return `{${ENVELOPE},"payload":{"kind":"lifecycle","event":${event}}}`;
}

describe("webhook parse", () => {
  test("a refusal says why and never repeats the body", () => {
    const secret = "sk-not-for-a-log";
    const envelope =
      '"session_id":"cs_17da359a8f64504a9a8460d7dd8b6450","id":"01a26c27-7bfd-7ae2-a1f7-5034f1d1ce85","at":1797110856701';
    const refused: [string, string][] = [
      [`${secret} is not JSON`, "the body is not JSON"],
      [`{${envelope},"seq":"${secret}","payload":{}}`, "the body is not an event of a session"],
      [
        `{${envelope},"seq":2,"payload":{"kind":"lifecycle","event":{"type":"observer_attached","observer":{"id":"${secret}","kind":"claiming","presence":true}}}}`,
        "the event belongs to no run",
      ],
    ];
    for (const [body, why] of refused) {
      let refusal: unknown;
      try {
        webhook.parse(body);
      } catch (error) {
        refusal = error;
      }
      expect(refusal).toBeInstanceOf(DeliveryError);
      const words = `${String(refusal)} ${(refusal as Error).message}`;
      expect(words).toContain(why);
      expect(words).not.toContain(secret);
    }
  });

  test("arguments that are not an object make the event unknown, with the whole body", () => {
    const body = agentBody('{"type":"tool_requested","tool_call_id":"call_1","tool_name":"list","arguments":[1,2]}');
    expect(webhook.parse(body).event).toEqual({ kind: "unknown", eventType: "tool_requested", json: body });
  });

  test("a value newer than the client makes the whole event unknown, even beside one the contract cannot hold", () => {
    const body = agentBody(
      '{"type":"approval_pending","decision_id":"d-1","tool_name":"t","arguments":"text","origin":{"kind":"newer"},"scope":{"kind":"single"},"expires_at":"x"}',
    );
    expect(webhook.parse(body).event).toEqual({ kind: "unknown", eventType: "approval_pending", json: body });
  });

  test("a value newer than the client does not hide a field missing after it", () => {
    const body = lifecycleBody('{"type":"cancelled","cause":"idle_timeout","prompt_tokens":1,"completion_tokens":2}');
    expect(() => webhook.parse(body)).toThrow(DeliveryError);
  });

  test("a webhook naming an event type the client does not know does not read", () => {
    const accepted = (events: string) =>
      lifecycleBody(
        `{"type":"accepted","agent":"a","liveness":{"policy":"cancel","grace_ms":0},"webhooks":[{"url":"https://hooks.example.com/aura","events":${events}}]}`,
      );
    expect(webhook.parse(accepted('["finished","failed"]')).event.kind).toBe("other");
    expect(() => webhook.parse(accepted('["finished","no_such_type"]'))).toThrow(DeliveryError);
  });

  test("an accepted names its history source only when it is the session", () => {
    const accepted = (historySource: string | undefined) => {
      const source = historySource === undefined ? "" : `,"history_source":"${historySource}"`;
      const event = webhook.parse(
        lifecycleBody(
          `{"type":"accepted","agent":"sre","liveness":{"policy":"cancel","grace_ms":0},"prompt":"and then?"${source}}`,
        ),
      ).event;
      if (event.kind !== "other") {
        throw new Error(`an accepted reads as another event: ${event.kind}`);
      }
      const written = toJson(SessionEventSchema, event.event) as {
        lifecycle: { accepted: { [field: string]: unknown } };
      };
      return written.lifecycle.accepted;
    };
    expect(accepted("session")["historySource"]).toBe("HISTORY_SOURCE_SESSION");
    for (const supplied of [undefined, "supplied"]) {
      expect(accepted(supplied)).not.toHaveProperty("historySource");
    }
  });

  test("a run id in another UUID form is the run's hyphenated id", () => {
    const body =
      '{"session_id":"cs_1","run_id":"01A26C27671578C0B5C4CFBCDEFFEEC5","id":"01a26c27-7bfd-7ae2-a1f7-5034f1d1ce85","seq":1,"at":1,"payload":{"kind":"lifecycle","event":{"type":"queued"}}}';
    expect(webhook.parse(body).run.text).toBe("01a26c27-6715-78c0-b5c4-cfbcdeffeec5");
  });

  test("a whole number past what a number holds exactly reads whole", () => {
    const body = agentBody(
      '{"type":"tool_complete","tool_call_id":"call_1","tool_name":"t","duration_ms":18446744073709551615,"outcome":"failure","error":"e"}',
    );
    const event = webhook.parse(body).event;
    expect(event.kind === "toolFinished" && event.durationMs).toBe(2n ** 64n - 1n);
  });
});
