// The key that makes a start safe to send again (B28).

import { IdempotencyKeyError } from "./errors.js";

/** 1 to 255 visible ASCII characters, with no spaces (B28.2). */
export class IdempotencyKey {
  private constructor(readonly text: string) {}

  static parse(text: string): IdempotencyKey {
    if (!/^[\x21-\x7e]{1,255}$/.test(text)) {
      throw new IdempotencyKeyError();
    }
    return new IdempotencyKey(text);
  }

  /** A key for one start alone: a random version 4 UUID (B28.1). */
  static random(): IdempotencyKey {
    return new IdempotencyKey(crypto.randomUUID());
  }

  toString(): string {
    return this.text;
  }
}
