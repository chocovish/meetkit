import { MeetKitError } from "./errors.js";
import { Room, type PathInfo, type TokenSource } from "./room.js";
import type { Transport } from "./sdp.js";
import { LocalTrack } from "./tracks.js";

export interface NetworkCheck {
  /** Calls work on this network. */
  ok: boolean;
  /** The WebSocket could be opened. If not, nothing else can work. */
  signalling: boolean;
  udp?: PathInfo;
  tcp?: PathInfo;
  relay?: PathInfo;
}

/**
 * Try every way of reaching the server, before a meeting. Takes about five seconds.
 *
 * Give it a token for a throwaway room that allows publishing, not for the real meeting.
 * `relay` is only tried when `tryRelay` is set, since it needs a TURN server.
 */
export async function checkNetwork(
  server: string,
  token: TokenSource,
  options: { tryRelay?: boolean } = {},
): Promise<NetworkCheck> {
  const result: NetworkCheck = { ok: false, signalling: false };
  const kinds: Transport[] = options.tryRelay ? ["udp", "tcp", "relay"] : ["udp", "tcp"];
  // One after the other: they share an identity.
  for (const transport of kinds as ("udp" | "tcp" | "relay")[]) {
    const room = new Room({ transport, playAudio: false });
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 64;
    canvas.getContext("2d")!.fillRect(0, 0, 64, 64);
    const media = canvas.captureStream(5).getVideoTracks()[0]!;
    try {
      await room.connect(server, token);
      result.signalling = true;
      const track = new LocalTrack("camera", media);
      await room.localParticipant!.publishTrack(track, { simulcast: false });
      result[transport] = await waitForPath(room);
    } catch {
      // Left unset: this way doesn't work.
    } finally {
      media.stop();
      room.disconnect();
    }
    if (!result.signalling) break;
  }
  result.ok = Boolean(result.udp ?? result.tcp ?? result.relay);
  return result;
}

async function waitForPath(room: Room): Promise<PathInfo> {
  for (let i = 0; i < 25; i++) {
    const { sending } = await room.connectionInfo();
    if (sending) return sending;
    await new Promise((r) => setTimeout(r, 200));
  }
  throw new MeetKitError("No connection.");
}
