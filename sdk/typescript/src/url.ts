// URLs a program gives the SDK: AURA's, a webhook's and an MCP server's.

import { UrlError } from "./errors.js";

/** A URL as given, and what of it may print. */
export interface HttpUrl {
  /** The URL whole, as it is sent. */
  readonly text: string;
  readonly parsed: URL;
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
  return { text, parsed };
}

/**
 * A URL as it prints (B19.3): its scheme, host, port and path, never its
 * userinfo or its query, either of which may hold a key.
 */
export function redactedUrl(url: HttpUrl): string {
  const { parsed } = url;
  const port = parsed.port === "" ? "" : `:${parsed.port}`;
  return `${parsed.protocol}//${parsed.hostname}${port}${parsed.pathname}`;
}
