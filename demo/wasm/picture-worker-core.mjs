import {WORKER_PROTOCOL, MAX_BUNDLE_BYTES, MAX_PCM_BYTES, COPY_FRAMES,
  INSPECT_PAGE_SIZE, inspectionParent, integer, viewport, audioInfo, metadata, pixels, recordingSource, sourceIdentity, sameSource, audioWindow} from './worker-protocol.mjs';

// A constant-size lookahead lets a presenter continue from the held picture
// without transferring every segment or guessing boundaries from labels.
function segmentEnds(player, frame) {
  if (typeof player.segment_end_at_frame !== 'function') return null;
  const end = player.segment_end_at_frame(frame);
  return [end, end === player.frame_count ? null : player.segment_end_at_frame(end)];
}

// Factory injection is for the host-side test seam. The shipping entry point
// always instantiates the real FmnPlayer from the fixed local Wasm module.
export class PictureWorkerRuntime {
  #createPlayer;
  #post;
  #player = null;
  #pcm = null;
  #audio = null;
  #busy = false;
  #disposed = false;
  #lastId = 0;
  #width = 0;
  #height = 0;

  constructor(createPlayer, post) { this.#createPlayer = createPlayer; this.#post = post; }

  async receive(message) {
    let candidate = null, pcm = null;
    try {
      if (this.#disposed) return;
      if (this.#busy || message?.protocol !== WORKER_PROTOCOL ||
          message.id !== this.#lastId + 1) throw new Error('Invalid or concurrent picture worker request.');
      integer(message.id, 'request identity', 1, Number.MAX_SAFE_INTEGER);
      this.#lastId = message.id;
      this.#busy = true;
      if (message.kind === 'load' || message.kind === 'restore') {
        if (this.#player) throw new Error('A picture worker owns exactly one recording.');
        const length = viewport(message.width, message.height);
        integer(message.maxBundleBytes, 'bundle byte limit', 1, MAX_BUNDLE_BYTES);
        integer(message.maxAudioBytes, 'PCM byte limit', 1, MAX_PCM_BYTES);
        if (!(message.bytes instanceof ArrayBuffer) || message.bytes.byteLength > message.maxBundleBytes) {
          throw new RangeError('Recording exceeds the worker input byte budget.');
        }
        const audioMode = message.audioMode ?? 'eager';
        if (!['eager', 'windowed', 'picture-only'].includes(audioMode)) throw new Error('Unsupported worker audio mode.');
        const restoring = message.kind === 'restore';
        const expected = restoring ? sourceIdentity(message.source) : null;
        const firstFrame = restoring ? integer(message.frame, 'restore frame') : 0;
        const source = recordingSource(new Uint8Array(message.bytes));
        candidate = await this.#createPlayer(new Uint8Array(message.bytes));
        if (this.#disposed) return;
        // Only the native decoder can verify the claimed checksum. Even a
        // matching trailer must pass that admission before old PCM is reused.
        if (expected && !sameSource(source, expected)) throw new Error('Recording changed; reopen it instead of restarting with old narration.');
        candidate.set_viewport(message.width, message.height);
        const hasSoundtrack = Boolean(candidate.has_soundtrack);
        let audio = null;
        if (hasSoundtrack) {
          pcm = candidate.take_soundtrack();
          if (!pcm) throw new Error('Native player did not supply its soundtrack.');
          audio = audioInfo({sampleRate: pcm.sample_rate, channels: pcm.channels, channelMask: pcm.channel_mask,
            sampleFrames: pcm.sample_frames}, message.maxAudioBytes);
        }
        const names = candidate.labels();
        if (!Array.isArray(names) || names.length > 4096) throw new RangeError('Too many recording labels.');
        const info = metadata({frameCount: candidate.frame_count, fps: candidate.fps,
          durationSeconds: candidate.duration_seconds, engineVersion: candidate.engine_version,
          hasCameraTrack: Boolean(candidate.has_camera_track), recordedResolution: candidate.recorded_resolution,
          hasSoundtrack, audio,
          labels: names.map(name => ({name, index: candidate.frame_of_label(name) ?? null}))});
        const rgba = new Uint8Array(length);
        integer(firstFrame, 'restore frame', 0, info.frameCount - 1);
        candidate.render_into(firstFrame, rgba);
        candidate.seek_frame(firstFrame);
        // Legacy adapters can take the whole track. Windowed adapters retain the
        // sole native PCM owner here and request bounded random-access slices.
        const channels = [];
        if (pcm && !restoring && audioMode === 'eager') {
          for (let channel = 0; channel < audio.channels; channel++) {
            const values = new Float32Array(audio.sampleFrames);
            for (let start = 0; start < values.length; start += COPY_FRAMES) {
              pcm.copy_channel_into(channel, start, values.subarray(start, Math.min(start + COPY_FRAMES, values.length)));
            }
            channels.push(values.buffer);
          }
        }
        if (pcm && audioMode === 'windowed') { this.#pcm = pcm; this.#audio = audio; pcm = null; }
        if (pcm) { const released = pcm; pcm = null; released.free(); }
        this.#width = message.width; this.#height = message.height;
        this.#player = candidate; candidate = null;
        this.#post({protocol: WORKER_PROTOCOL, id: message.id, kind: 'ready',
          metadata: info, source, audioMode, audioReused: restoring, frame: firstFrame,
          segmentEnds: segmentEnds(this.#player, firstFrame), width: this.#width, height: this.#height,
          pixels: rgba.buffer, channels}, [rgba.buffer, ...channels]);
      } else if (message.kind === 'inspect' && this.#player) {
        const frame = integer(message.frame, 'inspection frame', 0, this.#player.frame_count - 1);
        const parent = inspectionParent(message.parent);
        const offset = integer(message.offset, 'object page offset');
        // A missing handle or an unsupported inspection must leave playback usable.
        try {
          const words = this.#player.inspect_objects(frame, parent?.slot, parent?.generation ?? 0,
            offset, INSPECT_PAGE_SIZE);
          this.#post({protocol: WORKER_PROTOCOL, id: message.id, kind: 'objects', frame, words}, [words.buffer]);
        } catch (error) {
          this.#post({protocol: WORKER_PROTOCOL, id: message.id, kind: 'inspectionError', frame,
            message: String(error?.message || error).slice(0, 600)}, []);
        }
      } else if (message.kind === 'audio' && this.#pcm) {
        audioWindow(message.start, message.count, this.#audio);
        const channels = [];
        for (let channel = 0; channel < this.#audio.channels; channel++) {
          const values = new Float32Array(message.count);
          this.#pcm.copy_channel_into(channel, message.start, values);
          channels.push(values.buffer);
        }
        this.#post({protocol: WORKER_PROTOCOL, id: message.id, kind: 'audio',
          start: message.start, count: message.count, channels}, channels);
      } else if ((message.kind === 'render' || message.kind === 'resize') && this.#player) {
        const frame = integer(message.frame, 'requested frame', 0, this.#player.frame_count - 1);
        let buffer = pixels(message.pixels, this.#width, this.#height);
        if (message.kind === 'resize') {
          const length = viewport(message.width, message.height);
          // Allocation and protocol validation precede native mutation. The old
          // buffer is transferred back, not retained as another picture cache.
          if (buffer.byteLength !== length) buffer = new ArrayBuffer(length);
          this.#player.set_viewport(message.width, message.height);
          this.#width = message.width; this.#height = message.height;
        }
        this.#player.render_into(frame, new Uint8Array(buffer));
        this.#player.seek_frame(frame);
        this.#post({protocol: WORKER_PROTOCOL, id: message.id, kind: 'frame',
          frame, segmentEnds: segmentEnds(this.#player, frame), width: this.#width, height: this.#height, pixels: buffer}, [buffer]);
      } else {
        throw new Error('Unsupported picture worker request.');
      }
    } catch (error) {
      if (!this.#disposed) {
        this.dispose();
        this.#post({protocol: WORKER_PROTOCOL, id: message?.id, kind: 'error',
          message: String(error?.message || error).slice(0, 600)}, []);
      }
    } finally {
      try { pcm?.free(); } finally { candidate?.free(); this.#busy = false; }
    }
  }

  dispose() {
    this.#disposed = true;
    const player = this.#player; this.#player = null;
    const pcm = this.#pcm; this.#pcm = null; this.#audio = null;
    try { pcm?.free(); } finally { player?.free(); }
  }
}
