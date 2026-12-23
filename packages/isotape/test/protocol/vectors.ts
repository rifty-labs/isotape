import { readFileSync } from "node:fs";

type Number64 = number | string;
type Text = string | readonly number[];

/** A value in the notation of vectors.json. */
export type Notation =
  | "undefined"
  | "null"
  | { readonly bool: boolean }
  | { readonly number: Number64 }
  | { readonly bigint: string }
  | { readonly string: Text }
  | { readonly date: Number64 }
  | { readonly bytes: string }
  | { readonly array: readonly Notation[] }
  | { readonly object: readonly (readonly [Text, Notation])[] };

interface Vector {
  readonly name: string;
  readonly bytes: string;
  readonly value: Notation;
}

interface SizedVector extends Vector {
  readonly size: number;
}

interface WrongVector {
  readonly name: string;
  readonly bytes: string;
  readonly repeat?: number;
  readonly error: string;
}

/** A message in the notation of vectors.json: the fields of its type, with values as `Notation`. */
interface MessageVector {
  readonly name: string;
  readonly kind: number;
  readonly body: string;
  readonly message: any;
}

interface WrongMessageVector {
  readonly name: string;
  readonly kind: number;
  readonly body: string;
  readonly error: string;
}

/** The file both languages check. */
export const vectors = JSON.parse(
  readFileSync(new URL("../../../../crates/isotape-protocol/vectors.json", import.meta.url), "utf8"),
) as {
  readonly values: SizedVector[];
  readonly alsoRead: Vector[];
  readonly wrong: WrongVector[];
  readonly toWorker: MessageVector[];
  readonly toService: MessageVector[];
  readonly wrongToWorker: WrongMessageVector[];
  readonly wrongToService: WrongMessageVector[];
};

export function hex(text: string): Buffer {
  return Buffer.from(text.replaceAll(" ", ""), "hex");
}

function float(number: Number64): number {
  return typeof number === "number" ? number : Buffer.from(number, "hex").readDoubleBE();
}

function string(text: Text): string {
  return typeof text === "string" ? text : String.fromCharCode(...text);
}

export function build(notation: Notation): unknown {
  if (notation === "undefined") return undefined;
  if (notation === "null") return null;
  if ("bool" in notation) return notation.bool;
  if ("number" in notation) return float(notation.number);
  if ("bigint" in notation) {
    const { bigint } = notation;
    return bigint.startsWith("-") ? -BigInt(`0x${bigint.slice(1)}`) : BigInt(`0x${bigint}`);
  }
  if ("string" in notation) return string(notation.string);
  if ("date" in notation) return new Date(float(notation.date));
  if ("bytes" in notation) return new Uint8Array(hex(notation.bytes));
  if ("array" in notation) return notation.array.map(build);
  // `fromEntries` defines properties: `__proto__` is a key like any other.
  return Object.fromEntries(notation.object.map(([key, value]) => [string(key), build(value)]));
}
