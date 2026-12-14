// Webhooks: where AURA posts a run's events (B6).

import { fromJsonString } from "@bufbuild/protobuf";
import { DeliveryError, WebhookUrlError, UrlError } from "./errors.js";
import { eventPosition, type EventTypes, type RunEvent, runEventFromSessionEvent } from "./events.js";
import { type Position, RunId } from "./ids.js";
import { SessionEventSchema } from "./gen/aura/runtime/v1/runtime_pb.js";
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

/** Reads a POST body: one `SessionEvent` of a run in proto3 JSON (B6.4, B6.5). */
export function parse(body: string): Delivery {
  const describe = (error: unknown): string => (error instanceof Error ? error.message : String(error));
  let event;
  try {
    event = fromJsonString(SessionEventSchema, body);
  } catch (error) {
    throw new DeliveryError(describe(error));
  }
  if (event.runId === undefined) {
    throw new DeliveryError("the event belongs to no run");
  }
  try {
    return {
      run: RunId.parse(event.runId),
      position: eventPosition(event),
      event: runEventFromSessionEvent(event),
    };
  } catch (error) {
    throw new DeliveryError(describe(error));
  }
}
