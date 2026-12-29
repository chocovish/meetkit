import type { VideoCodec } from "./protocol.gen.js";

/** Put the server's preferred codecs first and drop those it doesn't take. */
export function preferCodecs(t: RTCRtpTransceiver, codecs: VideoCodec[]): void {
  const available = RTCRtpSender.getCapabilities?.("video")?.codecs;
  if (!available || !t.setCodecPreferences) return;
  const named = (c: { mimeType: string }) => c.mimeType.toLowerCase().replace("video/", "");
  const wanted = codecs.flatMap((name) =>
    available.filter(
      (c) =>
        named(c) === name &&
        // Every decoder handles constrained baseline with packetization mode 1.
        (name !== "h264" ||
          (/packetization-mode=1/.test(c.sdpFmtpLine ?? "") &&
            /profile-level-id=42/i.test(c.sdpFmtpLine ?? ""))),
    ),
  );
  // Constrained baseline ("42e0") before plain baseline ("4200").
  wanted.sort((a, b) => codecs.indexOf(named(a) as VideoCodec) - codecs.indexOf(named(b) as VideoCodec) ||
    Number(/42e0/i.test(b.sdpFmtpLine ?? "")) - Number(/42e0/i.test(a.sdpFmtpLine ?? "")));
  const repair = available.filter((c) => ["rtx", "red", "ulpfec"].includes(named(c)));
  if (wanted.length > 0) t.setCodecPreferences([...wanted, ...repair]);
}

/** Let the server ask again for lost sound. Browsers can do that, but don't offer it. */
export function enableAudioRepair(sdp: string): string {
  return sdp.replace(/^a=rtpmap:(\d+) opus\/.*\r?\n/gim, (line, pt) =>
    sdp.includes(`a=rtcp-fb:${pt} nack`) ? line : `${line}a=rtcp-fb:${pt} nack\r\n`,
  );
}

/** Ask the browser to send almost nothing during silence. Opus reads this from the answer. */
export function enableSilenceSuppression(sdp: string): string {
  return sdp.replace(/^(a=fmtp:\d+ .*useinbandfec=1)(?!.*usedtx)(.*)$/gm, "$1;usedtx=1$2");
}

/**
 * How media may travel. `auto` picks the best that works. The others are for tests and for
 * diagnosing networks.
 */
export type Transport = "auto" | "udp" | "tcp" | "relay";

/** Remove the server addresses that `transport` rules out. */
export function limitTransport(sdp: string, transport: Transport): string {
  if (transport !== "udp" && transport !== "tcp") return sdp;
  const unwanted = transport === "udp" ? "tcp" : "udp";
  return sdp.replace(new RegExp(`^a=candidate:\\S+ \\d+ ${unwanted} .*\\r?\\n`, "gim"), "");
}
