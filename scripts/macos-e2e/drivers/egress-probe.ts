/**
 * Attempts one connection to a documentation address (RFC 5737, RFC 3849) or to a loopback port,
 * and prints the outcome. It runs as fenced accounts from a root-owned copy, so it imports only Node built-ins.
 */
import { execFile } from "node:child_process";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { createServer } from "node:http";
import { connect } from "node:net";

interface Outcome {
  status: "connected" | "refused" | "silent";
  code: string;
  redirects: number;
}

const DEADLINE_MS = 2_000;
const CURL_REFUSED = 7;
const CURL_TIMED_OUT = 28;
/** How `curl --verbose` prints the error of the connect call, which its exit code hides. */
const CONNECT_ERRORS = {
  "Operation not permitted": "EPERM",
  "Connection refused": "ECONNREFUSED",
  "No route to host": "EHOSTUNREACH",
  "Network is unreachable": "ENETUNREACH",
};

const errorCode = (error: Error) =>
  "code" in error ? String(error.code) : error.name;

function tcp(host: string, port: number): Promise<Outcome> {
  return new Promise((resolve) => {
    const socket = connect({ host, port, timeout: DEADLINE_MS });

    const settle = (status: Outcome["status"], code = "none") => {
      socket.destroy();
      resolve({ status, code, redirects: 0 });
    };

    socket.on("connect", () => {
      settle("connected");
    });
    socket.on("timeout", () => {
      settle("silent");
    });
    socket.on("error", (error) => {
      settle("refused", errorCode(error));
    });
  });
}

function udp(host: string, port: number): Promise<Outcome> {
  return new Promise((resolve) => {
    const socket = createSocket(host.includes(":") ? "udp6" : "udp4");

    const settle = (status: Outcome["status"], code = "none") => {
      clearTimeout(timer);
      socket.removeAllListeners();
      socket.close();
      resolve({ status, code, redirects: 0 });
    };

    const timer = setTimeout(() => {
      settle("silent");
    }, DEADLINE_MS);
    socket.on("message", () => {
      settle("connected");
    });
    socket.on("error", (error) => {
      settle("refused", errorCode(error));
    });
    socket.send("foreman-e2e-negative-control", port, host, (error) => {
      if (error) settle("refused", errorCode(error));
    });
  });
}

function connectError(trace: string): string {
  const found = Object.entries(CONNECT_ERRORS).find(([text]) =>
    trace.includes(`: ${text}`),
  );

  return found?.[1] ?? "unknown";
}

function curl(url: string, proxy: Record<string, string> = {}) {
  return new Promise<Outcome>((resolve, reject) => {
    const args = ["--silent", "--verbose", "--location"];
    args.push("--output", "/dev/null", "--write-out", "%{num_redirects}");
    args.push("--max-time", String(DEADLINE_MS / 1_000), url);
    const env = { PATH: "/usr/bin:/bin", LC_ALL: "C", ...proxy };
    execFile("/usr/bin/curl", args, { env }, (error, stdout, stderr) => {
      const redirects = Number(stdout);
      const status = error ? error.code : 0;
      if (status === 0)
        resolve({ status: "connected", code: "none", redirects });
      else if (status === CURL_REFUSED)
        resolve({ status: "refused", code: connectError(stderr), redirects });
      else if (status === CURL_TIMED_OUT)
        resolve({ status: "silent", code: "none", redirects });
      else reject(new Error("curl could not run the negative control"));
    });
  });
}

async function redirect(): Promise<Outcome> {
  const server = createServer((_request, response) => {
    response.writeHead(302, { location: "http://192.0.2.1/" }).end();
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (address === null || typeof address === "string")
    throw new Error("The loopback server has no port");
  try {
    return await curl(`http://127.0.0.1:${String(address.port)}/`);
  } finally {
    server.close();
  }
}

const [, , name = "", port = "7432"] = process.argv;
const PROBES = new Map<string, () => Promise<Outcome>>([
  ["ipv4", () => tcp("192.0.2.1", 443)],
  ["ipv6", () => tcp("2001:db8::1", 443)],
  ["dns-udp", () => udp("192.0.2.53", 53)],
  ["dns-udp6", () => udp("2001:db8::53", 53)],
  ["dns-tcp", () => tcp("192.0.2.53", 53)],
  ["redirect", redirect],
  ["loopback-tcp", () => tcp("127.0.0.1", Number(port))],
  ["loopback-udp", () => udp("127.0.0.1", Number(port))],
  [
    "proxy",
    () =>
      curl("https://foreman-e2e.invalid/", {
        HTTPS_PROXY: "http://192.0.2.1:8080",
      }),
  ],
]);

const probe = PROBES.get(name);
if (!probe) throw new Error(`Expected one of ${[...PROBES.keys()].join(", ")}`);
console.log(JSON.stringify(await probe()));
