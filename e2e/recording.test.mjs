import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join as path } from "node:path";
import { after, before, describe, test } from "node:test";
import { MeetKitServer } from "@meetkit/server";
import { join, startApp, startBrowser, startServer, temporaryFolder, until } from "./harness.mjs";

const credentials = { apiKey: "devkey", apiSecret: "secret" };
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
let app, chrome, edge;
before(async () => {
  [app, chrome, edge] = await Promise.all([startApp(), startBrowser("chrome"), startBrowser("msedge")]);
});
after(() => Promise.allSettled([chrome?.close(), edge?.close(), app?.close()]));

async function serve(dir, ports) {
  const server = await startServer({ MEETKIT_RECORDING: "on", MEETKIT_RECORDING_DIR: dir }, ports);
  return { ...server, dir, api: new MeetKitServer(server.url, credentials) };
}

/** Ann publishes something measurable, and Bob is there to look at. His microphone beeps too. */
async function pair(server, room) {
  const ann = await join(chrome, app, server, { name: "ann", room, role: "host", media: "off" });
  await ann.joined();
  const bob = await join(edge, app, server, { name: "bob", room });
  await bob.joined();
  await until("Bob's microphone", () => bob.eval(() => window.room.localParticipant.isMicrophoneOn));
  await bob.click("Microphone");
  await ann.eval(flashAndBeep);
  await Promise.all([bob.sees("ann"), ann.sees("bob")]);
  return [ann, bob];
}

/** Publishes red that turns white for a moment every second, together with a beep. */
const flashAndBeep = () => {
  const audio = new AudioContext();
  const [tone, volume, out] = [audio.createOscillator(), audio.createGain(), audio.createMediaStreamDestination()];
  tone.frequency.value = 1_000;
  volume.gain.value = 0;
  tone.connect(volume).connect(out);
  tone.start();
  for (let s = 1; s < 120; s++) {
    volume.gain.setValueAtTime(0.5, s);
    volume.gain.setValueAtTime(0, s + 0.1);
  }
  const canvas = Object.assign(document.createElement("canvas"), { width: 1280, height: 720 });
  const g = canvas.getContext("2d");
  const draw = () => {
    const now = audio.currentTime;
    g.fillStyle = now > 1 && now % 1 < 0.1 ? "#fff" : "#f00";
    g.fillRect(0, 0, 1280, 720);
    requestAnimationFrame(draw);
  };
  draw();
  const me = window.room.localParticipant;
  const track = (source, media) => me.publishTrack(new window.LocalTrack(source, media, {}));
  return Promise.all([
    track("camera", canvas.captureStream(30).getVideoTracks()[0]),
    track("microphone", out.stream.getAudioTracks()[0]),
  ]).then(() => {});
};

const ffmpeg = (...args) =>
  execFileSync("ffmpeg", ["-v", "error", ...args, "-"], { maxBuffer: 1 << 28 });
const probe = (file) =>
  JSON.parse(execFileSync("ffprobe", ["-v", "error", "-show_format", "-show_streams", "-of", "json", file]));

/** Colour of a spot of every picture, as red, green and blue. */
function colours(file, crop) {
  const b = ffmpeg("-i", file, "-vf", `fps=30,crop=${crop},scale=1:1`, "-pix_fmt", "rgb24", "-f", "rawvideo");
  return Array.from({ length: b.length / 3 }, (_, i) => [...b.subarray(i * 3, i * 3 + 3)]);
}

/** Checks that flashes and beeps come together, and returns the usual colour. */
function checkSync(file, crop = "64:64:320:180") {
  const seen = colours(file, crop);
  const bright = seen.map(([, g]) => g > 128);
  const flashes = bright.flatMap((b, i) => (b && i > 0 && !bright[i - 1] ? [i / 30] : []));
  const pcm = ffmpeg("-i", file, "-ac", "1", "-ar", "8000", "-f", "s16le");
  const loud = Array.from({ length: Math.floor(pcm.length / 16) }, (_, ms) => {
    let top = 0;
    for (let i = 0; i < 8; i++) top = Math.max(top, Math.abs(pcm.readInt16LE((ms * 8 + i) * 2)));
    return top > 3_000;
  });
  const beeps = loud.flatMap((l, i) => (l && !loud.slice(Math.max(0, i - 100), i).some(Boolean) ? [i / 1_000] : []));
  const pairs = flashes.flatMap((f) => {
    const nearest = beeps.reduce((a, b) => (Math.abs(b - f) < Math.abs(a - f) ? b : a), Infinity);
    return Math.abs(nearest - f) < 0.5 ? [Math.round((nearest - f) * 1_000)] : [];
  });
  console.log(path(file).split(/[\\/]/).pop(), "beeps after flashes, in ms:", pairs.join(" "));
  assert.ok(pairs.length >= 5 && pairs.length >= flashes.length - 2, `${flashes} / ${beeps}`);
  assert.ok(pairs.every((ms) => Math.abs(ms) < 80), pairs.join(" "));
  // The rest must be silent. A bad decoder cracks when a sender pauses.
  assert.ok(beeps.length <= flashes.length + 1, `stray sounds: ${flashes} / ${beeps}`);
  // Not the first ones, which browsers send in low quality.
  return seen.filter(([, g]) => g < 100).at(-10);
}

const complete = (api, id, ms) =>
  until(`recording ${id}`, async () => {
    const r = await api.getRecording(id);
    if (r?.status === "failed") throw new Error(r.error);
    return r?.status === "complete" && r;
  }, ms);

const near = (a, b, by) => a.every((x, i) => Math.abs(x - b[i]) <= by);

describe("recording browsers", { concurrency: true }, () => {
  test("composed, source and raw recordings keep sound, picture and colour", async () => {
    const server = await serve(temporaryFolder());
    const { api, dir } = server;
    try {
      const room = "studio";
      const [, bob] = await pair(server, room);
      const size = { width: 1280, height: 720, showNames: false };
      const start = (options) => api.startRecording(room, options);
      const ids = await Promise.all([
        start({ ...size, layout: { type: "grid" }, path: "grid.mp4" }),
        start({ ...size, mode: "source", identity: "ann", path: "source.mp4" }),
        start({ mode: "raw", path: "talk.mkraw" }),
      ]);
      await wait(10_000);
      // What Bob's browser shows for Ann, between flashes.
      const shown = await bob.eval(async () => {
        const v = document.querySelector('[data-identity="ann"] video');
        const g = Object.assign(document.createElement("canvas"), { width: 1, height: 1 }).getContext("2d");
        let seen;
        for (let i = 0; i < 20 && !(seen?.[1] < 100); i++) {
          g.drawImage(v, 0, 0, 1, 1);
          seen = [...g.getImageData(0, 0, 1, 1).data].slice(0, 3);
          await new Promise((r) => setTimeout(r, 50));
        }
        return seen;
      });
      const frames = () => bob.eval(() => document.querySelector('[data-identity="ann"] video').getVideoPlaybackQuality().totalVideoFrames);
      const before = await frames();
      await wait(1_000);
      assert.ok((await frames()) - before > 15, "Bob's picture of Ann stands still");
      await Promise.all(ids.map((id) => api.stopRecording(room, id)));
      const done = await Promise.all(ids.map((id) => complete(api, id)));
      for (const r of done) assert.ok(r.durationMs > 8_500 && r.durationMs < 14_000, JSON.stringify(r));

      const later = await api.renderRecording("talk.mkraw", { ...size, layout: { type: "pinned", identity: "ann" }, path: "later.mp4" }, room);
      await complete(api, later.id);
      const file = (name) => path(dir, name);
      const recorded = [checkSync(file("grid.mp4")), checkSync(file("source.mp4")), checkSync(file("later.mp4"))];
      console.log("red in the browser:", shown, "in the files:", JSON.stringify(recorded));
      for (const c of recorded) assert.ok(near(c, shown, 10), `${c} instead of ${shown}`);
      // Bob is in the other half, and moves.
      const other = colours(file("grid.mp4"), "300:300:810:210").map(String);
      assert.ok(new Set(other).size > 20);
      const [video] = probe(file("source.mp4")).streams;
      assert.equal(video.codec_name, "h264");
    } finally {
      await server.kill();
    }
  });

  test("VP8 cameras can be seen and recorded", async () => {
    const server = await serve(temporaryFolder());
    const { api, dir } = server;
    try {
      const room = "vp8";
      await api.createRoom(room, { codecs: ["vp8"] });
      const [ann] = await pair(server, room);
      const codecs = await ann.eval(async () => {
        const found = [];
        (await window.room.publisher.connection.getStats()).forEach((s) => s.type === "codec" && found.push(s.mimeType));
        return found;
      });
      assert.ok(codecs.includes("video/VP8") && !codecs.includes("video/H264"), codecs.join());
      const options = { width: 1280, height: 720, showNames: false };
      const [live, source] = await Promise.all([
        api.startRecording(room, { ...options, layout: { type: "grid" }, path: "vp8.mp4" }),
        api.startRecording(room, { ...options, mode: "source", identity: "ann", path: "vp8-source.mp4" }),
      ]);
      await wait(9_000);
      await Promise.all([live, source].map((id) => api.stopRecording(room, id)));
      await Promise.all([live, source].map((id) => complete(api, id)));
      const red = [checkSync(path(dir, "vp8.mp4")), checkSync(path(dir, "vp8-source.mp4"))];
      for (const [r, g, b] of red) assert.ok(r > 225 && g < 30 && b < 30, JSON.stringify(red));
    } finally {
      await server.kill();
    }
  });

  test("a recording survives a killed server", async () => {
    let server = await serve(temporaryFolder());
    const { dir, ports } = server;
    try {
      const room = "crash";
      const ann = await join(chrome, app, server, { name: "ann", room, role: "host", media: "off" });
      await ann.joined();
      await ann.eval(flashAndBeep);
      const layout = { type: "single-speaker" };
      const id = await server.api.startRecording(room, { width: 640, height: 360, layout, showNames: false, path: "crash.mp4" });
      const raw = await server.api.startRecording(room, { mode: "raw", path: "crash.mkraw" });
      await wait(14_000);
      await server.kill();
      await ann.close();
      assert.ok(!existsSync(path(dir, "crash.mp4")));
      // A server only takes over files that nobody has written to for a while.
      await wait(16_000);
      server = await serve(dir, ports);
      const [r] = await Promise.all([complete(server.api, id, 20_000), complete(server.api, raw, 20_000)]);
      console.log("saved", r.durationMs, "ms of about 14000");
      assert.ok(r.durationMs > 8_000, JSON.stringify(r));
      checkSync(path(dir, "crash.mp4"));
      const seconds = Number(probe(path(dir, "crash.mp4")).format.duration);
      assert.ok(Math.abs(seconds * 1_000 - r.durationMs) < 200);
      const later = await server.api.renderRecording("crash.mkraw", { width: 640, height: 360, showNames: false, path: "later.mp4" });
      await complete(server.api, later.id);
      checkSync(path(dir, "later.mp4"));
    } finally {
      await server.kill();
    }
  });
});
