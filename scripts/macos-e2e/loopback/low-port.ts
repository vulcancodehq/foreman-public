import { randomInt } from "node:crypto";
import { once } from "node:events";
import type { Server } from "node:http";

const [FIRST_PORT, LAST_PORT] = [41_000, 48_999];
const ATTEMPTS = 100;

const candidates = () =>
  Array.from({ length: ATTEMPTS }, () => randomInt(FIRST_PORT, LAST_PORT + 1));

const isTaken = (error: unknown) =>
  error instanceof Error && "code" in error && error.code === "EADDRINUSE";

/** Listens on 127.0.0.1 below `FIRST_LANE_PORT`, where the packet filter blocks every lane. */
export async function listenBelowLanePorts(
  server: Server,
  ports: readonly number[] = candidates(),
): Promise<void> {
  for (const port of ports) {
    server.listen(port, "127.0.0.1");
    try {
      await once(server, "listening");

      return;
    } catch (error) {
      if (!isTaken(error)) throw error;
    }
  }
  throw new Error("No loopback port is free below the lane ports");
}
