// The pinned npm and Playwright downloaders and their children may open only the
// ephemeral loopback mirror. Rust owns TLS, proxy credentials and redirects.
"use strict";
const { Socket } = require("node:net");
const connect = Socket.prototype.connect;
const port = Number(process.env.MOBIUS_INSTALLER_PORT);
Socket.prototype.connect = function (...args) {
  const [target, host] = Array.isArray(args[0]) ? args[0] : args;
  const options = target && typeof target === "object" ? target : { port: target, host };
  if (options.path || options.host !== "127.0.0.1" || Number(options.port) !== port)
    throw new Error("Installer network access requires the gateway download mirror");
  return connect.apply(this, args);
};
