import { join } from "node:path";
import { jsonRecord, readJsonRecord } from "../../scripts/distribution/json.ts";

export function readDistributionReceipt(directory: string) {
  const raw = readJsonRecord(join(directory, "release.json"));
  const components = jsonRecord(raw.components);
  const pair = jsonRecord(components.pair);

  return Object.assign(raw, {
    source: jsonRecord(raw.source),
    components: {
      ...components,
      foreman: jsonRecord(components.foreman),
      pair: Object.assign(pair, { hosts: jsonRecord(pair.hosts) }),
      workflow: jsonRecord(components.workflow),
    },
    interfaces: jsonRecord(raw.interfaces),
    files: jsonRecord(raw.files),
  });
}
