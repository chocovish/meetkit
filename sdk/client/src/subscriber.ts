import { watchConnection } from "./connection.js";
import type { ServerMessage, SlotMapping } from "./protocol.gen.js";
import { limitTransport, type Transport } from "./sdp.js";
import type { SignalClient } from "./signal.js";

type Offer = Extract<ServerMessage, { type: "subscriberOffer" }>;

/** The connection that carries everyone else's media to you. */
export class Subscriber {
  onfailed: () => void = () => {};
  onconnected: () => void = () => {};
  /** Slots were reassigned, or a slot's media became available. */
  onslots: () => void = () => {};

  private pc?: RTCPeerConnection;
  private slots: SlotMapping[] = [];
  private busy: Promise<void> = Promise.resolve();
  private tuner?: ReturnType<typeof setInterval>;
  /** Repaired and lost packets at the last look. */
  private trouble = { bad: 0, all: 0 };

  constructor(
    private signal: () => SignalClient,
    private config: () => RTCConfiguration,
    private transport: Transport,
  ) {}

  get connection(): RTCPeerConnection | undefined {
    return this.pc;
  }

  onOffer(offer: Offer): Promise<void> {
    let pc: RTCPeerConnection | undefined;
    const accept = () => this.accept(offer, () => (pc = this.pc));
    this.busy = this.busy.then(accept).catch((e) => {
      // Closed while we were busy.
      if (this.pc !== pc) return;
      console.error("[meetkit] could not set up receiving", e);
      this.onfailed();
    });
    return this.busy;
  }

  onSlots(slots: SlotMapping[]): void {
    this.slots = slots;
    this.onslots();
  }

  /** Every slot with its current owner, if any. */
  *assigned(): Generator<{ slot: SlotMapping; receiver: RTCRtpReceiver }> {
    const byMid = new Map(this.pc?.getTransceivers().map((t) => [t.mid, t.receiver]));
    for (const slot of this.slots) {
      const receiver = byMid.get(slot.mid);
      if (receiver) yield { slot, receiver };
    }
  }

  close(): void {
    clearInterval(this.tuner);
    this.tuner = undefined;
    this.pc?.close();
    this.pc = undefined;
    this.slots = [];
  }

  private async accept(offer: Offer, started: () => void): Promise<void> {
    if (offer.fresh || !this.pc) {
      this.pc?.close();
      const pc = (this.pc = new RTCPeerConnection(this.config()));
      watchConnection(pc, () => this.pc === pc, {
        lost: () => this.onfailed(),
        connected: () => this.onconnected(),
      });
      pc.onicecandidate = (e) => {
        if (e.candidate?.candidate) {
          const { candidate } = e.candidate;
          this.signal().send({ type: "candidate", target: "subscriber", candidate });
        }
      };
    }
    const pc = this.pc;
    this.tuner ??= setInterval(() => void this.tune(), 3_000);
    started();
    await pc.setRemoteDescription({ type: "offer", sdp: limitTransport(offer.sdp, this.transport) });
    const answer = await pc.createAnswer();
    await pc.setLocalDescription(answer);
    if (this.pc !== pc) return;
    this.signal().send({ type: "answer", offerId: offer.offerId, sdp: answer.sdp! });
    this.onslots();
  }

  /**
   * Browsers show pictures as soon as they can, so on a slow connection every lost packet is a
   * freeze until it has been sent again. If that happens, wait long enough for repairs. Sound and
   * pictures wait equally, which keeps them together.
   */
  private async tune(): Promise<void> {
    const pc = this.pc;
    if (!pc) return;
    let [bad, all, rtt] = [0, 0, 0];
    (await pc.getStats()).forEach((s: Record<string, number> & { type: string; nominated?: boolean }) => {
      if (s.type === "inbound-rtp") {
        bad += (s.packetsLost ?? 0) + (s.nackCount ?? 0);
        all += s.packetsReceived ?? 0;
      }
      if (s.type === "candidate-pair" && s.nominated) rtt = Math.max(rtt, s.currentRoundTripTime ?? 0);
    });
    const loss = (bad - this.trouble.bad) / Math.max(1, all - this.trouble.all);
    this.trouble = { bad, all };
    // Below this, repairs arrive in time anyway.
    const wanted = loss > 0.01 && rtt > 0.06 ? Math.min(400, Math.round(rtt * 1_300 + 40)) : null;
    for (const { receiver } of pc.getTransceivers()) {
      const r = receiver as RTCRtpReceiver & { jitterBufferTarget?: number | null };
      if (!("jitterBufferTarget" in r) || r.jitterBufferTarget === wanted) continue;
      // Shrink slowly: after one good moment the next loss is probably near.
      const now = r.jitterBufferTarget ?? 0;
      const next = Math.max(wanted ?? 0, now - 40);
      r.jitterBufferTarget = next > 0 ? next : null;
    }
  }
}
