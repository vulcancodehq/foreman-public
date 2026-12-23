import type { IncomingHttpHeaders } from "node:http";
import type { BareRepository } from "./bare-repository.ts";
import { HttpError, notFound } from "./model.ts";
import type { RestReply } from "./rest.ts";

const SERVICE = "git-upload-pack";
const PATH_RE = /^\/([^/]+\/[^/]+)\.git\/(info\/refs|git-upload-pack)$/;
const PROTOCOL_RE = /^version=[12]$/;

interface GitRequest {
  method: string;
  url: URL;
  bytes: Buffer;
  headers: IncomingHttpHeaders;
}

/** Whether a URL belongs to the Git server rather than to the API. */
export const isGitPath = ({ pathname }: URL) => pathname.includes(".git/");

/** Reads the `Git-Protocol` header, which selects version 2. */
function protocolOf(headers: IncomingHttpHeaders): string {
  const protocol = String(headers["git-protocol"] ?? "");
  if (protocol !== "" && !PROTOCOL_RE.test(protocol))
    throw new HttpError(400, "Unsupported Git protocol");

  return protocol;
}

async function advertise(git: BareRepository, protocol: string) {
  const refs = await git.uploadPack(protocol);
  if (protocol === "version=2") return refs;
  const banner = `# service=${SERVICE}\n`;
  const size = (banner.length + 4).toString(16).padStart(4, "0");

  return Buffer.concat([Buffer.from(`${size}${banner}0000`), refs]);
}

/** Serves Git's stateless smart protocol for reads. Every other service is unknown. */
export async function serveGit(
  { repo, git }: { repo: string; git: BareRepository },
  { method, url, bytes, headers }: GitRequest,
): Promise<RestReply> {
  const [, slug = "", endpoint = ""] = PATH_RE.exec(url.pathname) ?? [];
  if (slug.toLowerCase() !== repo) throw notFound();
  const protocol = protocolOf(headers);
  const media = `application/x-${SERVICE}`;
  switch (`${method} ${endpoint}${url.search}`) {
    case `GET info/refs?service=${SERVICE}`:
      return {
        status: 200,
        type: `${media}-advertisement`,
        body: await advertise(git, protocol),
      };
    case `POST ${SERVICE}`:
      return {
        status: 200,
        type: `${media}-result`,
        body: await git.uploadPack(protocol, bytes),
      };
    default:
      throw notFound();
  }
}
