/**
 * opentag script API: the TypeScript definition of everything a stream script or derived-tag script can see.
 * This file is the source of truth (RFC 0006 section 9.3, D-211). The engine serves it at
 * GET /api/v1/scripts/api.d.ts for the IDE; the script host exposes exactly these symbols and nothing else
 * (a test compares the global object of a context with this list).
 *
 * Rules that the types cannot express:
 *  - No function here changes a tag or touches a device: scripts cannot write (RFC 0002 section 14, RFC 0006 9.5).
 *  - No I/O: no fs, net, fetch, process, timers, require/import, eval, Function, WebAssembly, SharedArrayBuffer,
 *    Atomics, Intl. `Date.now()` and `new Date()` return the frame time; `Math.random` is a seeded PRNG per stream.
 *  - Limits per call (node.yaml `streams.script`): instruction budget, wall time (50 ms), heap (16 MiB), output size
 *    (1 MiB, 1 000 messages). A call over a limit is dropped and counted; the stream carries on.
 *  - A script is one file with one `export default function`; there are no other modules.
 */

/** OPC-style quality of a sample. */
export type Quality = "good" | "bad" | "uncertain";

/**
 * A tag value. 64-bit integers (`int64`, `uint64`) arrive as `bigint`, so they are exact; every other number is a
 * `number`. Bytes and structured values are not tag values.
 */
export type Value = number | string | boolean | bigint | null;

/** One tag (or one event) at one moment. */
export interface Sample {
  /** The channel name, e.g. "Plant A". */
  readonly channel: string;
  /** The device name, e.g. "PLC1". */
  readonly device: string;
  /** The tag name inside the device (`Group.Tag` for a tag in a group). */
  readonly tag: string;
  /** The full path `Channel/Device/Tag`, as in the select patterns. */
  readonly path: string;
  /** The tag data type ("bool", "int16", "uint32", "float32", "float64", "string", ...) or "event". */
  readonly dtype: string;
  /** The scaled value; null when the tag has never been read. For an event, the log line's fields (an object). */
  readonly value: Value | Readonly<Record<string, unknown>>;
  readonly quality: Quality;
  /** Source timestamp, ISO 8601 UTC with milliseconds. */
  readonly ts: string;
  /** The unit of the tag's scale ("m3/h", "degC"), when it has one. */
  readonly unit?: string;
  /** The previous value, for the triggers that know it (on_change, quality_change). */
  readonly prev?: { readonly value: Value; readonly quality: Quality; readonly ts: string };
}

/** What a trigger hands to the shape step. */
export interface Frame {
  /** The trigger that fired (for `any_of`, the member that fired). */
  readonly trigger: "on_change" | "interval" | "quality_change" | "event" | "batch";
  /** ISO 8601 UTC time the frame was made; `ctx.now` is the same instant. */
  readonly at: string;
  /** True when the change bus lagged and the frame was rebuilt from a snapshot. */
  readonly resync: boolean;
  /** The samples of this frame (see RFC 0006 section 4 for what each trigger puts in it). */
  readonly samples: readonly Sample[];
  /** The paths of the samples that changed. */
  readonly changed: readonly string[];
  /** The stream id. */
  readonly stream: string;
}

/** One output message. Fields a sink does not use are ignored (the preview lists them). */
export interface Message {
  /** The body: text, bytes, or any JSON-serialisable value (sent as JSON). */
  payload: string | Uint8Array | object;
  /** MQTT topic, Kafka topic, NATS subject; templated sink settings are used when absent. */
  topic?: string;
  /** Kafka key, idempotency key; opentag adds one when absent. */
  key?: string;
  headers?: Record<string, string>;
  contentType?: string;
  /** File sink: the file name inside the connection's directory (never an absolute path, never `..`). */
  file?: string;
  /** SQL sinks: the table name. */
  table?: string;
}

export interface Logger {
  debug(message: string, data?: unknown): void;
  info(message: string, data?: unknown): void;
  warn(message: string, data?: unknown): void;
  error(message: string, data?: unknown): void;
}

export interface Ctx {
  /** The frame time, frozen for the call. */
  readonly now: Date;
  readonly stream: { readonly id: string; readonly name: string };
  /** A read-only view of the samples of this frame (the whole tag store is not reachable yet). */
  readonly tags: {
    get(path: string): Sample | undefined;
    /** Same patterns as `select.include`. At most 10 000 samples. */
    find(pattern: string): Sample[];
  };
  /**
   * Kept across calls of this stream. At most 64 KiB serialised. Lost on a reload unless the stream has
   * `persist: true` (it is then saved in the stream's outbox database).
   */
  state: Record<string, unknown>;
  /** Goes to the engine log and the IDE console, never to a sink; rate-limited. */
  readonly log: Logger;
  readonly units: {
    /** Convert between units of the built-in table (temperature, pressure, flow, volume, length, speed, energy). Throws on an unknown pair. */
    convert(value: number, from: string, to: string): number;
  };
  readonly time: {
    /**
     * A time (a sample's `ts`, `frame.at` or a Date) in a time zone, ISO 8601 with milliseconds and the offset:
     * `ctx.time.local(frame.at, "Europe/Paris")` is "2026-12-01T11:00:00.250+01:00". Throws on an unknown zone.
     */
    local(time: string | Date, zone: string): string;
  };
  /** Text and byte helpers (the engine has no TextEncoder, structuredClone or Intl). */
  readonly text: {
    utf8Encode(s: string): Uint8Array;
    utf8Decode(b: Uint8Array): string;
    hex(b: Uint8Array): string;
    base64(b: Uint8Array): string;
    fromBase64(s: string): Uint8Array;
  };
  /** The same as returning the messages. */
  emit(message: Message | Message[]): void;
}

/**
 * The entry point of a stream script. Return a message, several, a payload alone (string, bytes or JSON value), or
 * `null` when there is nothing to send (counted as skipped).
 */
export default function shape(frame: Frame, ctx: Ctx): Message | Message[] | string | Uint8Array | object | null;

/**
 * The entry point of a derived-tag script that is more than one expression. `inputs` holds the samples named in the
 * derived tag's `inputs`. Return the value, or an object that also sets the quality. The default quality is the
 * worst of the inputs and the timestamp is the newest input timestamp.
 */
export function derive(
  inputs: Readonly<Record<string, Sample>>,
  ctx: Ctx,
): Value | { value: Value; quality?: Quality; ts?: string };
