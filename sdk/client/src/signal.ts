import { DisconnectedError, MeetKitError } from "./errors.js";
import type { AutoSubscribe, ClientMessage, Delivery, DisconnectReason, ServerMessage } from "./protocol.gen.js";
import { PROTOCOL_VERSION } from "./protocol.gen.js";

export type JoinedMessage = Extract<ServerMessage, { type: "joined" }>;

interface JoinHow {
  autoSubscribe: AutoSubscribe;
  delivery: Delivery;
  resume?: string;
}

interface Pending {
  resolve: (created: string | undefined) => void;
  reject: (e: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

const REQUEST_TIMEOUT = 10_000;
/** Connecting takes this long at most before we try again. */
const OPEN_TIMEOUT = 10_000;

/** Accepts http(s) and ws(s) addresses, with or without a path. */
export function signalUrl(server: string): string {
  const url = new URL(server);
  url.protocol = url.protocol.replace("http", "ws");
  url.pathname = url.pathname.replace(/\/$/, "") + "/rtc";
  return url.toString();
}

/** One WebSocket. A reconnect makes a new one. */
export class SignalClient {
  onmessage: (m: ServerMessage) => void = () => {};
  /** `reason` is set when the server said why. */
  onclose: (reason?: DisconnectReason, message?: string) => void = () => {};
  /** Round trip to the server in milliseconds. */
  rtt = 0;

  private ws?: WebSocket;
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private pinger?: ReturnType<typeof setInterval>;
  private lastSeen = 0;
  private closed = false;
  private goodbye?: { reason: DisconnectReason; message?: string };

  /** Opens the socket and sends `join`. The answer arrives through `onmessage`. */
  open(server: string, token: string, how: JoinHow): Promise<void> {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(signalUrl(server));
      this.ws = ws;
      const timer = setTimeout(() => {
        reject(new MeetKitError("The server did not answer."));
        this.close();
      }, OPEN_TIMEOUT);
      ws.onopen = () => {
        clearTimeout(timer);
        this.send({ type: "join", token, protocol: PROTOCOL_VERSION, ...how });
        resolve();
      };
      ws.onmessage = (e) => this.receive(JSON.parse(e.data as string) as ServerMessage);
      ws.onclose = () => {
        clearTimeout(timer);
        reject(new MeetKitError("Could not connect to the server."));
        this.finish();
      };
    });
  }

  get isOpen(): boolean {
    return !this.closed && this.ws?.readyState === WebSocket.OPEN;
  }

  send(message: ClientMessage): void {
    if (this.isOpen) this.ws!.send(JSON.stringify(message));
  }

  /** Send and wait for the server to accept or refuse. */
  request(message: ClientMessage): Promise<string | undefined> {
    if (!this.isOpen) return Promise.reject(new MeetKitError("Not connected."));
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new MeetKitError("The server did not answer in time."));
      }, REQUEST_TIMEOUT);
      this.pending.set(id, { resolve, reject, timer });
      this.ws!.send(JSON.stringify({ id, ...message }));
    });
  }

  startPings(seconds: number): void {
    clearInterval(this.pinger);
    this.lastSeen = performance.now();
    const ping = () => {
      // Two missed answers: the network is gone, whatever the socket believes.
      if (performance.now() - this.lastSeen > seconds * 2_000 + 5_000) return this.close();
      this.send({ type: "ping", t: performance.now() });
    };
    this.pinger = setInterval(ping, seconds * 1_000);
    ping();
  }

  close(): void {
    this.ws?.close();
    // A dead network can take minutes to report the close, so don't wait for it.
    this.finish();
  }

  private receive(m: ServerMessage): void {
    if (this.closed) return;
    this.lastSeen = performance.now();
    if (m.type === "pong") {
      this.rtt = performance.now() - m.t;
      return;
    }
    if (m.type === "ack") {
      const p = this.pending.get(m.id);
      this.pending.delete(m.id);
      if (!p) return;
      clearTimeout(p.timer);
      if (m.error !== undefined) p.reject(new MeetKitError(m.error));
      else p.resolve(m.created);
      return;
    }
    if (m.type === "disconnected") this.goodbye = { reason: m.reason, message: m.message };
    this.onmessage(m);
  }

  private finish(): void {
    if (this.closed) return;
    this.closed = true;
    clearInterval(this.pinger);
    const error = this.goodbye
      ? new DisconnectedError(this.goodbye.reason, this.goodbye.message)
      : new MeetKitError("The connection was lost.");
    for (const p of this.pending.values()) {
      clearTimeout(p.timer);
      p.reject(error);
    }
    this.pending.clear();
    this.onclose(this.goodbye?.reason, this.goodbye?.message);
  }
}
