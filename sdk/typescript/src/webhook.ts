// Webhooks: where AURA posts a run's events (B6).

import { AuraError, DeliveryError, WebhookUrlError, UrlError } from "./errors.js";
import { eventPosition, type EventTypes, type RunEvent, runEventFromSessionEvent } from "./events.js";
import { type Position, RunId } from "./ids.js";
import type { SessionEvent } from "./gen/aura/runtime/v1/runtime_pb.js";
import { type EventJson, EventJsonRefusal, readEventJson, undecodableEntry } from "./event-json.js";
import { type HttpUrl, parseHttpUrl, redactedUrl, wholeUrlText } from "./url.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

let urlOfWebhook: (url: WebhookUrl) => HttpUrl;

/** A URL AURA posts events to. It prints without its userinfo or query (B19.3). */
export class WebhookUrl {
  readonly #url: HttpUrl;

  static {
    urlOfWebhook = (url) => url.#url;
  }

  private constructor(url: HttpUrl) {
    this.#url = url;
  }

  /** Refuses `;`, `,`, a space or a character outside visible ASCII (B6.2). */
  static parse(text: string): WebhookUrl {
    if (!/^[\x21-\x7e]*$/.test(text) || /[;,]/.test(text)) {
      throw WebhookUrlError.notHeaderSafe();
    }
    try {
      return new WebhookUrl(parseHttpUrl(text));
    } catch (error) {
      if (error instanceof UrlError) {
        throw WebhookUrlError.url(error);
      }
      throw error;
    }
  }

  toString(): string {
    return redactedUrl(this.#url);
  }
  toJSON(): string {
    return this.toString();
  }
  [INSPECT](): string {
    return `WebhookUrl(${this.toString()})`;
  }
}

/** A URL and the event types AURA posts there. */
export class Webhook {
  constructor(
    readonly url: WebhookUrl,
    readonly events: EventTypes,
  ) {}

}

/** The `x-aura-webhook` header's value, the URL whole (B6.1, B19.3). */
export function webhookHeaderValue(webhook: Webhook): string {
  return `${wholeUrlText(urlOfWebhook(webhook.url))}; events=${webhook.events.names().join(",")}`;
}

/** One event AURA posted (B6.4). */
export interface Delivery {
  readonly run: RunId;
  readonly position: Position;
  readonly event: RunEvent;
}

/**
 * Reads the body of a POST AURA sent to a webhook (B6.4, B6.5, B12).
 *
 * The body is one event as the runtime API's events route sends it, not the
 * contract's proto3 JSON. It is written as the contract's message the way
 * the service writes it, and read from there as a followed event is, so a
 * delivery and a follow read an event alike. An event holding a value this
 * client reads as unknown, such as a kind newer than it, is the envelope's
 * `unknown`, with the type name the body gives and the body as its JSON. An
 * event of no run is not one AURA posts. No refusal's words repeat the body.
 */
export function parse(body: string): Delivery {
  let read: EventJson;
  try {
    read = readEventJson(body);
  } catch (error) {
    if (error instanceof EventJsonRefusal) {
      throw new DeliveryError(
        error.reason === "notJson" ? "the body is not JSON" : "the body is not an event of a session",
      );
    }
    throw error;
  }
  if (read.runId === undefined) {
    throw new DeliveryError("the event belongs to no run");
  }
  const runId = read.runId;
  const message =
    read.message === undefined || isUnknownAtAnyLevel(read.message)
      ? undecodableEntry(read.sessionId, read.seq, body)
      : read.message;
  try {
    return { run: RunId.parse(runId), position: eventPosition(message), event: runEventFromSessionEvent(message) };
  } catch (error) {
    if (error instanceof AuraError) {
      throw new DeliveryError(error.message);
    }
    throw error;
  }
}

/**
 * Whether the mapping wrote the event, or the agent or lifecycle event inside
 * it, as its `unknown` arm.
 */
function isUnknownAtAnyLevel(message: SessionEvent): boolean {
  const payload = message.payload;
  switch (payload.case) {
    case "unknown":
      return true;
    case "agent":
    case "lifecycle":
      return payload.value.kind.case === "unknown";
    default:
      return false;
  }
}
