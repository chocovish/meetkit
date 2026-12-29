import assert from "node:assert/strict";
import { after, before, describe, test } from "node:test";
import { join, startApp, startBrowser, startServer, until } from "./harness.mjs";

let server, app, chrome, edge;
before(async () => {
  [server, app, chrome, edge] = await Promise.all([
    startServer(),
    startApp(),
    startBrowser("chrome"),
    startBrowser("msedge"),
  ]);
});
after(() => Promise.allSettled([chrome?.close(), edge?.close(), app?.close(), server?.kill()]));

/** Two people in a room of their own. */
async function pair(room, extra = {}) {
  const [ann, bob] = await Promise.all([
    join(chrome, app, server, { name: "ann", room, role: "host", ...extra }),
    join(edge, app, server, { name: "bob", room, ...extra }),
  ]);
  await Promise.all([ann.joined(), bob.joined()]);
  return [ann, bob];
}

describe("meetings", { concurrency: true }, () => {
  test("two browsers see and hear each other, mute, and share a screen", async () => {
    const [ann, bob] = await pair("basics");
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
    // The fake microphone beeps once a second.
    await until("ann to hear bob", () =>
      ann.eval(() => window.room.activeSpeakers.some((p) => p.identity === "bob")));
    await until("sound to come out", () =>
      ann.eval(async () => {
        const pc = window.room.subscriber.connection;
        let energy = 0;
        (await pc.getStats()).forEach((s) => (energy += s.kind === "audio" ? (s.totalAudioEnergy ?? 0) : 0));
        return energy > 0.0001;
      }));

    await bob.click("Camera");
    await until("bob's avatar", () => ann.page.locator('[data-identity="bob"] .avatar').isVisible());
    const live = () => bob.eval(() => window.room.localParticipant.camera.mediaStreamTrack?.readyState);
    assert.equal(await live(), undefined, "muting releases the camera");
    await bob.click("Camera");
    await ann.sees("bob");

    await ann.click("Share screen");
    await bob.sees("ann", "screenShare");
    await ann.click("Share screen");
    await until("the share to end", async () =>
      (await bob.page.locator('[data-source="screenShare"]').count()) === 0);
    // Again, to reuse the connection's old slot.
    await ann.click("Share screen");
    await bob.sees("ann", "screenShare");
    assert.deepEqual([...ann.problems, ...bob.problems], []);
  });

  test("video size follows the size on screen", async () => {
    const [ann, bob] = await pair("adaptive");
    const tile = '[data-identity="ann"] video';
    const width = () => bob.eval((q) => document.querySelector(q)?.videoWidth, tile);
    const resize = (w) =>
      bob.eval(([q, w]) => {
        const v = document.querySelector(q);
        v.style.cssText = `position:fixed;inset:auto;width:${w}px;height:${(w * 9) / 16}px`;
      }, [tile, w]);
    await bob.sees("ann");
    await resize(1200);
    await until("full size", async () => (await width()) >= 960, 30_000).catch(async (e) => {
      // A browser that is short of CPU doesn't make large video in the first place.
      const sent = await ann.eval(async () =>
        [...(await window.room.publisher.connection.getStats()).values()]
          .filter((s) => s.type === "outbound-rtp" && s.kind === "video")
          .map((s) => [s.rid, s.active, s.frameWidth, s.framesPerSecond, s.qualityLimitationReason].join(" ")));
      throw new Error(`${e.message}; bob gets ${await width()}, ann sends ${sent.join(", ")}`);
    });
    await resize(150);
    await until("a small size", async () => (await width()) <= 340);
    // Nobody watches the large ones now, so ann's browser stops making them.
    await until("ann to stop sending large video", () =>
      ann.eval(() =>
        window.room.publisher.connection.getSenders()
          .filter((s) => s.track?.kind === "video")
          .flatMap((s) => s.getParameters().encodings)
          .filter((e) => e.active).length === 1));
    await bob.eval((q) => (document.querySelector(q).style.display = "none"), tile);
    await until("ann to stop sending video", () =>
      ann.eval(() =>
        window.room.publisher.connection.getSenders()
          .filter((s) => s.track?.kind === "video")
          .flatMap((s) => s.getParameters().encodings)
          .every((e) => !e.active)));
  });

  test("chat, hands and moderation", async () => {
    const [ann, bob] = await pair("social");
    await bob.page.getByLabel("Message").fill("hello");
    await bob.page.getByLabel("Message").press("Enter");
    await ann.page.getByText("hello").waitFor();
    await bob.click("Raise hand");
    await ann.page.getByText("✋").waitFor();

    const mic = () => bob.eval(() => window.room.localParticipant.isMicrophoneOn);
    await until("bob's microphone", mic);
    await ann.eval(() => window.room.moderate({ type: "mute", identity: "bob", source: "microphone" }));
    await until("the forced mute", async () => !(await mic()));
    const refused = await bob.eval(() =>
      window.room.moderate({ type: "remove", identity: "ann" }).then(() => "", (e) => e.message));
    assert.match(refused, /./);
    await ann.click("Remove");
    await bob.page.getByText("A moderator removed you.").waitFor();
    await until("bob to be gone", () => ann.eval(() => window.room.participants.size === 0));
  });

  test("a dropped WebSocket doesn't interrupt anything", async () => {
    const [ann, bob] = await pair("resume");
    await ann.sees("bob");
    const connection = () => bob.eval(() => (window.pc ??= window.room.publisher.connection) === window.room.publisher.connection);
    await connection();
    await bob.eval(() => window.room.signal.ws.close());
    await until("reconnecting", () => bob.eval(() => window.room.state === "connected" && window.room.signal.isOpen));
    assert.ok(await connection(), "media connections are kept");
    await ann.sees("bob");
    assert.equal(await ann.eval(() => window.room.participants.size), 1);
  });

  test("lost media connections are rebuilt", async () => {
    const [ann, bob] = await pair("repair");
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
    await bob.eval(() => {
      window.old = window.room.publisher.connection;
      void window.room.publisher.rebuild();
      window.room.signal.send({ type: "restartIce", fresh: true });
    });
    await until("a new connection", () => bob.eval(() => window.room.publisher.connection !== window.old));
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
  });

  test("everything works over UDP alone", async () => {
    const [ann, bob] = await pair("udp", { transport: "udp" });
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
    const info = await ann.eval(() => window.room.connectionInfo());
    assert.deepEqual([info.sending.transport, info.receiving.transport], ["udp", "udp"]);
  });

  test("everything works over TCP alone", async () => {
    const [ann, bob] = await pair("tcp", { transport: "tcp" });
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
    const info = await ann.eval(() => window.room.connectionInfo());
    assert.deepEqual([info.sending.transport, info.receiving.transport], ["tcp", "tcp"]);
  });

  test("the network check finds both ways", async () => {
    const [ann] = await pair("check");
    const result = await ann.eval(async (server) => {
      const q = new URLSearchParams({ room: "throwaway", name: "probe", role: "speaker" });
      const { token } = await (await fetch(`/api/token?${q}`)).json();
      return window.checkNetwork(server, token);
    }, server.url);
    assert.ok(result.ok && result.udp && result.tcp, JSON.stringify(result));
  });
});

test("people return by themselves after the server restarts", async () => {
  let own = await startServer();
  try {
    const params = { room: "restart" };
    const [ann, bob] = await Promise.all([
      join(chrome, app, own, { name: "ann", ...params }),
      join(edge, app, own, { name: "bob", ...params }),
    ]);
    await Promise.all([ann.sees("bob"), bob.sees("ann")]);
    await own.kill();
    await until("noticing", () => ann.eval(() => window.room.state === "reconnecting"));
    own = await startServer({}, own.ports);
    await Promise.all([ann.sees("bob", "camera", 30_000), bob.sees("ann", "camera", 30_000)]);
  } finally {
    await own.kill();
  }
});
