/** Foreman's v1 framing: a big-endian length, then one JSON message. */
import { randomUUID } from "node:crypto";
import { createConnection } from "node:net";

export interface RpcReply {
  ok: boolean;
  /** Error code, or the socket error when the peer closed the connection. */
  code: string;
  message: string;
  result: unknown;
}

const MAX_REPLY_BYTES = 4 * 1024 * 1024;
const HEADER_BYTES = 4;

function encode(message: unknown): Buffer {
  const body = Buffer.from(JSON.stringify(message));
  const frame = Buffer.alloc(HEADER_BYTES + body.length);
  frame.writeUInt32BE(body.length);
  body.copy(frame, HEADER_BYTES);

  return frame;
}

function field(value: unknown, key: string): unknown {
  return typeof value === "object" && value !== null
    ? Reflect.get(value, key)
    : undefined;
}

const stringField = (value: unknown, key: string) => {
  const found = field(value, key);

  return typeof found === "string" ? found : "";
};

function decode(body: Buffer, id: string): RpcReply {
  const reply: unknown = JSON.parse(body.toString("utf8"));
  const ok = field(reply, "ok");
  if (field(reply, "v") !== 1 || field(reply, "id") !== id)
    throw new Error("The RPC reply does not match its request");
  if (typeof ok !== "boolean") throw new Error("The RPC reply has no status");
  const error = field(reply, "error");

  return {
    ok,
    code: stringField(error, "code"),
    message: stringField(error, "message"),
    result: field(reply, "result"),
  };
}

const refused = (code: string): RpcReply => ({
  ok: false,
  code,
  message: "",
  result: undefined,
});

/** Calls `op`. A connection that the peer refuses or drops becomes a reply with that code. */
export function unixRpc(
  path: string,
  op: string,
  params: unknown,
): Promise<RpcReply> {
  return new Promise((resolve, reject) => {
    const id = randomUUID();
    const socket = createConnection({ path, timeout: 60_000 });
    let received = Buffer.alloc(0);

    const drop = (code: string) => {
      resolve(refused(received.length > 0 ? "truncated-reply" : code));
    };

    socket.on("connect", () => {
      socket.write(encode({ v: 1, id, op, params }));
    });
    socket.on("timeout", () => {
      socket.destroy();
      reject(new Error(`${op} timed out`));
    });
    socket.on("error", (error) => {
      drop("code" in error ? String(error.code) : "socket-error");
    });
    for (const event of ["end", "close"])
      socket.on(event, () => {
        drop("peer-closed");
      });
    socket.on("data", (chunk) => {
      received = Buffer.concat([received, Buffer.from(chunk)]);
      if (received.length < HEADER_BYTES) return;
      const end = HEADER_BYTES + received.readUInt32BE();
      if (end > MAX_REPLY_BYTES) {
        socket.destroy();
        reject(new Error(`${op} replied with too many bytes`));
      } else if (received.length >= end) {
        socket.destroy();
        try {
          resolve(decode(received.subarray(HEADER_BYTES, end), id));
        } catch (error) {
          reject(error instanceof Error ? error : new Error(String(error)));
        }
      }
    });
  });
}
