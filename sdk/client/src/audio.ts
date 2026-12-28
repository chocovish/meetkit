import type { RemoteParticipant } from "./participant.js";
import type { SlotMapping } from "./protocol.gen.js";

/**
 * Plays everyone's voice. The server sends a few loudest speakers on fixed slots, so a handful of
 * hidden elements is enough for a room of any size.
 */
export class AudioOutput {
  /** True when the browser wants a click before it plays sound. */
  blocked = false;
  onblocked: () => void = () => {};
  deviceId = "";

  private players = new Map<string, HTMLAudioElement>();

  update(
    slots: Iterable<{ slot: SlotMapping; receiver: RTCRtpReceiver }>,
    find: (identity: string) => RemoteParticipant | undefined,
  ): void {
    const seen = new Set<string>();
    for (const { slot, receiver } of slots) {
      if (slot.kind !== "audio") continue;
      seen.add(slot.mid);
      let el = this.players.get(slot.mid);
      const current = el?.srcObject as MediaStream | null | undefined;
      if (!el || current?.getTracks()[0] !== receiver.track) {
        el ??= new Audio();
        el.srcObject = new MediaStream([receiver.track]);
        this.players.set(slot.mid, el);
        if (this.deviceId) void this.route(el);
        void this.play(el);
      }
      el.volume = find(slot.identity ?? "")?.volume ?? 1;
    }
    for (const [mid, el] of this.players) {
      if (seen.has(mid)) continue;
      el.srcObject = null;
      this.players.delete(mid);
    }
  }

  /** Call from a click if `blocked` is true. */
  async start(): Promise<void> {
    this.setBlocked(false);
    await Promise.all([...this.players.values()].map((el) => this.play(el)));
  }

  /** Not available in Safari on iOS, where the system decides. */
  async setDevice(deviceId: string): Promise<void> {
    this.deviceId = deviceId;
    await Promise.all([...this.players.values()].map((el) => this.route(el)));
  }

  stop(): void {
    for (const el of this.players.values()) el.srcObject = null;
    this.players.clear();
  }

  private async route(el: HTMLAudioElement): Promise<void> {
    await el.setSinkId?.(this.deviceId);
  }

  private async play(el: HTMLAudioElement): Promise<void> {
    try {
      await el.play();
    } catch (e) {
      if (e instanceof DOMException && e.name === "NotAllowedError") this.setBlocked(true);
    }
  }

  private setBlocked(blocked: boolean): void {
    if (this.blocked === blocked) return;
    this.blocked = blocked;
    this.onblocked();
  }
}
