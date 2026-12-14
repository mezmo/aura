// URLs a program gives the SDK: AURA's, a webhook's and an MCP server's.
// The index exports nothing from here, so the whole URL is read inside the
// SDK alone.

import { UrlError } from "./errors.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

let textOf: (url: HttpUrl) => string;
let parsedOf: (url: HttpUrl) => URL;

/** A URL as given. It prints as `redactedUrl` gives it (B19.3). */
export class HttpUrl {
  readonly #text: string;
  readonly #parsed: URL;

  static {
    textOf = (url) => url.#text;
    parsedOf = (url) => url.#parsed;
  }

  constructor(text: string, parsed: URL) {
    this.#text = text;
    this.#parsed = parsed;
  }

  toString(): string {
    return redactedUrl(this);
  }
  toJSON(): string {
    return this.toString();
  }
  [INSPECT](): string {
    return this.toString();
  }
}

/**
 * Reads an absolute `http` or `https` URL (B2.1, B4.11): a scheme and `://`,
 * then visible ASCII only, which is what an HTTP URI holds.
 */
export function parseHttpUrl(text: string): HttpUrl {
  const separator = text.indexOf("://");
  if (separator < 0) {
    throw UrlError.notAbsolute();
  }
  const scheme = text.slice(0, separator).toLowerCase();
  if (scheme !== "http" && scheme !== "https") {
    throw UrlError.notHttp();
  }
  if (!/^[\x21-\x7e]+$/.test(text) || !URL.canParse(text)) {
    throw UrlError.notAbsolute();
  }
  const parsed = new URL(text);
  if (parsed.host === "") {
    throw UrlError.notAbsolute();
  }
  return new HttpUrl(text, parsed);
}

/** The URL whole, as it is sent (B19.3). */
export function wholeUrlText(url: HttpUrl): string {
  return textOf(url);
}

/** The URL parsed, its userinfo and query included, for the transport. */
export function parsedUrl(url: HttpUrl): URL {
  return new URL(parsedOf(url).href);
}

/**
 * A URL as it prints (B19.3): its scheme, host, port and path, never its
 * userinfo or its query, either of which may hold a key.
 */
export function redactedUrl(url: HttpUrl): string {
  const parsed = parsedOf(url);
  const port = parsed.port === "" ? "" : `:${parsed.port}`;
  return `${parsed.protocol}//${parsed.hostname}${port}${parsed.pathname}`;
}
