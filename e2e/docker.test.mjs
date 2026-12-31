// The real container image, reached the way hosts reach it. Build it first:
//   docker build -f deploy/Dockerfile -t meetkit:dev .
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import dgram from "node:dgram";
import { join as path } from "node:path";
import { after, before, describe, test } from "node:test";
import { promisify } from "node:util";
import { MeetKitServer } from "@meetkit/server";
import { freePort, join, startApp, startBrowser, temporaryFolder, until } from "./harness.mjs";

const docker = async (...args) => (await promisify(execFile)("docker", args)).stdout.trim();
const image = process.env.MEETKIT_TEST_IMAGE ?? "meetkit:dev";
let app, chrome, edge;
before(async () => {
  [app, chrome, edge] = await Promise.all([startApp(), startBrowser("chrome"), startBrowser("msedge")]);
});
after(() => Promise.allSettled([chrome?.close(), edge?.close(), app?.close()]));

async function container(publish, env) {
  const http = await freePort();
  const settings = Object.entries(env).flatMap(([k, v]) => ["-e", `${k}=${v}`]);
  const ports = [`127.0.0.1:${http}:7880`, ...publish].flatMap((p) => ["-p", p]);
  const id = await docker("run", "-d", ...ports, ...settings, image, "--dev");
  const url = `http://127.0.0.1:${http}`;
  await until("the container", async () => (await fetch(`${url}/healthz`).catch(() => null))?.ok);
  return { id, url, remove: () => docker("rm", "-f", id) };
}

async function meet(server, params, during) {
  try {
    const [ann, bob] = await Promise.all([
      join(chrome, app, server, { name: "ann", room: "r", role: "host", ...params }),
      join(edge, app, server, { name: "bob", room: "r", ...params }),
    ]);
    await Promise.all([ann.joined(), bob.joined()]);
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
    const info = await Promise.all([ann, bob].map((who) => who.eval(() => window.room.connectionInfo())));
    await during(info.map((i) => i.receiving?.transport), ann, bob);
  } catch (e) {
    console.log((await promisify(execFile)("docker", ["logs", "--tail", "30", server.id])).stdout);
    throw e;
  } finally {
    await server.remove();
  }
}

/** Tells anyone who asks which address their packets come from, or that they come from `address`. */
async function stunServer(address) {
  const socket = dgram.createSocket("udp4");
  const seen = [];
  socket.on("message", (m, from) => {
    if (m.length < 20 || m.readUInt16BE(0) !== 1) return;
    seen.push(`${from.address}:${from.port}`);
    const r = Buffer.alloc(32);
    r.writeUInt16BE(0x0101, 0);
    r.writeUInt16BE(12, 2);
    m.copy(r, 4, 4, 20);
    r.writeUInt16BE(0x0020, 20);
    r.writeUInt16BE(8, 22);
    r.writeUInt16BE(1, 24);
    r.writeUInt16BE(from.port ^ 0x2112, 26);
    (address ?? from.address).split(".").forEach((b, i) => (r[28 + i] = Number(b) ^ m[4 + i]));
    socket.send(r, from.port, from.address);
  });
  await new Promise((r) => socket.bind(0, "0.0.0.0", r));
  return { port: socket.address().port, seen, close: () => socket.close() };
}

/** What Railway provides: a web address and one TCP port under another name. */
const railway = (tcp, stun) => ({
  RAILWAY_ENVIRONMENT_NAME: "production",
  RAILWAY_TCP_PROXY_DOMAIN: "localhost",
  RAILWAY_TCP_PROXY_PORT: tcp,
  RAILWAY_TCP_APPLICATION_PORT: 7000,
  MEETKIT_STUN_SERVER: stun,
});

describe("container", { concurrency: true }, () => {
  test("only a TCP proxy, as on Railway; stopping it saves the recording", async () => {
    const tcp = await freePort();
    const server = await container([`127.0.0.1:${tcp}:7000`], railway(tcp, "off"));
    await meet(server, {}, async (transports) => {
      assert.deepEqual(transports, ["tcp", "tcp"]);
      const api = new MeetKitServer(server.url, { apiKey: "devkey", apiSecret: "secret" });
      await api.startRecording("r", { width: 1280, height: 720, layout: { type: "grid" }, path: "stopped.mp4" });
      await new Promise((r) => setTimeout(r, 6_000));
      const t = Date.now();
      await docker("stop", "-t", "30", server.id);
      const took = Date.now() - t;
      const file = path(temporaryFolder(), "stopped.mp4");
      await docker("cp", `${server.id}:/recordings/stopped.mp4`, file);
      const seconds = Number(execFileSync("ffprobe", ["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", file]));
      console.log("stopped in", took, "ms and saved", seconds, "seconds");
      assert.ok(seconds > 4 && took < 15_000);
    });
  });

  test("UDP and TCP on one public address, as on bunny.net", async () => {
    const [tcp, udp] = [await freePort(), await freePort()];
    const server = await container([`127.0.0.1:${tcp}:${tcp}`, `127.0.0.1:${udp}:${udp}/udp`], {
      MEETKIT_PUBLIC_IP: "127.0.0.1",
      MEETKIT_TCP_PORT: tcp,
      MEETKIT_UDP_PORT: udp,
    });
    await meet(server, { transport: "udp" }, async (transports) => assert.deepEqual(transports, ["udp", "udp"]));
  });

  test("UDP without an open port, with the help of a STUN server", async () => {
    // Docker only lets answers in, so the server has to contact the browsers first. For that they
    // need a public address too: the one where containers find this machine.
    const lookup = ["--entrypoint", "getent", image, "ahostsv4", "host.docker.internal"];
    const [machine] = (await docker("run", "--rm", ...lookup)).split(/\s/);
    const [tcp, stun, browserStun] = [await freePort(), await stunServer(), await stunServer(machine)];
    const server = await container([`127.0.0.1:${tcp}:7000`], {
      ...railway(tcp, `host.docker.internal:${stun.port}`),
      MEETKIT_ICE_SERVERS: JSON.stringify([{ urls: [`stun:127.0.0.1:${browserStun.port}`] }]),
    });
    await meet(server, { transport: "udp" }, async (transports) => {
      console.log("the STUN server saw", [...new Set(stun.seen)].join(" "));
      assert.deepEqual(transports, ["udp", "udp"]);
      // Contacting the browsers works without our own address, so check that separately.
      assert.match(await docker("logs", server.id), /public UDP address found/);
    }).finally(() => [stun, browserStun].forEach((s) => s.close()));
  });
});
