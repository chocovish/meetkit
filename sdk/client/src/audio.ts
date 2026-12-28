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
  /** Videos with sound of their own. */
  private streams = new Map<HTMLMediaElement, () => void>();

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

  /** Look after the sound of a video that isn't one of the slots. */
  add(el: HTMLMediaElement): void {
    const play = async () => {
      await this.play(el);
      if (!this.blocked) return;
      // Pictures may play without a click if there is no sound.
      el.muted = true;
      await this.play(el);
    };
    const onready = () => void play();
    el.addEventListener("loadedmetadata", onready);
    this.streams.set(el, () => el.removeEventListener("loadedmetadata", onready));
    if (this.deviceId) void this.route(el);
  }

  remove(el: HTMLMediaElement): void {
    this.streams.get(el)?.();
    this.streams.delete(el);
  }

  /** Call from a click if `blocked` is true. */
  async start(): Promise<void> {
    this.setBlocked(false);
    for (const el of this.streams.keys()) el.muted = false;
    await Promise.all(this.all().map((el) => this.play(el)));
  }

  /** Not available in Safari on iOS, where the system decides. */
  async setDevice(deviceId: string): Promise<void> {
    this.deviceId = deviceId;
    await Promise.all(this.all().map((el) => this.route(el)));
  }

  stop(): void {
    for (const el of this.players.values()) el.srcObject = null;
    this.players.clear();
  }

  private all(): HTMLMediaElement[] {
    return [...this.players.values(), ...this.streams.keys()];
  }

  private async route(el: HTMLMediaElement): Promise<void> {
    await el.setSinkId?.(this.deviceId);
  }

  private async play(el: HTMLMediaElement): Promise<void> {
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
