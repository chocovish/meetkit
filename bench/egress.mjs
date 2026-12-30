// Records the same four Chrome cameras with LiveKit egress and with MeetKit, and compares the cost.
// Needs Docker, Chrome, the images `meetkit:dev`, `livekit/livekit-server`, `livekit/egress` and
// `redis:7-alpine`, and the packages `livekit-client` and `livekit-server-sdk`.
//   node bench/egress.mjs [SECONDS]
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { createRequire } from "node:module";
import { networkInterfaces } from "node:os";
import { MeetKitServer } from "@meetkit/server";
import { freePort, startApp, startBrowser, until } from "../e2e/harness.mjs";

const seconds = Number(process.argv[2] ?? 20);
const CAMERAS = 4;
const [key, secret, id] = ["bench", randomBytes(24).toString("hex"), `mkbench-${process.pid}`];
const env = { ...process.env, MSYS_NO_PATHCONV: "1" };
const docker = (...args) => execFileSync("docker", args, { env, stdio: ["ignore", "pipe", "pipe"] }).toString().trim();
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
// An address that both Chrome and other containers can reach.
const host = Object.values(networkInterfaces()).flat()
  .find((a) => a.family === "IPv4" && !a.internal && !a.address.startsWith("169.254.")).address;

const started = [];
const run = (name, ...args) => {
  started.push(`${id}-${name}`);
  docker("run", "-d", "--name", `${id}-${name}`, "--network", id, "--network-alias", name, ...args);
};
const usage = (name) => {
  const read = (file) => docker("exec", `${id}-${name}`, "sh", "-c", `cat /sys/fs/cgroup/${file}`);
  return {
    cpu: Number(read("cpu.stat").match(/usage_usec (\d+)/)[1]),
    memory: Number(read("memory.stat").match(/^anon (\d+)/m)[1]) / 2 ** 20,
  };
};
/** CPU cores used on average, and memory in the end. */
async function measure(names) {
  const [t, before] = [performance.now(), names.map(usage)];
  await wait(seconds * 1_000);
  const [elapsed, now] = [(performance.now() - t) * 1_000, names.map(usage)];
  return names.map((name, i) => ({ name, cores: (now[i].cpu - before[i].cpu) / elapsed, memory: now[i].memory }));
}
const show = (title, list) =>
  console.log(title.padEnd(26), list.map((x) => `${x.name} ${x.cores.toFixed(2)} cores ${x.memory.toFixed(0)} MB`).join(", "));

const [app, chrome] = await Promise.all([startApp(), startBrowser("chrome")]);
docker("network", "create", id);
const page = async () => {
  const p = await (await chrome.newContext()).newPage();
  await p.goto(`${app.url}/`);
  return p;
};
try {
  {
    const [http, tcp, udp] = [await freePort(), await freePort(), await freePort()];
    run("redis", "redis:7-alpine");
    const redis = `redis: { address: "redis:6379" }`;
    run("livekit", "-p", `127.0.0.1:${http}:7880`, "-p", `${host}:${tcp}:${tcp}`, "-p", `${host}:${udp}:${udp}/udp`,
      "-e", `LIVEKIT_CONFIG=${`{ port: 7880, ${redis}, keys: { ${key}: ${secret} }, rtc: { tcp_port: ${tcp}, udp_port: ${udp}, node_ip: ${host}, use_external_ip: false } }`}`,
      "livekit/livekit-server:latest");
    run("egress", "--cap-add", "SYS_ADMIN", "--shm-size", "2g",
      "-e", `EGRESS_CONFIG_BODY=${`{ api_key: ${key}, api_secret: ${secret}, ws_url: "ws://livekit:7880", insecure: true, ${redis} }`}`,
      "livekit/egress:latest");
    const url = `http://127.0.0.1:${http}`;
    await until("LiveKit", async () => (await fetch(url).catch(() => null))?.ok);
    const require = createRequire(import.meta.url);
    const { AccessToken, EgressClient, EncodedFileOutput, EncodingOptionsPreset } = require("livekit-server-sdk");
    const script = require.resolve("livekit-client").replace(/[^\\/]*$/, "livekit-client.umd.js");
    for (let i = 0; i < CAMERAS; i++) {
      const token = new AccessToken(key, secret, { identity: `cam-${i}` });
      token.addGrant({ roomJoin: true, room: "bench" });
      const p = await page();
      await p.addScriptTag({ path: script });
      await p.evaluate(async ([url, token]) => {
        const { Room, VideoPresets } = window.LivekitClient;
        const room = new Room({ videoCaptureDefaults: { resolution: VideoPresets.h720.resolution } });
        await room.connect(url, token, { autoSubscribe: false });
        await room.localParticipant.enableCameraAndMicrophone();
      }, [url.replace("http", "ws"), await token.toJwt()]);
    }
    await wait(5_000);
    show("LiveKit, call only", await measure(["livekit", "redis", "egress"]));
    const egress = new EgressClient(url, key, secret);
    const { egressId } = await egress.startRoomCompositeEgress("bench",
      new EncodedFileOutput({ filepath: "/tmp/bench.mp4" }), { layout: "grid", encodingOptions: EncodingOptionsPreset.H264_1080P_30 });
    await until("egress to record", async () => (await egress.listEgress({ egressId }))[0]?.status === 1, 60_000);
    await wait(4_000);
    show("LiveKit, recording", await measure(["livekit", "redis", "egress"]));
    await egress.stopEgress(egressId);
    const done = await until("egress to finish", async () => {
      const [e] = await egress.listEgress({ egressId });
      return e.status >= 3 && e;
    }, 60_000);
    const file = done.fileResults[0];
    console.log("  its file:", `${((Number(file?.size) * 8) / (Number(file?.duration) / 1e9) / 1e6).toFixed(2)} Mbit/s`, done.error ?? "");
    for (const c of chrome.contexts()) await c.close();
    for (const n of ["egress", "livekit", "redis"]) docker("rm", "-f", `${id}-${n}`);
  }
  {
    const [http, tcp, udp] = [await freePort(), await freePort(), await freePort()];
    run("meetkit", "-p", `127.0.0.1:${http}:7880`, "-p", `${host}:${tcp}:${tcp}`, "-p", `${host}:${udp}:${udp}/udp`,
      "-e", `MEETKIT_KEYS=${key}:${secret}`, "-e", `MEETKIT_PUBLIC_IP=${host}`, "-e", `MEETKIT_TCP_PORT=${tcp}`,
      "-e", `MEETKIT_UDP_PORT=${udp}`, "meetkit:dev");
    const url = `http://127.0.0.1:${http}`;
    await until("MeetKit", async () => (await fetch(`${url}/healthz`).catch(() => null))?.ok);
    const api = new MeetKitServer(url, { apiKey: key, apiSecret: secret });
    for (let i = 0; i < CAMERAS; i++) {
      const p = await page();
      await p.evaluate(async ([url, token]) => {
        const { Room } = await import("/@id/@meetkit/client");
        const room = new Room({ playAudio: false });
        await room.connect(url, token);
        await room.localParticipant.setMicrophoneEnabled(true);
        await room.localParticipant.setCameraEnabled(true);
      }, [url, await api.createToken({ identity: `cam-${i}`, room: "bench" })]);
    }
    await wait(5_000);
    show("MeetKit, call only", await measure(["meetkit"]));
    const recording = await api.startRecording("bench", { layout: { type: "grid" }, path: "bench.mp4" });
    await wait(4_000);
    show("MeetKit, recording", await measure(["meetkit"]));
    // The video is made after the call.
    const [t, before] = [performance.now(), usage("meetkit").cpu];
    await api.stopRecording("bench", recording);
    const r = await until("the file", async () => {
      const r = await api.getRecording(recording);
      return r?.status === "complete" && r;
    });
    const [took, cpu] = [(performance.now() - t) / 1_000, (usage("meetkit").cpu - before) / 1e6];
    console.log(`  making ${(r.durationMs / 1e3).toFixed(0)} s of video: ${took.toFixed(1)} s, ${cpu.toFixed(1)} s of CPU time, calls included`);
    console.log("  its file:", `${((r.files[0].size * 8) / r.durationMs / 1e3).toFixed(2)} Mbit/s`);
  }
} finally {
  await chrome.close();
  await app.close();
  for (const name of started) try { docker("rm", "-f", name); } catch {}
  docker("network", "rm", id);
}
process.exit(0);
