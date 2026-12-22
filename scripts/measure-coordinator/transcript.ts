export type JsonObject = Record<string, unknown>;

export function isObject(value: unknown): value is JsonObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function string(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

export function objects(value: unknown): JsonObject[] {
  return Array.isArray(value) ? value.filter(isObject) : [];
}

export class TranscriptError extends Error {
  readonly reason: string;
  readonly line?: number;

  constructor(reason: string, line?: number) {
    super(reason);
    this.reason = reason;
    this.line = line;
  }
}

export interface RecordLine {
  line: number;
  bytes: number;
  data: JsonObject;
}

interface AssistantFrame {
  line: number;
  context: number;
  output: number;
  model: string | undefined;
  cwd: string | undefined;
  requestId: string | undefined;
  messageId: string | undefined;
  uuid: string | undefined;
  content: JsonObject[];
}

export type ApiCall = Pick<
  AssistantFrame,
  "line" | "context" | "output" | "model" | "cwd" | "content"
>;

interface Transcript {
  calls: [ApiCall, ...ApiCall[]];
  records: RecordLine[];
}

function readRecord(
  bytes: Buffer,
  decoder: TextDecoder,
  line: number,
): JsonObject {
  let text: string;
  try {
    text = decoder.decode(bytes);
  } catch {
    throw new TranscriptError("invalid UTF-8", line);
  }
  let record: unknown;
  try {
    record = JSON.parse(text);
  } catch {
    throw new TranscriptError("invalid JSON", line);
  }
  if (!isObject(record))
    throw new TranscriptError("expected record object", line);
  if (record.type !== undefined && typeof record.type !== "string")
    throw new TranscriptError("invalid record type", line);
  if (
    record.isSidechain !== undefined &&
    typeof record.isSidechain !== "boolean"
  )
    throw new TranscriptError("invalid sidechain flag", line);

  return record;
}

function tokens(usage: JsonObject, field: string, line: number): number {
  const value = usage[field];
  if (value == null) return 0;
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0)
    throw new TranscriptError("invalid token count", line);

  return value;
}

function assistantFrame({
  data,
  line,
}: RecordLine): AssistantFrame | undefined {
  const message = data.message;
  if (message === undefined) return undefined;
  if (!isObject(message))
    throw new TranscriptError("invalid assistant message", line);
  const usage = message.usage;
  if (usage == null) return undefined;
  if (!isObject(usage)) throw new TranscriptError("invalid usage object", line);
  const context =
    tokens(usage, "input_tokens", line) +
    tokens(usage, "cache_read_input_tokens", line) +
    tokens(usage, "cache_creation_input_tokens", line);
  if (!Number.isFinite(context))
    throw new TranscriptError("invalid context total", line);
  const content = objects(message.content);
  if (
    message.content !== undefined &&
    (!Array.isArray(message.content) ||
      content.length !== message.content.length)
  )
    throw new TranscriptError("invalid assistant content", line);

  return {
    line,
    context,
    output: tokens(usage, "output_tokens", line),
    model: string(message.model),
    cwd: string(data.cwd),
    requestId: string(data.requestId),
    messageId: string(message.id),
    uuid: string(data.uuid),
    content,
  };
}

function addAlias(
  aliases: Map<string, string | null>,
  id: string | undefined,
  key: string | undefined,
): void {
  if (!id || !key) return;
  const previous = aliases.get(id);
  aliases.set(id, previous === undefined || previous === key ? key : null);
}

function callKeys(frames: AssistantFrame[]): (frame: AssistantFrame) => string {
  const messages = new Map<string, string | null>();
  const records = new Map<string, string | null>();
  for (const { messageId, requestId } of frames) {
    addAlias(
      messages,
      messageId,
      requestId ? `request:${requestId}` : undefined,
    );
  }

  function primary({
    requestId,
    messageId,
  }: AssistantFrame): string | undefined {
    if (requestId) return `request:${requestId}`;
    if (messageId) return messages.get(messageId) ?? `message:${messageId}`;

    return undefined;
  }

  for (const frame of frames) addAlias(records, frame.uuid, primary(frame));

  return (frame) => {
    const key = primary(frame);
    if (key !== undefined) return key;
    if (frame.uuid) return records.get(frame.uuid) ?? `record:${frame.uuid}`;

    return `line:${frame.line}`;
  };
}

function deduplicate(frames: AssistantFrame[]): ApiCall[] {
  const calls = new Map<string, ApiCall>();
  const keyOf = callKeys(frames);
  for (const frame of frames) {
    const key = keyOf(frame);
    const call = calls.get(key);
    if (call) {
      call.output = Math.max(call.output, frame.output);
      call.model ??= frame.model;
      call.cwd ??= frame.cwd;
      for (const block of frame.content) call.content.push(block);
    } else {
      const { line, context, output, model, cwd, content } = frame;
      calls.set(key, { line, context, output, model, cwd, content });
    }
  }

  return [...calls.values()];
}

export function parseTranscript(bytes: Buffer): Transcript {
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  const frames: AssistantFrame[] = [];
  const records: RecordLine[] = [];
  let start = 0;
  for (let line = 1; start < bytes.length; line++) {
    const newline = bytes.indexOf(0x0a, start);
    const end = newline < 0 ? bytes.length : newline;
    const endOfRecord = bytes[end - 1] === 0x0d ? end - 1 : end;
    const data = readRecord(bytes.subarray(start, endOfRecord), decoder, line);
    const record = { line, bytes: endOfRecord - start, data };
    start = end + 1;
    if (data.isSidechain === true) continue;
    if (data.type === "assistant") {
      const frame = assistantFrame(record);
      if (frame) frames.push(frame);
    } else {
      records.push(record);
    }
  }
  const [first, ...later] = deduplicate(frames);
  if (!first) throw new TranscriptError("no measurable API call");

  return { calls: [first, ...later], records };
}
