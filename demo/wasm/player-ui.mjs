import {mountSceneInspector} from './scene-inspector.mjs';
import {FramePlaybackClock} from './playback.mjs';
import {WorkerTimelineSession} from './worker-session.mjs';
import {prepareSoundtrack} from './audio-playback.mjs';
import {readBundleFile, readBundleResponse} from './bundle-input.mjs';

// Keep an exact integer multiple of the recorded aspect whenever one fits
// inside the preview budget. Planar recordings use the historical 16:9 grid.
export function choosePlayerViewport(mode, cssWidth, pixelRatio = 1, recorded = null) {
  const presets = {'640x360': [640, 360], '1280x720': [1280, 720],
    '1920x1080': [1920, 1080], '1080x1920': [1080, 1920], '1080x1080': [1080, 1080]};
  if (Object.hasOwn(presets, mode)) return presets[mode];
  if (mode !== 'auto') throw new RangeError('Unknown preview resolution.');
  if (!Number.isFinite(cssWidth) || cssWidth < 0 || !Number.isFinite(pixelRatio) || pixelRatio <= 0) {
    throw new RangeError('Invalid display dimensions or pixel density.');
  }
  if (cssWidth === 0) return null; // Hidden containers do not allocate 0-sized frames.
  const [w, h] = recorded ?? [16, 9];
  if (![w, h].every(n => Number.isSafeInteger(n) && n >= 1 && n <= 0xffff_ffff)) {
    throw new RangeError('Invalid recorded resolution.');
  }
  let divisor = w, remainder = h;
  while (remainder) [divisor, remainder] = [remainder, divisor % remainder];
  const unitW = w / divisor, unitH = h / divisor;
  const maxW = w >= h ? 1920 : 1080, maxH = w >= h ? 1080 : 1920;
  const maxScale = Math.min(maxW / unitW, maxH / unitH);
  const wanted = Math.min(cssWidth, maxW) * Math.min(pixelRatio, 4) / unitW;
  if (maxScale >= 1) {
    const multiple = Math.max(1, Math.min(Math.floor(maxScale), Math.round(wanted)));
    return [multiple * unitW, multiple * unitH];
  }
  // A coprime source larger than the budget cannot fit its exact pixel
  // ratio. Round each axis at the same bounded scale (at least one pixel).
  const scale = Math.min(wanted, maxScale);
  return [Math.max(1, Math.round(unitW * scale)), Math.max(1, Math.round(unitH * scale))];
}

export function mountTimelinePlayer({document = globalThis.document, window = globalThis.window,
  createSession = options => new WorkerTimelineSession(options),
  createContext = () => new AudioContext(),
  readDemo = async signal => readBundleResponse(await fetch('./bundle.fmtl', {signal}), signal)} = {}) {
  const $ = id => document.getElementById(id);
  const canvas = $('canvas'), ctx = canvas.getContext('2d');
  const status = $('status'), scrub = $('scrub'), play = $('play'), labels = $('labels'), restartButton = $('restartWorker');
  const segmentButton = $('playSegment'), pictureOnly = $('pictureOnly');
  const resolution = $('resolution'), viewportLabel = $('viewportLabel');
  const inspectorElement = $('sceneInspector');
  const inspector = inspectorElement ? mountSceneInspector(document, inspectorElement, stop) : null;
  const lifetime = new AbortController();
  let resizeObserver = null, resizeRaf = 0, densityQuery = null;
  let session = null, clock = null, raf = 0, loading = false, disposed = false;
  let loadEpoch = 0, playEpoch = 0, restartEpoch = 0, recovering = false, seeking = null, lastRequested = -1;
  let segmentEnds = null, shownFrame = 0, playingEnd = null, heldEnd = null;
  let lastInput = null;
  const on = (element, type, fn) => element.addEventListener(type, fn, {signal: lifetime.signal});
  function message(text, error = false) {
    status.classList.toggle('err', error); status.textContent = text;
  }
  function controls() {
    const available = Boolean(!disposed && !loading && !recovering && session?.current && !session.current.renderer.error);
    inspector?.update(session?.current?.renderer, Number(scrub.value), available && seeking === null);
    play.disabled = !available || seeking !== null;
    if (segmentButton) {
      const finished = heldEnd !== null && heldEnd === session?.current?.metadata.frameCount;
      segmentButton.disabled = !available || seeking !== null || !segmentEnds || finished ||
        clock?.playing || clock?.starting || playingEnd !== null || (heldEnd !== null && shownFrame !== heldEnd - 1);
      segmentButton.textContent = finished ? 'Presentation finished' : heldEnd === null ? 'Play segment' : 'Continue';
    }
    if (resolution) resolution.disabled = disposed;
    if (pictureOnly) pictureOnly.disabled = disposed;
    scrub.disabled = !available;
    restartButton.disabled = Boolean(disposed || loading || !session?.current);
    restartButton.textContent = recovering ? 'Cancel restart' : 'Restart picture worker';
    for (const button of labels.children) button.disabled = !available || button.dataset.unresolved === 'true';
  }
  function stop() {
    ++playEpoch; playingEnd = null;
    if (recovering) {
      ++restartEpoch; recovering = false; session?.cancelRestart();
      message('Picture worker restart cancelled; playback remains paused.');
    }
    try { clock?.pause(); } catch (error) { message(`Playback stopped: ${error}`, true); }
    // Cancelling a still-pending hold picture leaves the visible frame selected.
    // A subsequent gesture can play from it instead of waiting on a stale render.
    if (heldEnd !== null && shownFrame !== heldEnd - 1) heldEnd = null;
    session?.invalidate(); seeking = null; lastRequested = -1;
    window.cancelAnimationFrame(raf); raf = 0; play.textContent = 'Play'; controls();
    queueViewport();
  }
  function draw({index, segmentEnds: ends = null, width, height, rgba}) {
    if (disposed || loading || !session.current) return;
    const image = new ImageData(new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.byteLength), width, height);
    // Keep the previous picture until a complete validated replacement arrives.
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    if (canvas.style) canvas.style.aspectRatio = `${width} / ${height}`;
    ctx.putImageData(image, 0, 0);
    if (viewportLabel) viewportLabel.textContent = `${width} × ${height}`;
    $('frameLabel').textContent = `${index} / ${session.current.metadata.frameCount - 1}`;
    scrub.value = String(index);
    shownFrame = index; segmentEnds = ends;
    if (seeking === index) seeking = null;
    controls();
  }
  function seek(index) {
    if (loading || recovering || !session?.current || session.current.renderer.error) return;
    stop(); heldEnd = null;
    try {
      clock.seek(index); seeking = index; lastRequested = index; controls();
      session.render(index);
    } catch (error) { seeking = null; controls(); message(`Frame refused: ${error}`, true); }
  }
  function tick(now) {
    raf = 0;
    if (disposed || loading || recovering || !clock?.playing || !session?.current) return;
    try {
      const index = clock.frameAt(now);
      if (!clock.playing && playingEnd !== null) {
        // A suspended audio device can stop before its planned boundary.
        const horizon = playingEnd === session.current.metadata.frameCount ?
          clock.durationSeconds : playingEnd / session.current.metadata.fps;
        if (index === playingEnd - 1 &&
            (!session.current.audio || clock.positionSeconds >= horizon)) heldEnd = playingEnd;
        playingEnd = null;
        // Wait for the final worker picture before another gesture can advance.
        if (index !== shownFrame) seeking = index;
      }
      if (index !== lastRequested) { lastRequested = index; session.render(index); }
      if (clock.playing) raf = window.requestAnimationFrame(tick);
      else { play.textContent = 'Play'; controls(); } // Let the final requested picture arrive.
    } catch (error) { stop(); message(`Playback stopped: ${error}`, true); }
  }
  async function load(readBytes, name) {
    if (disposed) return false;
    const epoch = ++loadEpoch;
    lastInput = {readBytes, name};
    stop(); loading = true; controls(); message(`Loading ${name}…`);
    try {
      if (!await session.load(readBytes, {pictureOnly: Boolean(pictureOnly?.checked)}) || epoch !== loadEpoch || disposed) return false;
      const {metadata, audio} = session.current;
      segmentEnds = null; heldEnd = null;
      clock = audio ?? new FramePlaybackClock(metadata.fps, metadata.frameCount);
      scrub.max = String(metadata.frameCount - 1); labels.replaceChildren();
      for (const {name: label, index} of metadata.labels) {
        const button = document.createElement('button');
        button.textContent = label; button.dataset.unresolved = String(index === null);
        // These listeners leave with their button; no permanent signal retains
        // every label of every recording loaded in this page.
        button.addEventListener('click', () => seek(index)); labels.appendChild(button);
      }
      // Only the decoded camera knows the aspect. Resize before presenting so
      // the worker suppresses a first picture prepared for the previous file.
      updateViewport();
      loading = false; session.present();
      message(`${name}: ${metadata.frameCount} frames @ ${metadata.fps} fps ` +
        `(${metadata.durationSeconds.toFixed(2)}s), ${metadata.hasCameraTrack ? 'recorded camera' : 'viewport camera'}; ` +
        (metadata.audio ? (session.current.pictureOnly ? 'picture only (soundtrack skipped); ' :
          `${metadata.audio.channels}-channel sound${metadata.audio.channels > 2 ? " (stereo preview)" : ""} @ ${metadata.audio.sampleRate} Hz; `) : '') +
        `engine ${metadata.engineVersion} · worker rendering`);
      return true;
    } catch (error) {
      if (epoch !== loadEpoch || disposed) return false;
      message(`${name}: ${error}. ` + (session.current ? 'The previous recording is still loaded.' :
        'Open a matching .fmtl recording, or build demo/wasm/pkg; see README.md.'), true);
      return false;
    } finally { if (epoch === loadEpoch) { loading = false; controls(); } }
  }
  async function restart() {
    if (disposed || loading || !session?.current) return false;
    if (recovering) { stop(); return false; }
    stop();
    const epoch = ++restartEpoch;
    recovering = true; controls(); message('Restarting picture worker; narration remains paused…');
    try {
      // Audio keeps its fractional position; a silent clock keeps the selected
      // grid index, including a picture that was still rendering at failure.
      const frame = session.current.audio ? null : clock?.frame ?? session.current.renderer.frame;
      if (!await session.restart(frame) || epoch !== restartEpoch || disposed) return false;
      recovering = false; lastRequested = session.current.renderer.frame;
      session.present();
      message(`Picture worker restarted at frame ${lastRequested}; playback is paused.`);
      return true;
    } catch (error) {
      if (epoch !== restartEpoch || disposed) return false;
      message(`Picture worker restart failed: ${error}. The recording and paused narration were retained.`, true);
      return false;
    } finally { if (epoch === restartEpoch) { recovering = false; controls(); } }
  }
  function updateViewport() {
    if (disposed || !resolution || !session) return;
    try {
      const size = choosePlayerViewport(resolution.value, canvas.clientWidth, window.devicePixelRatio ?? 1,
        session.current?.metadata.recordedResolution);
      if (!size) return;
      const [width, height] = size;
      session.resize(width, height);
      if (canvas.width !== width || canvas.height !== height) {
        if (viewportLabel) viewportLabel.textContent = `${width} × ${height} pending`;
        // Pause invalidates old display work. Reissue the selected picture,
        // without seeking the audio clock or creating a new device.
        if (!loading && !recovering && session.current && !session.current.renderer.error) {
          const frame = seeking ?? clock?.frame ?? session.current.renderer.frame;
          lastRequested = frame; session.render(frame);
        }
      }
    } catch (error) { message(`Preview resolution refused: ${error}`, true); }
  }
  function queueViewport() {
    if (disposed || !resolution || resizeRaf) return;
    resizeRaf = window.requestAnimationFrame(() => { resizeRaf = 0; updateViewport(); });
  }
  function watchDensity() {
    densityQuery?.removeEventListener('change', densityChanged);
    densityQuery = typeof window.matchMedia === 'function' ?
      window.matchMedia(`(resolution: ${window.devicePixelRatio ?? 1}dppx)`) : null;
    densityQuery?.addEventListener('change', densityChanged);
  }
  function densityChanged() { watchDensity(); queueViewport(); }
  function dispose() {
    if (disposed) return;
    stop(); disposed = true; ++loadEpoch; lifetime.abort();
    window.cancelAnimationFrame(resizeRaf); resizeRaf = 0; resizeObserver?.disconnect();
    densityQuery?.removeEventListener('change', densityChanged); densityQuery = null;
    lastInput = null; session?.dispose(); controls();
  }
  try {
    if (!ctx) throw new Error('A Canvas 2D context is required.');
    session = createSession({streamAudio: true, width: canvas.width, height: canvas.height,
      prepareAudio: player => prepareSoundtrack(player, createContext), onFrame: draw,
      onError: error => { stop(); message(`Playback stopped: ${error}. Restart the picture worker to retry.`, true); }});
    if (resolution) {
      on(resolution, 'change', updateViewport);
      on(window, 'resize', queueViewport);
      on(window, 'pageshow', queueViewport);
      if (typeof window.ResizeObserver === 'function') {
        resizeObserver = new window.ResizeObserver(queueViewport); resizeObserver.observe(canvas);
      }
      watchDensity(); updateViewport();
    }
    if (pictureOnly) on(pictureOnly, 'change', () => {
      if (lastInput) void load(lastInput.readBytes, lastInput.name);
    });
    on(scrub, 'input', () => seek(Number(scrub.value)));
    on(restartButton, 'click', () => { void restart(); });
    async function start(segment) {
      if (loading || recovering || seeking !== null || !clock || !session.current || session.current.renderer.error) return;
      if (clock.playing || clock.starting) { if (!segment) stop(); return; }
      if (segment && (!segmentEnds || segmentButton.disabled)) return;
      const active = clock, current = session.current, epoch = ++playEpoch;
      const end = segment ? (heldEnd === null ? segmentEnds[0] : segmentEnds[1]) : null;
      try {
        if (segment) {
          // A held picture is the last sample of its segment. Continue starts
          // at the next authored frame, even for consecutive one-frame segments.
          active.seek(heldEnd ?? shownFrame);
        } else if (!current.audio) active.seek(current.renderer.frame);
        playingEnd = end;
        play.textContent = 'Starting…'; controls();
        const started = await active.play(window.performance.now(), end);
        if (disposed || clock !== active || current !== session.current || epoch !== playEpoch) return;
        if (started === false || !active.playing) { stop(); return; }
        heldEnd = null;
        play.textContent = 'Pause'; controls(); raf = window.requestAnimationFrame(tick);
      } catch (error) {
        if (disposed || clock !== active || epoch !== playEpoch) return;
        stop(); message(`Playback refused: ${error}`, true);
      }
    }
    on(play, 'click', () => { void start(false); });
    if (segmentButton) on(segmentButton, 'click', () => { void start(true); });
    on($('bundleFile'), 'change', () => {
      const file = $('bundleFile').files?.[0]; $('bundleFile').value = '';
      if (file) void load(signal => readBundleFile(file, signal), file.name);
    });
    on($('loadDemo'), 'click', () => { void load(readDemo, 'bundle.fmtl'); });
    on(document, 'visibilitychange', () => { if (document.hidden) stop(); else queueViewport(); });
    on(window, 'pagehide', event => { if (event.persisted) stop(); else dispose(); });
    $('bundleFile').disabled = false; $('loadDemo').disabled = false;
    void load(readDemo, 'bundle.fmtl');
  } catch (error) { message(`Player initialization failed: ${error}`, true); controls(); }
  return Object.freeze({load, seek, stop, restart, dispose, get restarting() { return recovering; }, get current() { return session?.current; }});
}
