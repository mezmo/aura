// A conformance case as sdk/conformance/README.md sets it out, read from the
// repo's own files.

import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
export type JsonObject = { [key: string]: Json };

export const conformanceDir = resolve(dirname(fileURLToPath(import.meta.url)), "../../../conformance");

export function readJson(path: string): Json {
  return JSON.parse(readFileSync(path, "utf8")) as Json;
}

/** The messages of one file in `frames/`. */
export function framesFile(name: string): Json[] {
  const frames = readJson(join(conformanceDir, "frames", name));
  if (!Array.isArray(frames)) {
    throw new Error(`frames/${name} is not a list`);
  }
  return frames;
}

export interface ExpectedCall {
  readonly call: string;
  readonly request: Json;
  readonly headers?: { [name: string]: Json };
  readonly http_version?: string;
  readonly at_ms?: number;
}

export interface Case {
  readonly name: string;
  readonly rules: string[];
  readonly calls: string[];
  readonly source: Json;
  readonly clock?: "real" | "paused";
  readonly client?: { builder?: JsonObject; env?: { [name: string]: string | null } };
  readonly do: JsonObject | JsonObject[];
  readonly server?: { [call: string]: JsonObject[] };
  readonly unanswered_connections?: number;
  readonly tls?: JsonObject;
  readonly expect: { result: Json; calls?: ExpectedCall[] };
}

const CASE_FIELDS = new Set([
  "rules",
  "calls",
  "source",
  "clock",
  "client",
  "do",
  "server",
  "unanswered_connections",
  "tls",
  "expect",
]);

export function loadCase(name: string): Case {
  const value = readJson(join(conformanceDir, "cases", `${name}.json`));
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new Error(`case ${name} is not an object`);
  }
  for (const key of Object.keys(value)) {
    if (!CASE_FIELDS.has(key)) {
      throw new Error(`case ${name}: unknown field ${key}`);
    }
  }
  return { name, ...(value as unknown as Omit<Case, "name">) };
}

export function caseNames(): string[] {
  return readdirSync(join(conformanceDir, "cases"))
    .filter((file) => file.endsWith(".json"))
    .map((file) => file.slice(0, -".json".length))
    .sort();
}
