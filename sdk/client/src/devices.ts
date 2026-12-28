/** Cameras, microphones and speakers. Labels are empty until permission was given once. */
export async function listDevices(
  kind: "camera" | "microphone" | "speaker",
): Promise<MediaDeviceInfo[]> {
  const wanted = { camera: "videoinput", microphone: "audioinput", speaker: "audiooutput" }[kind];
  const all = await navigator.mediaDevices.enumerateDevices();
  return all.filter((d) => d.kind === wanted && d.deviceId !== "");
}

/** Calls you when something is plugged in or out. Returns a function to stop. */
export function onDevicesChanged(handler: () => void): () => void {
  navigator.mediaDevices.addEventListener("devicechange", handler);
  return () => navigator.mediaDevices.removeEventListener("devicechange", handler);
}

/** Whether this browser can take part, and if not, why. */
export function browserSupport(): { supported: boolean; screenShare: boolean; problem?: string } {
  const screenShare = "getDisplayMedia" in (navigator.mediaDevices ?? {});
  if (!isSecureContext) {
    return { supported: false, screenShare: false, problem: "Calls need a page served over HTTPS." };
  }
  if (typeof RTCPeerConnection === "undefined" || !navigator.mediaDevices) {
    return { supported: false, screenShare, problem: "This browser can't make video calls." };
  }
  return { supported: true, screenShare };
}
