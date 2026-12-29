// Stands between browsers and the server's media ports, and behaves badly on request.
import dgram from "node:dgram";
import net from "node:net";
import { networkInterfaces } from "node:os";
import { freePort } from "./harness.mjs";

// Browsers rank addresses by network, and put loopback last for UDP only.
const host = Object.values(networkInterfaces()).flat()
  .find((a) => a.family === "IPv4" && !a.internal && !a.address.startsWith("169.254."))?.address ?? "127.0.0.1";

/**
 * Change `udp` and `tcp` at any time. For UDP: `loss` (0 to 1), `delay` and `jitter` in
 * milliseconds, `kbps` for the way to the browsers, and `down`. For TCP: `down`.
 */
export async function badNetwork() {
  const rules = { udp: { loss: 0, delay: 0, jitter: 0, kbps: Infinity, down: false }, tcp: { down: false } };
  const ports = { udp: await freePort(), tcp: await freePort(), http: await freePort() };
  const front = { udp: await freePort(), tcp: await freePort() };

  const outside = dgram.createSocket("udp4");
  const clients = new Map();
  let busyUntil = 0;
  let closed = false;
  const pass = (path, bytes, limited, send) => {
    const { loss, delay, jitter, kbps, down } = rules.udp;
    if (down || Math.random() < loss) return;
    let wait = delay + Math.random() * jitter;
    if (limited && kbps < Infinity) {
      const now = performance.now();
      // A router's queue: a third of a second, then packets fall out.
      if (busyUntil - now > 300) return;
      busyUntil = Math.max(busyUntil, now) + (bytes.length * 8) / kbps;
      wait += busyUntil - now;
    }
    // Networks delay packets, but rarely reorder them.
    const at = (path.last = Math.max(path.last ?? 0, performance.now() + wait));
    const go = () => closed || send();
    if (wait > 0) setTimeout(go, at - performance.now());
    else go();
  };
  outside.on("message", (m, from) => {
    const id = `${from.address}:${from.port}`;
    let inside = clients.get(id);
    if (!inside) {
      inside = dgram.createSocket("udp4");
      inside.on("error", () => {});
      const down = {};
      inside.up = {};
      inside.on("message", (m) => pass(down, m, true, () => outside.send(m, from.port, from.address)));
      clients.set(id, inside);
    }
    pass(inside.up, m, false, () => inside.send(m, ports.udp, "127.0.0.1"));
  });
  outside.on("error", () => {});
  outside.bind(front.udp, host);

  const sockets = new Set();
  const listener = net.createServer((a) => {
    if (rules.tcp.down) return a.destroy();
    const b = net.connect(ports.tcp, "127.0.0.1");
    for (const [x, y] of [[a, b], [b, a]]) {
      sockets.add(x);
      x.pipe(y);
      x.on("error", () => {});
      x.on("close", () => (sockets.delete(x), y.destroy()));
    }
  });
  listener.listen(front.tcp, host);

  return {
    ...rules,
    ports,
    env: { MEETKIT_UDP_ADVERTISE: `${host}:${front.udp}`, MEETKIT_TCP_ADVERTISE: `${host}:${front.tcp}` },
    /** Break every TCP connection. New ones work unless `tcp.down` is set. */
    cut: () => sockets.forEach((s) => s.destroy()),
    close() {
      closed = rules.tcp.down = true;
      this.cut();
      listener.close();
      outside.close();
      clients.forEach((c) => c.close());
    },
  };
}
