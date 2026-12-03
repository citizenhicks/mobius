"use strict";
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const http = require("node:http");
const path = require("node:path");
const test = require("node:test");

test("installer subprocesses can reach only the assigned loopback port", async (t) => {
  let mirrorRequests = 0, otherRequests = 0;
  const listen = async (received) => {
    const server = http.createServer((_, response) => { received(); response.end(); });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    return server.address().port;
  };
  const mirror = await listen(() => ++mirrorRequests);
  const other = await listen(() => ++otherRequests);
  const probe = `
    const assert = require("node:assert/strict"), http = require("node:http"), net = require("node:net");
    for (const target of [
      { host: "127.0.0.1", port: ${other} }, { host: "another.invalid", port: ${mirror} },
      { path: "/tmp/other-installer.sock" }
    ]) assert.throws(() => net.connect(target), /gateway download mirror/);
    http.get("http://127.0.0.1:${mirror}/", response => response.resume());
  `;
  const child = spawn(process.execPath, ["-e", probe], { env: {
    MOBIUS_INSTALLER_PORT: String(mirror),
    NODE_OPTIONS: "--require=" + JSON.stringify(path.join(__dirname, "installer-network.cjs")),
  }, stdio: "inherit" });
  assert.equal((await once(child, "exit"))[0], 0);
  assert.equal(mirrorRequests, 1);
  assert.equal(otherRequests, 0);
});
