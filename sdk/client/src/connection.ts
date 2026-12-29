/** Short interruptions often end by themselves, so give them a moment. */
const PATIENCE = 1_000;

/**
 * Watch a connection. `onlost` is called when it needs repair: browsers take half a minute to call
 * it failed, but by the time they say disconnected nothing has arrived for some seconds.
 */
export function watchConnection(
  pc: RTCPeerConnection,
  isCurrent: () => boolean,
  on: { lost: () => void; connected?: () => void },
): void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  pc.onconnectionstatechange = () => {
    clearTimeout(timer);
    if (!isCurrent()) return;
    const state = pc.connectionState;
    if (state === "connected") on.connected?.();
    if (state === "failed") on.lost();
    if (state !== "disconnected") return;
    timer = setTimeout(() => {
      if (isCurrent() && pc.connectionState === "disconnected") on.lost();
    }, PATIENCE);
  };
}
