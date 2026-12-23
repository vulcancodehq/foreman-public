import assert from "node:assert/strict";
import { once } from "node:events";
import { test } from "node:test";
import { createApp } from "./server.mjs";

test("the fixture serves its health check and both screens", async () => {
  await using server = createApp();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  const read = async (path) => {
    const origin = `http://127.0.0.1:${server.address().port}`;
    const response = await fetch(new URL(path, origin));
    assert.equal(response.status, 200);

    return response.text();
  };

  assert.equal(await read("/healthz"), "ok");
  const dashboard = await read("/");
  assert.equal([...dashboard.matchAll(/data-testid="task-row"/g)].length, 3);
  assert.match(await read("/settings"), /data-testid="service-status"/);
});
