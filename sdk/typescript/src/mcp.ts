// MCP servers a start names for its run alone (B31).

import { IdError, McpServerNameError, McpServersError, McpServerUrlError, UrlError } from "./errors.js";
import { headerName, secretHeaderValue } from "./headers.js";
import { isBlank } from "./ids.js";
import { type HttpUrl, parseHttpUrl, redactedUrl, wholeUrlText } from "./url.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");
const LONGEST_MCP_SERVER_NAME = 64;
const MOST_MCP_SERVERS = 8;

/** An MCP server's name: ASCII letters, digits, `_` and `-`, 1 to 64 of them (B4.6, B31.4). */
export class McpServerName {
  private constructor(readonly text: string) {}

  static parse(text: string): McpServerName {
    if (text === "") {
      throw McpServerNameError.empty();
    }
    for (const character of text) {
      if (!/^[A-Za-z0-9_-]$/.test(character)) {
        throw McpServerNameError.character(character);
      }
    }
    if (text.length > LONGEST_MCP_SERVER_NAME) {
      throw McpServerNameError.tooLong(text.length);
    }
    return new McpServerName(text);
  }

  toString(): string {
    return this.text;
  }
}

/** A tool's name on an MCP server. Not blank (B4.2). */
export class McpToolName {
  private constructor(readonly text: string) {}

  static parse(text: string): McpToolName {
    if (isBlank(text)) {
      throw new IdError("McpToolName");
    }
    return new McpToolName(text);
  }

  toString(): string {
    return this.text;
  }
}

let urlOfMcpServer: (url: McpServerUrl) => HttpUrl;
let valuesOfSecretHeaders: (headers: SecretHeaders) => ReadonlyMap<string, string>;

/** An MCP server's URL, with no user or password (B31.5). It prints without its query (B19.3). */
export class McpServerUrl {
  readonly #url: HttpUrl;

  static {
    urlOfMcpServer = (url) => url.#url;
  }

  private constructor(url: HttpUrl) {
    this.#url = url;
  }

  static parse(text: string): McpServerUrl {
    let url: HttpUrl;
    try {
      url = parseHttpUrl(text);
    } catch (error) {
      if (error instanceof UrlError) {
        throw McpServerUrlError.url(error);
      }
      throw error;
    }
    const authority = text.slice(text.indexOf("://") + 3).split(/[/?#]/, 1)[0] ?? "";
    if (authority.includes("@")) {
      throw McpServerUrlError.credentials();
    }
    return new McpServerUrl(url);
  }

  toString(): string {
    return redactedUrl(this.#url);
  }
  toJSON(): string {
    return this.toString();
  }
  [INSPECT](): string {
    return `McpServerUrl(${this.toString()})`;
  }
}

/** An MCP server's headers. They print their names only (B19.2). */
export class SecretHeaders {
  readonly #values = new Map<string, string>();

  static {
    valuesOfSecretHeaders = (headers) => headers.#values;
  }

  /**
   * Sets a header, refusing a name HTTP does not allow and a value a header
   * cannot carry (B4.1, B4.10), and leaving the headers as they were then.
   */
  insert(name: string, value: string): void {
    const lowerName = headerName(name);
    this.#values.set(lowerName, secretHeaderValue(value));
  }

  /** The headers' names, in lower case. */
  names(): string[] {
    return [...this.#values.keys()];
  }

  toString(): string {
    return `{${[...this.#values.keys()].join(", ")}}`;
  }
  toJSON(): string[] {
    return [...this.#values.keys()];
  }
  [INSPECT](): string {
    return this.toString();
  }
}

/** One MCP server for a run. */
export class McpServer {
  readonly headers = new SecretHeaders();
  #tools: McpToolName[] | undefined;

  constructor(
    readonly name: McpServerName,
    readonly url: McpServerUrl,
  ) {}

  header(name: string, value: string): this {
    this.headers.insert(name, value);
    return this;
  }

  /** The tools the run may call, each once; every tool the server lists without them. */
  tools(first: McpToolName, ...rest: McpToolName[]): this {
    const names = new Map([first, ...rest].map((tool) => [tool.text, tool]));
    this.#tools = [...names.values()].sort((left, right) => compare(left.text, right.text));
    return this;
  }

  toolNames(): readonly McpToolName[] | undefined {
    return this.#tools;
  }

  /** Its name, its URL as it prints, and its headers' names only (B19.2, B19.3). */
  toString(): string {
    return `McpServer(${this.name.text}, ${String(this.url)}, headers: ${String(this.headers)})`;
  }
  [INSPECT](): string {
    return this.toString();
  }
}

function compare(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

/** The MCP servers one start names, by name, each name once (B4.7), at most 8 (B31.3). */
export class McpServers {
  readonly #servers = new Map<string, McpServer>();

  insert(server: McpServer): void {
    if (this.#servers.has(server.name.text)) {
      throw McpServersError.duplicateName(server.name.text);
    }
    if (this.#servers.size === MOST_MCP_SERVERS) {
      throw McpServersError.tooMany();
    }
    this.#servers.set(server.name.text, server);
  }

  /** The servers in their names' order. */
  values(): McpServer[] {
    return [...this.#servers.values()].sort((left, right) => compare(left.name.text, right.name.text));
  }

  get size(): number {
    return this.#servers.size;
  }
}

/** The MCP server's URL whole, as a start sends it (B31.2). */
export function mcpServerUrlText(url: McpServerUrl): string {
  return wholeUrlText(urlOfMcpServer(url));
}

/** The headers' names and values, as a start sends them and nowhere else (B31.2). */
export function secretHeaderEntries(headers: SecretHeaders): [string, string][] {
  return [...valuesOfSecretHeaders(headers).entries()];
}
