// A run's labels (B5): refused, never cut.

import { LabelKeyError, LabelsError, LabelValueError } from "./errors.js";

/** The first character that is a separator or outside visible ASCII and space. */
function characterRefused(text: string, separators: readonly string[]): string | undefined {
  for (const character of text) {
    const code = character.codePointAt(0) ?? 0;
    const visibleOrSpace = code >= 0x20 && code <= 0x7e;
    if (separators.includes(character) || !visibleOrSpace) {
      return character;
    }
  }
  return undefined;
}

function hasSpaceAtAnEnd(text: string): boolean {
  return text.startsWith(" ") || text.endsWith(" ");
}

/** A label's key (B5.4, B5.6). */
export class LabelKey {
  private constructor(readonly text: string) {}
  static parse(text: string): LabelKey {
    if (text === "") {
      throw LabelKeyError.empty();
    }
    const refused = characterRefused(text, [":", ","]);
    if (refused !== undefined) {
      throw LabelKeyError.character(refused);
    }
    if (hasSpaceAtAnEnd(text)) {
      throw LabelKeyError.spaceAtEnd();
    }
    return new LabelKey(text);
  }
  toString(): string {
    return this.text;
  }
}

/** A label's value (B5.5, B5.6). */
export class LabelValue {
  private constructor(readonly text: string) {}
  static parse(text: string): LabelValue {
    const refused = characterRefused(text, [","]);
    if (refused !== undefined) {
      throw LabelValueError.character(refused);
    }
    if (hasSpaceAtAnEnd(text)) {
      throw LabelValueError.spaceAtEnd();
    }
    return new LabelValue(text);
  }
  toString(): string {
    return this.text;
  }
}

/** A run's labels, in the order they were added. */
export class Labels {
  static readonly MAX_PAIRS = 16;
  readonly #pairs: [LabelKey, LabelValue][] = [];

  /** Adds a pair, refusing a 17th (B5.2) and a key given twice (B5.3). */
  insert(key: LabelKey, value: LabelValue): void {
    if (this.get(key) !== undefined) {
      throw LabelsError.duplicateKey(key.text);
    }
    if (this.#pairs.length >= Labels.MAX_PAIRS) {
      throw LabelsError.tooMany();
    }
    this.#pairs.push([key, value]);
  }

  with(key: LabelKey, value: LabelValue): this {
    this.insert(key, value);
    return this;
  }

  get(key: LabelKey): LabelValue | undefined {
    return this.#pairs.find(([pairKey]) => pairKey.text === key.text)?.[1];
  }

  entries(): IterableIterator<[LabelKey, LabelValue]> {
    return this.#pairs.values();
  }

  get size(): number {
    return this.#pairs.length;
  }

  /** The `x-aura-metadata` header's value (B5.1), or none for no labels (B5.8). */
  headerValue(): string | undefined {
    if (this.#pairs.length === 0) {
      return undefined;
    }
    return this.#pairs.map(([key, value]) => `${key.text}:${value.text}`).join(",");
  }
}
