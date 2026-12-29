import assert from "node:assert/strict";
import { after, before, describe, test } from "node:test";
import { join, startApp, startBrowser, startServer, until } from "./harness.mjs";
import { badNetwork } from "./relay.mjs";

let app, chrome, edge;
before(async () => {
  [app, chrome, edge] = await Promise.all([startApp(), startBrowser("chrome"), startBrowser("msedge")]);
});
after(() => Promise.allSettled([chrome?.close(), edge?.close(), app?.close()]));

/** Runs a call between Ann and Bob over a network that `spoil` can harm before it starts. */
async function call(spoil, params, during) {
  const network = await badNetwork();
  spoil(network);
  const server = await startServer(network.env, network.ports);
  try {
    const room = "r";
    const [ann, bob] = await Promise.all([
      join(chrome, app, server, { name: "ann", room, role: "host", ...params.ann }),
      join(edge, app, server, { name: "bob", room, ...params.bob }),
    ]);
    await Promise.all([ann.joined(), bob.joined()]);
    await during(ann, bob, network);
    await Promise.all([ann.close(), bob.close()]);
  } finally {
    await server.kill();
    network.close();
  }
}

const receives = (who) => who.eval(async () => (await window.room.connectionInfo()).receiving?.transport);

/** What someone experiences over some seconds. */
const experience = (who, seconds) =>
  who.eval(async (seconds) => {
    const read = async () => {
      const all = { frames: 0, freezes: 0, concealed: 0, samples: 0, width: 0, lost: 0, bytes: 0 };
      (await window.room.subscriber.connection.getStats()).forEach((s) => {
        if (s.type !== "inbound-rtp") return;
        all.lost += s.packetsLost;
        all.bytes += s.bytesReceived;
        if (s.kind === "video") {
          all.frames += s.framesDecoded ?? 0;
          all.freezes += s.totalFreezesDuration ?? 0;
          all.width = Math.max(all.width, s.frameWidth ?? 0);
        } else {
          all.concealed += (s.concealedSamples ?? 0) - (s.silentConcealedSamples ?? 0);
          all.samples += s.totalSamplesReceived ?? 0;
        }
      });
      return all;
    };
    const a = await read();
    await new Promise((r) => setTimeout(r, seconds * 1_000));
    const b = await read();
    return {
      fps: (b.frames - a.frames) / seconds,
      frozen: b.freezes - a.freezes,
      patchedSound: (b.concealed - a.concealed) / (b.samples - a.samples || 1),
      kbps: ((b.bytes - a.bytes) * 8) / 1_000 / seconds,
      width: b.width,
      lost: b.lost - a.lost,
    };
  }, seconds);

describe("networks", { concurrency: true }, () => {
  test("UDP is used when it works", () =>
    call(() => {}, {}, async (ann, bob) => {
      await Promise.all([ann.sees("bob"), bob.sees("ann")]);
      assert.equal(await receives(ann), "udp");
      assert.equal(await receives(bob), "udp");
    }));

  test("5% loss with 80 to 110 ms of delay each way", () =>
    call((n) => Object.assign(n.udp, { loss: 0.05, delay: 80, jitter: 30 }), { ann: { transport: "udp" }, bob: { transport: "udp" } },
      async (ann, bob) => {
        await Promise.all([ann.sees("bob"), bob.sees("ann")]);
        // It takes some seconds to notice the loss and adapt.
        await new Promise((r) => setTimeout(r, 6_000));
        // Losses come at random, so look at both people for a while.
        const both = await Promise.all([ann, bob].map((p) => experience(p, 20)));
        console.log("lossy:", JSON.stringify(both));
        const mean = (k) => (both[0][k] + both[1][k]) / 2;
        assert.ok(mean("fps") > 14 && mean("frozen") < 2.5 && mean("patchedSound") < 0.03, JSON.stringify(both));
      }));

  test("a slow connection gets less video, and everything keeps moving", () =>
    call(() => {}, { bob: { media: "off", transport: "udp" } }, async (ann, bob, network) => {
      await bob.sees("ann");
      network.udp.kbps = 220;
      console.log("slowing down:", JSON.stringify(await experience(bob, 8)));
      const e = await experience(bob, 8);
      console.log("slow:", JSON.stringify(e));
      assert.ok(e.kbps < 230 && e.patchedSound < 0.05 && e.fps > 8 && e.frozen < 1, JSON.stringify(e));
    }));

  // Ann sends over TCP, which isn't delayed here. What a browser dares to upload is its own decision.
  test("delay that varies costs no quality", () =>
    call((n) => Object.assign(n.udp, { delay: 20, jitter: 40 }), { ann: { transport: "tcp" }, bob: { media: "off", transport: "udp" } },
      async (ann, bob) => {
        await bob.sees("ann");
        const tile = '[data-identity="ann"] video';
        await bob.eval((q) => {
          document.querySelector(q).style.cssText = "position:fixed;inset:auto;width:1200px;height:675px";
        }, tile);
        const width = () => bob.eval((q) => document.querySelector(q).videoWidth, tile);
        await until("full size", async () => (await width()) >= 960, 12_000);
        for (let i = 0; i < 16; i++) {
          await new Promise((r) => setTimeout(r, 500));
          assert.ok((await width()) >= 960, `${await width()} wide after ${i / 2} seconds`);
        }
      }));

  // Hardly anything is sent, so the network looks far slower than it is.
  test("a nearly still picture keeps moving when the delay varies", () =>
    call(() => {}, { ann: { media: "off" }, bob: { media: "off", transport: "udp" } }, async (ann, bob, network) => {
      await ann.eval(() => {
        const canvas = Object.assign(document.createElement("canvas"), { width: 1280, height: 720 });
        const g = canvas.getContext("2d");
        let n = 0;
        setInterval(() => {
          g.fillStyle = "#246";
          g.fillRect(0, 0, 1280, 720);
          g.fillStyle = "#fff";
          g.fillRect((n++ * 4) % 1200, 340, 40, 40);
        }, 33);
        const media = canvas.captureStream(30).getVideoTracks()[0];
        return window.room.localParticipant.publishTrack(new window.LocalTrack("camera", media, {})).then(() => {});
      });
      await bob.sees("ann");
      Object.assign(network.udp, { delay: 20, jitter: 60 });
      const seconds = [];
      for (let i = 0; i < 8; i++) seconds.push(await experience(bob, 2));
      console.log("still picture, fps:", seconds.map((e) => e.fps).join(" "), "kbps:", seconds.map((e) => Math.round(e.kbps)).join(" "));
      assert.ok(seconds.every((e) => e.fps > 8), JSON.stringify(seconds));
    }));

  test("a firewall that swallows UDP", () =>
    call((n) => (n.udp.down = true), {}, async (ann, bob) => {
      const t = Date.now();
      await Promise.all([ann.sees("bob"), bob.sees("ann")]);
      console.log("pictures over TCP after", Date.now() - t, "ms");
      assert.equal(await receives(ann), "tcp");
    }));

  test("UDP stops working during the call", () =>
    call(() => {}, {}, async (ann, bob, network) => {
      await Promise.all([ann.sees("bob"), bob.sees("ann")]);
      network.udp.down = true;
      const t = Date.now();
      await new Promise((r) => setTimeout(r, 1_000));
      await Promise.all([ann.sees("bob", "camera", 40_000), bob.sees("ann", "camera", 40_000)]);
      console.log("back after", Date.now() - t, "ms");
      assert.equal(await receives(bob), "tcp");
    }));

  test("every connection breaks for five seconds", () =>
    call((n) => (n.udp.down = true), {}, async (ann, bob, network) => {
      await Promise.all([ann.sees("bob"), bob.sees("ann")]);
      network.tcp.down = true;
      network.cut();
      await new Promise((r) => setTimeout(r, 5_000));
      network.tcp.down = false;
      const t = Date.now();
      await Promise.all([ann.sees("bob", "camera", 40_000), bob.sees("ann", "camera", 40_000)]);
      console.log("back after", Date.now() - t, "ms");
    }));
});
