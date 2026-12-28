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
    this.pc?.close();
    this.pc = undefined;
    this.slots = [];
  }

  private async accept(offer: Offer, started: () => void): Promise<void> {
    if (offer.fresh || !this.pc) {
      this.pc?.close();
      const pc = (this.pc = new RTCPeerConnection(this.config()));
      pc.onconnectionstatechange = () => {
        if (this.pc !== pc) return;
        if (pc.connectionState === "failed") this.onfailed();
        if (pc.connectionState === "connected") this.onconnected();
      };
      pc.onicecandidate = (e) => {
        if (e.candidate?.candidate) {
          const { candidate } = e.candidate;
          this.signal().send({ type: "candidate", target: "subscriber", candidate });
        }
      };
    }
    const pc = this.pc;
    started();
    await pc.setRemoteDescription({ type: "offer", sdp: limitTransport(offer.sdp, this.transport) });
    const answer = await pc.createAnswer();
    await pc.setLocalDescription(answer);
    if (this.pc !== pc) return;
    this.signal().send({ type: "answer", offerId: offer.offerId, sdp: answer.sdp! });
    this.onslots();
  }
}
