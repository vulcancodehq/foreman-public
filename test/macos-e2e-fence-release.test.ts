import assert from "node:assert/strict";
import { test } from "node:test";
import { OfflineFence } from "../scripts/macos-e2e/lib/offline-fence.ts";
import { OFFLINE_ANCHOR } from "../scripts/macos-e2e/lib/packet-filter.ts";
import { FakePacketFilter, UIDS } from "./support/macos-e2e.ts";

const SOURCE = "2001:db8::2";
const FIND_ROUTE = "/sbin/route -n get -inet6 2001:db8::1";
const LIST = "/sbin/ifconfig lo0 inet6";
const ADD_SOURCE = `${LIST} ${SOURCE} prefixlen 128 alias`;
const RELEASE_SOURCE = `${LIST} ${SOURCE} -alias`;
const ADD_ROUTE = `/sbin/route -n add -inet6 2001:db8::/32 ${SOURCE}`;
const RELEASE_ROUTE = `/sbin/route -n delete -inet6 2001:db8::/32 ${SOURCE}`;
const FLUSH = `/sbin/pfctl -a ${OFFLINE_ANCHOR} -F rules`;
const RELEASE_PF = ["/sbin/pfctl -X 987654", FLUSH];

const STOCK = ["::1", "fe80::1%lo0", "2001:db8::23"];
const OWNED = [...STOCK, SOURCE];

test("the fence adds only the IPv6 source and route that the host lacks, and releases only those", async () => {
  for (const [ipv6Route, addresses, added, released] of [
    [true, STOCK, [], []],
    [
      false,
      STOCK,
      [LIST, ADD_SOURCE, ADD_ROUTE],
      [RELEASE_ROUTE, RELEASE_SOURCE],
    ],
    [false, OWNED, [LIST, ADD_ROUTE], [RELEASE_ROUTE]],
  ] as const) {
    const loopback = new Set(addresses);
    const pf = Object.assign(new FakePacketFilter(), { ipv6Route, loopback });
    const fence = await OfflineFence.raise(pf.run, UIDS);
    assert.deepEqual(
      pf.commands.filter((command) => !command.startsWith("/sbin/pfctl")),
      [FIND_ROUTE, ...added],
    );
    pf.commands.length = 0;
    await fence.lower();
    await fence.lower();
    assert.deepEqual(pf.commands, [...released, ...RELEASE_PF]);
    assert.deepEqual([...loopback], addresses);
  }
});

test("a partly raised fence is lowered", async () => {
  for (const [failOn, addresses, released] of [
    [" -f -", STOCK, [FLUSH]],
    ["-E", STOCK, [FLUSH]],
    ["prefixlen 128 alias", STOCK, RELEASE_PF],
    ["route -n add", STOCK, [RELEASE_SOURCE, ...RELEASE_PF]],
    ["route -n add", OWNED, RELEASE_PF],
    ["-vs", STOCK, [RELEASE_ROUTE, RELEASE_SOURCE, ...RELEASE_PF]],
  ] as const) {
    const loopback = new Set(addresses);
    const pf = Object.assign(new FakePacketFilter(), { failOn, loopback });
    await assert.rejects(OfflineFence.raise(pf.run, UIDS), failOn);
    const failed = pf.commands.findIndex((command) => command.includes(failOn));
    assert.deepEqual(pf.commands.slice(failed + 1), released, failOn);
    assert.deepEqual([...loopback], addresses, failOn);
  }
});
