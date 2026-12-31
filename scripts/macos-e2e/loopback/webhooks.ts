import { createHmac, randomUUID } from "node:crypto";
import { request as httpRequest } from "node:http";
import { isRecord } from "../../distribution/json.ts";
import type { RepositoryEvent } from "./model.ts";

export interface WebhookTarget {
  url: string;
  secret: string;
}

/** `withheld` is a loss that a scenario declared, and `paused` is any other. */
type Loss = "paused" | "withheld";

export interface Delivery {
  id: string;
  event: string;
  action?: string;
  /** The issue or pull request that the event names, or else its commit. */
  subject: number | string;
  /** The name of a check run. */
  check?: string;
  /** The HTTP status, or why no request reached the target. */
  outcome: number | Loss | "unreachable";
}

const isAccepted = ({ outcome }: Delivery) =>
  typeof outcome === "number" && outcome >= 200 && outcome < 300;

/** The deliveries that the target missed or refused, apart from a loss that a scenario declared. */
export const failedDeliveries = (deliveries: readonly Delivery[]) =>
  deliveries.filter(
    (delivery) => delivery.outcome !== "withheld" && !isAccepted(delivery),
  );

/** Whether webhooks reached the target at all, and none was lost without being declared. */
export const areDelivered = (deliveries: readonly Delivery[]) =>
  deliveries.some(isAccepted) && failedDeliveries(deliveries).length === 0;

export type RequiredDelivery = Pick<
  Delivery,
  "event" | "action" | "subject" | "check"
>;

/** The required deliveries that the target never accepted, whatever else it did accept. */
export const missingDeliveries = (
  deliveries: readonly Delivery[],
  required: readonly RequiredDelivery[],
) =>
  required.filter(
    (target) =>
      !deliveries.some(
        (delivery) =>
          isAccepted(delivery) &&
          delivery.event === target.event &&
          delivery.action === target.action &&
          delivery.subject === target.subject &&
          delivery.check === target.check,
      ),
  );

const checkOf = ({ check_run: run }: Record<string, unknown>) =>
  isRecord(run) ? { check: String(run.name) } : {};

function subjectOf(fields: Record<string, unknown>): number | string {
  const { issue, pull_request: pull, check_run: run, after } = fields;
  const numbered = isRecord(issue) ? issue : pull;
  const subject = isRecord(numbered)
    ? numbered.number
    : ((isRecord(run) ? run.head_sha : undefined) ?? after);
  if (typeof subject === "number" || typeof subject === "string")
    return subject;
  throw new Error("A webhook event names no subject");
}

const TIMEOUT_MS = 15_000;
const LOOPBACK_RE = /^http:\/\/(?:127\.0\.0\.1|\[::1\]):\d+\//;

/** Signs events and sends them one by one. Like GitHub, it never repeats a failed delivery. */
export class WebhookSender {
  readonly #target: WebhookTarget;
  readonly #deliveries: Delivery[] = [];
  #queue: Promise<void> = Promise.resolve();
  #loss: Loss | null = null;

  constructor(target: WebhookTarget) {
    if (!LOOPBACK_RE.test(target.url))
      throw new Error("The webhook target must be a loopback address");
    this.#target = target;
  }

  pause(): void {
    this.#loss = "paused";
  }

  resume(): void {
    this.#loss = null;
  }

  /** Loses every event while `work` runs, as a closed tunnel does. */
  async withhold<T>(work: () => Promise<T>): Promise<T> {
    this.#loss = "withheld";
    try {
      await this.drain();

      return await work();
    } finally {
      this.resume();
    }
  }

  get deliveries(): readonly Delivery[] {
    return this.#deliveries;
  }

  /** Settles once every event that was sent before this call has its outcome. */
  async drain(): Promise<void> {
    await this.#queue;
  }

  send(repo: string, { event, action, sender, fields }: RepositoryEvent): void {
    const id = randomUUID();
    const delivery = {
      id,
      event,
      action,
      subject: subjectOf(fields),
      ...checkOf(fields),
    };
    if (this.#loss) {
      this.#deliveries.push({ ...delivery, outcome: this.#loss });

      return;
    }
    const { id: account, login, type } = sender;
    const body = JSON.stringify({
      action,
      repository: { full_name: repo },
      sender: { id: account, login, type },
      ...fields,
    });
    this.#queue = this.#queue.then(async () => {
      const outcome = await this.#post({ id, event, body });
      this.#deliveries.push({ ...delivery, outcome });
    });
  }

  #post({
    id,
    event,
    body,
  }: {
    id: string;
    event: string;
    body: string;
  }): Promise<Delivery["outcome"]> {
    const { url, secret } = this.#target;
    const digest = createHmac("sha256", secret).update(body).digest("hex");
    const payload = Buffer.from(body, "utf8");

    return new Promise((resolve) => {
      const done = (outcome: Delivery["outcome"]) => {
        resolve(outcome);
      };

      const req = httpRequest(
        url,
        {
          method: "POST",
          agent: false,
          timeout: TIMEOUT_MS,
          headers: {
            "content-type": "application/json",
            "content-length": String(payload.length),
            "x-github-event": event,
            "x-github-delivery": id,
            "x-hub-signature-256": `sha256=${digest}`,
          },
        },
        (res) => {
          res.resume();
          res.once("end", () => done(res.statusCode ?? "unreachable"));
          res.once("close", () => {
            if (!res.complete) done("unreachable");
          });
          res.once("error", () => done("unreachable"));
        },
      );
      req.once("timeout", () => {
        req.destroy();
        done("unreachable");
      });
      req.once("error", () => done("unreachable"));
      req.end(payload);
    });
  }
}
