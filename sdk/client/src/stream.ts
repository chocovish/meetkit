const RETRY = 1_000;

/**
 * Plays a live HLS stream in a `<video>`, and keeps trying while the stream isn't there yet or the
 * network is away. Returns a function that stops it.
 *
 * Safari plays HLS by itself. For others this loads hls.js, only when it is needed.
 */
export function attachHls(el: HTMLVideoElement, url: string): () => void {
  const native =
    el.canPlayType("application/vnd.apple.mpegurl") !== "" &&
    ("ManagedMediaSource" in window || !("MediaSource" in window));
  if (native) return playNatively(el, url);
  let stop: (() => void) | undefined;
  let stopped = false;
  loadLibrary().then(
    (Hls) => {
      // Someone else may be using the element by now.
      if (!stopped) stop = playWithLibrary(Hls, el, url);
    },
    (e) => console.error("[meetkit] could not load the HLS player", e),
  );
  return () => {
    stopped = true;
    stop?.();
  };
}

type Library = typeof import("hls.js").default;

async function loadLibrary(): Promise<Library> {
  // The smaller build, which comes without types.
  // @ts-expect-error
  return ((await import("hls.js/light")) as typeof import("hls.js")).default;
}

function playNatively(el: HTMLVideoElement, url: string): () => void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const load = () => {
    el.src = url;
    el.load();
  };
  const again = () => {
    clearTimeout(timer);
    timer = setTimeout(load, RETRY);
  };
  el.addEventListener("error", again);
  load();
  return () => {
    clearTimeout(timer);
    el.removeEventListener("error", again);
    el.removeAttribute("src");
    el.load();
  };
}

function playWithLibrary(Hls: Library, el: HTMLVideoElement, url: string): () => void {
  const hls = new Hls({
    // Two segments behind the newest. It falls further back by itself if that is too tight.
    liveSyncDurationCount: 2,
    liveMaxLatencyDurationCount: 6,
    maxLiveSyncPlaybackRate: 1.1,
    backBufferLength: 30,
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  hls.on(Hls.Events.ERROR, (_event, problem) => {
    if (!problem.fatal) return;
    if (problem.type === Hls.ErrorTypes.MEDIA_ERROR) return hls.recoverMediaError();
    clearTimeout(timer);
    timer = setTimeout(() => hls.loadSource(url), RETRY);
  });
  hls.loadSource(url);
  hls.attachMedia(el);
  return () => {
    clearTimeout(timer);
    hls.destroy();
  };
}
