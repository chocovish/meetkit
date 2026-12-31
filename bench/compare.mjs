// Runs the same calls on two or more server images in turn and compares what they cost and deliver.
//   node bench/compare.mjs rust=meetkit:dev blood=meetkit-blood:dev [--rounds 3] [--secs 20] [--only NAME] [--json FILE]
//   --call ROOMS,CAMERAS,VIEWERS measures that instead of the calls below.
// Needs Docker, and `meetkit-load:dev` (or LOAD_IMAGE) from deploy/Dockerfile. The server gets four CPUs
// of its own (SERVER_CPUS), the load generator the others. Recording is off, as the Blood server has none.
import { execFileSync } from "node:child_process";
import { createHmac } from "node:crypto";
import { writeFileSync } from "node:fs";
import { cpus } from "node:os";

const flags = {};
const images = [];
for (let i = 2; i < process.argv.length; i++) {
  const a = process.argv[i];
  if (a.startsWith("--")) flags[a.slice(2)] = process.argv[++i];
  else images.push(a.split("="));
}
const rounds = Number(flags.rounds ?? 3);
const secs = Number(flags.secs ?? 20);
const serverCpus = process.env.SERVER_CPUS ?? "0-3";
const loadCpus = process.env.LOAD_CPUS ?? `4-${cpus().length - 1}`;
const loadImage = process.env.LOAD_IMAGE ?? "meetkit-load:dev";
const sniffer = process.env.SNIFFER_IMAGE; // any image with tcpdump, for the delays
const secret = "benchmark-secret-of-enough-length-000";

/** Cameras send three sizes of video and sound; viewers only watch. `rooms` of them at once. */
const CALLS = [
  { name: "idle", rooms: 0 },
  { name: "1 to 1", rooms: 1, cameras: 2, viewers: 0 },
  { name: "meeting of 4", rooms: 1, cameras: 4, viewers: 0, delays: true },
  { name: "10 meetings of 4", rooms: 10, cameras: 4, viewers: 0 },
  { name: "webinar, 1 and 100", rooms: 1, cameras: 1, viewers: 100 },
  // More than one worker thread of the Rust server can carry, so compare what is sent as well.
  { name: "webinar, 4 and 100", rooms: 1, cameras: 4, viewers: 100 },
].filter((c) => !flags.only || c.name.includes(flags.only));
if (flags.call) {
  const [rooms, cameras, viewers] = flags.call.split(",").map(Number);
  CALLS.splice(0, CALLS.length, { name: `${rooms} x ${cameras} and ${viewers}`, rooms, cameras, viewers });
}

const env = { ...process.env, MSYS_NO_PATHCONV: "1" };
const docker = (...args) =>
  execFileSync("docker", args, { env, stdio: ["ignore", "pipe", "pipe"], maxBuffer: 1 << 30 });
const text = (...args) => docker(...args).toString().trim();
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const logs = (name) => execFileSync("docker", ["logs", name], { env, stdio: ["ignore", "pipe", "pipe"] }).toString();
async function until(what, check, ms = 60_000) {
  for (const end = Date.now() + ms; Date.now() < end; await wait(200)) if (await check()) return;
  throw new Error(`timed out waiting for ${what}`);
}

function token(grants) {
  const b = (o) => Buffer.from(JSON.stringify(o)).toString("base64url");
  const t = `${b({ alg: "HS256", typ: "JWT" })}.${b({ iss: "key", sub: "", exp: ((Date.now() / 1000) | 0) + 3600, grants })}`;
  return `${t}.${createHmac("sha256", secret).update(t).digest("base64url")}`;
}

function usage(name) {
  const cat = (f) => text("exec", name, "cat", `/sys/fs/cgroup/${f}`);
  const cpu = cat("cpu.stat");
  const read = (k) => Number(cpu.match(new RegExp(`^${k} (\\d+)`, "m"))[1]);
  return {
    at: performance.now(),
    cpu: read("usage_usec"),
    kernel: read("system_usec"),
    memory: Number(cat("memory.stat").match(/^anon (\d+)/m)[1]) / 2 ** 20,
  };
}

/** Time each packet spent in the server, from a capture of its network. RTP headers are not encrypted. */
function delays(pcap, server) {
  const packets = [];
  const le = pcap.readUInt32LE(0) === 0xa1b2c3d4 || pcap.readUInt32LE(0) === 0xa1b23c4d;
  const nano = [0xa1b23c4d].includes(le ? pcap.readUInt32LE(0) : pcap.readUInt32BE(0));
  const u32 = (o) => (le ? pcap.readUInt32LE(o) : pcap.readUInt32BE(o));
  for (let o = 24; o + 16 <= pcap.length; ) {
    const [s, f, len] = [u32(o), u32(o + 4), u32(o + 8)];
    const p = pcap.subarray(o + 16, o + 16 + len);
    o += 16 + len;
    const ip = p.subarray(14);
    if (p.readUInt16BE(12) !== 0x0800 || ip[9] !== 17) continue;
    const udp = ip.subarray((ip[0] & 15) * 4);
    const rtp = udp.subarray(8);
    if (rtp.length < 12 || rtp[0] >> 6 !== 2 || (rtp[1] >= 192 && rtp[1] <= 223)) continue;
    packets.push({
      t: s * 1e6 + (nano ? f / 1e3 : f),
      out: udp.readUInt16BE(0) === server,
      sound: (rtp[1] & 127) === 111,
      seq: rtp.readUInt16BE(2),
      ts: rtp.readUInt32BE(4),
      ssrc: `${rtp.readUInt32BE(8)}`,
    });
  }
  const streams = (out) => Map.groupBy(packets.filter((p) => p.out === out), (p) => p.ssrc);
  const [ins, outs] = [streams(false), streams(true)];
  const at = (l, q) => l.sort((a, b) => a - b)[Math.min(l.length - 1, Math.floor(l.length * q))];
  const found = { audio: [], video: [] };
  for (const list of outs.values()) {
    // The server shifts sequence numbers and timestamps of a stream by constants. Evenly spaced packets fit
    // several sources and constants, so of those that explain about as many packets, take the fastest.
    const fits = [];
    for (const from of ins.values()) {
      if (from[0].sound !== list[0].sound) continue;
      const byTs = Map.groupBy(from, (p) => p.ts);
      const votes = new Map();
      for (const p of list.slice(0, 40)) {
        for (const q of from) {
          if (q.t > p.t || p.t - q.t > 60_000) continue;
          const k = `${(p.ts - q.ts) >>> 0}:${(p.seq - q.seq) & 0xffff}`;
          votes.set(k, (votes.get(k) ?? 0) + 1);
        }
      }
      for (const [k, n] of votes) {
        if (n < 20) continue;
        const [dts, dseq] = k.split(":").map(Number);
        const matched = list.flatMap((p) => {
          const q = byTs.get((p.ts - dts) >>> 0)?.find((q) => ((p.seq - q.seq) & 0xffff) === dseq);
          return q && p.t >= q.t ? [p.t - q.t] : [];
        });
        if (matched.length) fits.push(matched);
      }
    }
    const most = Math.max(0, ...fits.map((m) => m.length));
    const best = fits.filter((m) => m.length > most * 0.9).sort((a, b) => at(a, 0.5) - at(b, 0.5))[0] ?? [];
    found[list[0].sound ? "audio" : "video"].push(...best);
  }
  return Object.fromEntries(Object.entries(found).map(([k, l]) => [k, { n: l.length, p50: at(l, 0.5), p99: at(l, 0.99) }]));
}

async function measure(image, call, id) {
  const names = [id];
  docker("network", "create", id);
  try {
    docker("run", "-d", "--name", id, "--network", id, "--cpuset-cpus", serverCpus, "-e", `MEETKIT_KEYS=key:${secret}`,
      "-e", "MEETKIT_METRICS_TOKEN=m", "-e", "MEETKIT_RECORDING=off", "-p", "127.0.0.1::7880", image);
    const port = text("port", id, "7880").split("\n")[0].split(":").pop();
    const url = `http://127.0.0.1:${port}`;
    await until("the server", async () => (await fetch(`${url}/healthz`).catch(() => null))?.ok);
    for (let r = 0; r < call.rooms; r++) {
      names.push(`${id}-load${r}`);
      docker("run", "-d", "--name", `${id}-load${r}`, "--network", id, "--cpuset-cpus", loadCpus, loadImage, `ws://${id}:7880`, "key",
        secret, "--room", `load${r}`, "--cameras", `${call.cameras}`, "--viewers", `${call.viewers}`, "--secs", `${secs + 12 + 2 * call.rooms}`);
    }
    for (const n of names.slice(1)) await until("everyone to join", () => logs(n).includes("people are in"), 180_000);
    await wait(8_000);
    const metric = async (n) =>
      Number((await (await fetch(`${url}/metrics`, { headers: { authorization: "Bearer m" } })).text()).match(new RegExp(`^${n}\\S* (\\S+)`, "m"))?.[1] ?? NaN);
    const sent = await metric("meetkit_sent_bytes_total");
    const a = usage(id);
    let capture;
    if (call.delays && sniffer) {
      await wait(secs * 500);
      capture = docker("run", "--rm", "--network", `container:${id}`, "--cpuset-cpus", loadCpus, sniffer, "sh", "-c",
        "timeout 5 tcpdump -i eth0 -s 80 -w - --time-stamp-precision=nano udp port 7882 2>/dev/null; true");
    }
    await wait(Math.max(0, secs * 1_000 - (performance.now() - a.at)));
    const b = usage(id);
    const sentAfter = await metric("meetkit_sent_bytes_total");
    const peak = Number(text("exec", id, "cat", "/sys/fs/cgroup/memory.peak")) / 2 ** 20;
    const result = {
      cores: (b.cpu - a.cpu) / 1e3 / (b.at - a.at),
      kernel: (b.kernel - a.kernel) / 1e3 / (b.at - a.at),
      memory: b.memory,
      peak,
      mbps: ((sentAfter - sent) * 8) / 1e3 / (b.at - a.at),
      frames: 0,
      gaps: 0,
      delays: capture && delays(capture, 7882),
    };
    for (const n of names.slice(1)) {
      await until("the report", () => /received .* gaps/.test(logs(n)));
      const [, frames, gaps] = logs(n).match(/in (\d+) frames, (\d+) gaps/);
      result.frames += Number(frames);
      result.gaps += Number(gaps);
    }
    return result;
  } catch (e) {
    console.log(logs(id).slice(-2_000));
    throw e;
  } finally {
    for (const n of names) docker("rm", "-f", n);
    docker("network", "rm", id);
  }
}

const all = [];
for (const call of CALLS) {
  const results = Object.fromEntries(images.map(([n]) => [n, []]));
  for (let r = 0; r < rounds; r++) {
    // The other way round every second time, so that a machine that warms up favours nobody.
    for (const [name, image] of r % 2 ? images.toReversed() : images) {
      results[name].push(await measure(image, call, `mkbench-${name}-${process.pid}-${all.length}-${r}`));
    }
  }
  console.log(`\n${call.name}`);
  for (const [name, list] of Object.entries(results)) {
    const mid = (f) => list.map(f).sort((a, b) => a - b)[list.length >> 1];
    const spread = [Math.min(...list.map((x) => x.cores)), Math.max(...list.map((x) => x.cores))].map((x) => x.toFixed(3)).join("-");
    const us = (kind, q) => mid((x) => x.delays[kind][q] ?? NaN).toFixed(0);
    console.log(
      `  ${name.padEnd(8)} ${mid((x) => x.cores).toFixed(3)} cores (${spread}, kernel ${mid((x) => x.kernel).toFixed(3)})` +
        `  ${mid((x) => x.memory).toFixed(1)} MB  sent ${mid((x) => x.mbps).toFixed(1)} Mbit/s  ${mid((x) => x.frames)} frames, ${mid((x) => x.gaps)} gaps` +
        (list[0].delays ? `  delay us: sound ${us("audio", "p50")}/${us("audio", "p99")}, video ${us("video", "p50")}/${us("video", "p99")} (p50/p99)` : ""),
    );
  }
  all.push({ call: call.name, results });
}
if (flags.json) writeFileSync(flags.json, JSON.stringify({ secs, rounds, serverCpus, all }, null, 1));
