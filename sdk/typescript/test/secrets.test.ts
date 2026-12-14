// Secrets never print and are never reachable from a public value
// (B19.1 to B19.3, B19.6, B31.2). Every value a program can reach from the
// ones it made with secrets is printed every way a program might print it.

import { inspect } from "node:util";
import { describe, expect, test } from "vitest";
import * as sdk from "../src/index.js";
import {
  Aura,
  BaseUrl,
  BearerToken,
  ClaimToken,
  Conversation,
  EventType,
  EventTypes,
  ExtraHeader,
  McpServer,
  McpServerName,
  McpServerUrl,
  Prompt,
  SessionId,
  StartRun,
  Webhook,
  WebhookUrl,
} from "../src/index.js";

const CLAIM_TOKEN = "6f1c2a7e-3b4d-4e5f-8a9b-0c1d2e3f4a5b";

const SECRETS = [
  "base-user",
  "base-pass",
  "base-query-secret",
  "hook-user",
  "hook-pass",
  "hook-query-secret",
  "mcp-query-secret",
  "mcp-header-secret",
  "bearer-secret",
  "extra-header-secret",
  CLAIM_TOKEN,
];

/** Every way a program might print the value. */
function printedForms(value: unknown): string[] {
  const forms = [inspect(value, { depth: Infinity }), inspect(value, { depth: Infinity, showHidden: true })];
  try {
    forms.push(JSON.stringify(value, (_key, item: unknown) => (typeof item === "bigint" ? String(item) : item)) ?? "");
  } catch {
    // A value JSON cannot hold prints nothing that way.
  }
  try {
    forms.push(String(value));
  } catch {
    // A value with no text form prints nothing that way.
  }
  return forms;
}

/**
 * The values a program reaches from the given one without calling a
 * method: its own enumerable properties, its getters, and the entries of a
 * map, a set or an array.
 */
function reachable(root: unknown): unknown[] {
  const seen = new Set<unknown>();
  const queue: unknown[] = [root];
  while (queue.length > 0) {
    const value = queue.shift();
    if (value === null || (typeof value !== "object" && typeof value !== "string") || seen.has(value)) {
      continue;
    }
    seen.add(value);
    if (typeof value === "string") {
      continue;
    }
    queue.push(...Object.values(value));
    if (value instanceof Map) {
      for (const [key, item] of value) {
        queue.push(key, item);
      }
    } else if (value instanceof Set || Array.isArray(value)) {
      queue.push(...value);
    }
    for (let prototype = Object.getPrototypeOf(value); prototype !== null; prototype = Object.getPrototypeOf(prototype)) {
      if (prototype === Object.prototype || prototype === Array.prototype) {
        break;
      }
      for (const [name, descriptor] of Object.entries(Object.getOwnPropertyDescriptors(prototype))) {
        if (descriptor.get !== undefined && name !== "__proto__") {
          try {
            queue.push(descriptor.get.call(value));
          } catch {
            // A getter that refuses this value gives nothing.
          }
        }
      }
    }
  }
  return [...seen];
}

function expectNoSecret(root: unknown): void {
  for (const value of reachable(root)) {
    for (const printed of printedForms(value)) {
      for (const secret of SECRETS) {
        expect(printed, `a value reachable from ${inspect(root)} prints a secret`).not.toContain(secret);
      }
    }
  }
}

function startWithSecrets(): StartRun {
  const server = new McpServer(
    McpServerName.parse("tools"),
    McpServerUrl.parse("https://mcp.example.com/mcp?key=mcp-query-secret"),
  ).header("Authorization", "Bearer mcp-header-secret");
  const hook = new Webhook(
    WebhookUrl.parse("https://hook-user:hook-pass@hooks.example.com/in?token=hook-query-secret"),
    new EventTypes(EventType.parse("finished")),
  );
  return new StartRun(Conversation.of(Prompt.parse("hello")))
    .claimToken(ClaimToken.parse(CLAIM_TOKEN))
    .mcpServer(server)
    .webhook(hook);
}

function client(): Aura {
  return Aura.builder(BaseUrl.parse("https://base-user:base-pass@aura.example.com/api?key=base-query-secret"))
    .bearerToken(BearerToken.parse("bearer-secret"))
    .header(ExtraHeader.of("x-tenant-key", "extra-header-secret"))
    .build();
}

describe("secrets", () => {
  test("the walk finds a secret a public property or getter holds", () => {
    class HeldInGetter {
      get url(): { text: string } {
        return { text: "https://aura.example.com/?key=base-query-secret" };
      }
      toString(): string {
        return "HeldInGetter";
      }
    }
    expect(() => expectNoSecret({ url: { parsed: new URL("https://base-user@aura.example.com/") } })).toThrow();
    expect(() => expectNoSecret(new HeldInGetter())).toThrow();
  });

  test("a start with a claim token, MCP server headers and secret URLs prints none of them", () => {
    expectNoSecret(startWithSecrets());
  });

  test("the URLs print none of their userinfo or query", () => {
    expectNoSecret(BaseUrl.parse("https://base-user:base-pass@aura.example.com/api?key=base-query-secret"));
    expectNoSecret(McpServerUrl.parse("https://mcp.example.com/mcp?key=mcp-query-secret"));
    expectNoSecret(WebhookUrl.parse("https://hook-user:hook-pass@hooks.example.com/in?token=hook-query-secret"));
  });

  test("a client and what it hands out print none of its secrets", () => {
    const aura = client();
    expectNoSecret(aura);
    expectNoSecret(Aura.builder(BaseUrl.parse("https://base-user:base-pass@aura.example.com/?key=base-query-secret")));
    const session = SessionId.parse(`cs_${"0".repeat(32)}`);
    expectNoSecret(aura.followSession(session).claimWithToken(ClaimToken.parse(CLAIM_TOKEN)));
  });

  test("a start has no public way to its request", () => {
    const start = startWithSecrets() as unknown as Record<string, unknown>;
    expect(start["intoRequest"]).toBeUndefined();
  });

  test("the index exports nothing that reads a secret whole", () => {
    const internal = [
      "startRequest",
      "authorizationValue",
      "extraHeaderValue",
      "mcpServerUrlText",
      "secretHeaderEntries",
      "webhookHeaderValue",
      "wholeUrlText",
      "parsedUrl",
      "HttpUrl",
    ];
    for (const name of internal) {
      expect(Object.keys(sdk)).not.toContain(name);
      expect(Object.keys(sdk.webhook)).not.toContain(name);
    }
  });
});
