// Values refused when the program makes them, before anything is sent (B4.1, B8).

import { describe, expect, test } from "vitest";
import {
  HeaderNameError,
  HeaderValueError,
  McpServer,
  McpServerName,
  McpServerUrl,
  SecretHeaders,
  Sequence,
  SequenceError,
} from "../src/index.js";

describe("sequence", () => {
  test.each([0n, -1n, 2n ** 64n, 0, -3, 1.5, Number.MAX_SAFE_INTEGER + 1])("%s is refused", (value) => {
    expect(() => Sequence.of(value)).toThrow(SequenceError);
  });

  test.each([1n, 1, 2n ** 64n - 1n])("%s is a sequence", (value) => {
    expect(Sequence.of(value).value).toBe(BigInt(value));
  });
});

describe("secret headers", () => {
  test("a name HTTP does not allow is refused and nothing is set", () => {
    const headers = new SecretHeaders();
    expect(() => headers.insert("bad name", "value")).toThrow(HeaderNameError);
    expect(() => headers.insert("", "value")).toThrow(HeaderNameError);
    expect(headers.names()).toEqual([]);
  });

  test("a name is kept in lower case", () => {
    const headers = new SecretHeaders();
    headers.insert("X-Api-Key", "value");
    expect(headers.names()).toEqual(["x-api-key"]);
  });

  test("a bad value is refused too", () => {
    expect(() => new SecretHeaders().insert("x-api-key", "line\nbreak")).toThrow(HeaderValueError);
  });

  test("an MCP server refuses a bad header name", () => {
    const server = new McpServer(McpServerName.parse("tools"), McpServerUrl.parse("https://mcp.example.com/"));
    expect(() => server.header("bad name", "value")).toThrow(HeaderNameError);
    expect(server.headers.names()).toEqual([]);
  });
});
