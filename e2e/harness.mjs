// Starts the real server, the example app and real browsers with fake cameras.
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer as netServer } from "node:net";
import { tmpdir } from "node:os";
import { join as path } from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";
import { createServer } from "vite";

const root = fileURLToPath(new URL("..", import.meta.url));

/** Below the range that systems hand out, so nobody takes it while a server restarts. */
export async function freePort() {
  for (;;) {
    const port = 20_000 + Math.floor(Math.random() * 12_000);
    const s = netServer();
    const free = await new Promise((r) => s.once("error", () => r(false)).listen(port, "127.0.0.1", () => r(true)));
    if (!free) continue;
    await new Promise((r) => s.close(r));
    return port;
  }
}

/** A folder that is gone after the tests, unless MEETKIT_KEEP is set. */
export function temporaryFolder() {
  const dir = mkdtempSync(path(tmpdir(), "meetkit-"));
  if (!process.env.MEETKIT_KEEP) process.once("exit", () => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

const stdio = ["ignore", "pipe", "pipe"];

/** The same ports inside and outside, advertised as 127.0.0.1. */
function containerOptions(settings, ports) {
  const env = { MEETKIT_PUBLIC_IP: "127.0.0.1", ...settings, MEETKIT_BIND_IP: "0.0.0.0" };
  const open = [`${ports.http}`, `${ports.tcp}`, `${ports.udp}/udp`];
  return [
    ...open.flatMap((p) => ["-p", `127.0.0.1:${parseInt(p)}:${p}`]),
    ...Object.entries(env).flatMap(([k, v]) => ["-e", `${k}=${v}`]),
  ];
}

export async function startServer(env = {}, ports) {
  ports ??= { http: await freePort(), tcp: await freePort(), udp: await freePort() };
  const settings = {
    MEETKIT_BIND_IP: "127.0.0.1",
    PORT: ports.http,
    MEETKIT_TCP_PORT: ports.tcp,
    MEETKIT_UDP_PORT: ports.udp,
    ...env,
  };
  // MEETKIT_TEST_IMAGE tests a container instead, such as the Blood server's.
  const image = process.env.MEETKIT_TEST_IMAGE;
  const name = `meetkit-test-${ports.http}`;
  const child = image
    ? spawn("docker", ["run", "--rm", "--name", name, ...containerOptions(settings, ports), image, "--dev"], { stdio })
    : spawn(`${root}/target/debug/meetkit-server`, ["--dev"], { env: { ...process.env, ...settings }, stdio });
  let log = "";
  child.stdout.on("data", (d) => (log += d));
  child.stderr.on("data", (d) => (log += d));
  const url = `http://127.0.0.1:${ports.http}`;
  await until("the server to start", async () => (await fetch(`${url}/healthz`).catch(() => null))?.ok)
    .catch((e) => Promise.reject(new Error(`${e.message}\n${log.slice(-1_000)}`)));
  return {
    url,
    ports,
    log: () => log,
    kill: () =>
      new Promise((r) => {
        child.once("exit", r);
        if (image) spawn("docker", ["kill", name]);
        else child.kill("SIGKILL");
      }),
  };
}

/** `server` is where the page's backend creates webinars. */
export async function startApp(server) {
  if (server) process.env.VITE_MEETKIT_URL = server.url;
  const vite = await createServer({
    root: `${root}/examples/web`,
    logLevel: "error",
    server: { port: await freePort(), host: "127.0.0.1" },
  });
  await vite.listen();
  return { url: `http://127.0.0.1:${vite.config.server.port}`, close: () => vite.close() };
}

/** `channel` is `chrome` or `msedge`. Uses a new, empty profile. */
export function startBrowser(channel, extra = []) {
  return chromium.launch({
    channel,
    args: [
      "--use-fake-device-for-media-stream",
      "--use-fake-ui-for-media-stream",
      // The fake camera crashes with a GPU when there is no window.
      "--disable-gpu",
      // Chrome ignores 127.0.0.1 for UDP otherwise.
      "--allow-loopback-in-peer-connection",
      ...(extra.length > 0 ? extra : ["--autoplay-policy=no-user-gesture-required"]),
    ],
  });
}

export async function until(what, check, ms = 15_000) {
  const end = Date.now() + ms;
  let last;
  while (Date.now() < end) {
    try {
      last = await check();
      if (last) return last;
    } catch (e) {
      last = e;
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`Timed out waiting for ${what}; last: ${last}`);
}

/** Opens the example app as one person. */
export async function join(browser, app, server, params, page = "index.html") {
  const context = await browser.newContext({ viewport: { width: 1280, height: 720 } });
  const p = await context.newPage();
  const problems = [];
  p.on("pageerror", (e) => problems.push(String(e)));
  p.on("console", (m) => m.type() === "error" && problems.push(m.text()));
  await p.goto(`${app.url}/${page}?${new URLSearchParams({ server: server.url, identity: params.name, ...params })}`);
  const eval_ = (f, arg) => p.evaluate(f, arg);
  return {
    page: p,
    problems,
    eval: eval_,
    close: () => context.close(),
    joined: () => until(`${params.name} to join`, () => eval_(() => window.room?.state === "connected")),
    /** Resolves to the frame width once the tile shows moving video. */
    sees: (identity, source = "camera", ms) =>
      until(
        `${params.name} to see ${identity}'s ${source}`,
        () =>
          eval_(async ([identity, source]) => {
            const v = document.querySelector(`[data-identity="${identity}"][data-source="${source}"] video`);
            if (!v?.videoWidth) return 0;
            const before = v.getVideoPlaybackQuality().totalVideoFrames;
            await new Promise((r) => setTimeout(r, 300));
            return v.getVideoPlaybackQuality().totalVideoFrames > before ? v.videoWidth : 0;
          }, [identity, source]),
        ms,
      ),
    click: (name) => p.getByRole("button", { name, exact: true }).click(),
  };
}
