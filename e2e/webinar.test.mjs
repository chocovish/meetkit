import assert from "node:assert/strict";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join as path } from "node:path";
import { after, before, test } from "node:test";
import { join, startApp, startBrowser, startServer, until } from "./harness.mjs";

let server, app, chrome, edge;
before(async () => {
  const dir = await mkdtemp(path(tmpdir(), "meetkit-"));
  server = await startServer({ MEETKIT_RECORDING: "on", MEETKIT_RECORDING_DIR: dir });
  [app, chrome, edge] = await Promise.all([startApp(server), startBrowser("chrome"), startBrowser("msedge")]);
});
after(() => Promise.allSettled([chrome?.close(), edge?.close(), app?.close(), server?.kill()]));

const page = "webinar.html";

/** Waits for the HLS stream to play, and tells about it. */
const watches = (viewer, ms = 30_000) =>
  until("the stream to play", () =>
    viewer.eval(async () => {
      const v = document.querySelector("video.stream");
      if (!v?.videoWidth) return null;
      const from = v.currentTime;
      const heard = v.webkitAudioDecodedByteCount;
      await new Promise((r) => setTimeout(r, 1_500));
      const moved = v.currentTime - from;
      if (moved < 1 || v.webkitAudioDecodedByteCount <= heard) return null;
      return { width: v.videoWidth, behind: v.seekable.end(0) - v.currentTime, muted: v.muted };
    }), ms);

test("a webinar with direct viewers, stream viewers and a promotion", async () => {
  const room = "launch";
  const host = await join(chrome, app, server, { name: "ann", room, role: "host" }, page);
  await host.joined();
  const [direct, stream, blocked] = await Promise.all([
    join(edge, app, server, { name: "bob", room }, page),
    join(chrome, app, server, { name: "eve", room, delivery: "hls" }, page),
    // Only a TURN server could help, and there is none: nothing gets through.
    join(edge, app, server, { name: "joe", room, transport: "relay" }, page),
  ]);
  await Promise.all([direct, stream, blocked].map((v) => v.joined()));
  await direct.page.getByText("The webinar hasn't started yet.").waitFor();
  assert.equal(await direct.eval(() => window.room.participants.size), 0, "backstage is private");
  await host.page.getByText("3 watching").waitFor();

  await host.click("Go live");
  await direct.sees("ann");
  const [chosen, fallen] = await Promise.all([watches(stream), watches(blocked)]);
  for (const s of [chosen, fallen]) assert.equal(s.width, 1280);
  console.log("behind the newest segment:", chosen.behind, fallen.behind);
  const delivery = (v) => v.eval(() => window.room.delivery);
  assert.deepEqual(await Promise.all([direct, stream, blocked].map(delivery)), ["webrtc", "hls", "hls"]);
  assert.equal(await stream.eval(() => window.room.subscriber.connection), undefined);

  // Stream viewers take part like anyone else.
  await stream.page.getByLabel("Question").fill("When?");
  await stream.page.getByLabel("Question").press("Enter");
  await direct.click("Upvote");
  await host.page.getByRole("button", { name: "Upvote" }).filter({ hasText: "1" }).waitFor();
  await host.click("Start a poll");
  await stream.click("Great");
  await host.page.getByText("1 of 1").waitFor();

  // On stage there is no delay.
  await host.page.getByRole("listitem").filter({ hasText: "eve" }).getByRole("button", { name: "Bring on stage" }).click();
  await stream.sees("ann");
  assert.equal(await delivery(stream), "webrtc");
  await stream.click("Camera");
  await Promise.all([host.sees("eve"), direct.sees("eve")]);
  assert.ok(await watches(blocked), "the stream goes on");

  await host.click("End for everyone");
  await direct.page.getByText("ended").waitFor();
  assert.deepEqual([host, direct, stream].flatMap((v) => v.problems), []);
});

test("sound that the browser blocks starts with a click", async () => {
  const strict = await startBrowser("chrome", ["--autoplay-policy=document-user-activation-required"]);
  try {
    const room = "quiet";
    const host = await join(chrome, app, server, { name: "ann", room, role: "host" }, page);
    await host.joined();
    await host.click("Go live");
    const viewer = await join(strict, app, server, { name: "eve", room, delivery: "hls" }, page);
    // Looking into the page counts as a click, so only watch its traffic at first.
    await viewer.page.waitForResponse((r) => r.url().endsWith(".m4s"));
    await new Promise((r) => setTimeout(r, 2_000));
    await viewer.page.getByRole("button", { name: "Turn on sound" }).waitFor();
    assert.equal((await watches(viewer)).muted, true, "the picture plays without sound");
    await viewer.click("Turn on sound");
    assert.equal((await watches(viewer)).muted, false);
  } finally {
    await strict.close();
  }
});
