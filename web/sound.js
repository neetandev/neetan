/** The sound frames of one second. */
export const SAMPLE_RATE = 48000;
/** The sound frames in the queue of the player after each push: 50 ms. */
const QUEUE_FRAMES = 2400;
/** The share of the queue error that one picture corrects. */
const CORRECTION = 1 / 32;
/** The speed of the machine during the fast forward. */
const FAST_FORWARD_FACTOR = 8;
/** The longest time between two pictures that the fast forward counts in milliseconds. */
const FAST_FORWARD_TIME = 40;
/** The time that the sound device has for its first start in milliseconds. */
const START_TIME = 3000;

/** Opens the sound output. It closes with `signal`. `onFailure` runs when the sound device does not start. */
export async function openSound(signal, onFailure) {
  const context = new AudioContext({ sampleRate: SAMPLE_RATE });
  signal.addEventListener("abort", () => context.close());
  await context.audioWorklet.addModule(new URL("player.js", import.meta.url));
  const node = new AudioWorkletNode(context, "player", {
    numberOfInputs: 0,
    outputChannelCount: [2],
  });
  node.connect(context.destination);

  let queuedFrames = QUEUE_FRAMES;
  let lastTime = null;
  let isPaused = null;
  let startTimer;
  node.port.onmessage = ({ data }) => queuedFrames = data;

  return {
    /** Pauses or resumes the sound. The queue keeps its samples. */
    setPaused(value) {
      if (value === isPaused) return;
      // The sound output can be open for a long time before the machine starts with a full queue.
      if (isPaused === null) {
        node.port.postMessage(new Float32Array(QUEUE_FRAMES * 2));
      }
      isPaused = value;
      lastTime = null;
      clearTimeout(startTimer);
      if (isPaused) {
        context.suspend();
        return;
      }
      context.resume();
      startTimer = setTimeout(() => {
        if (context.currentTime === 0) onFailure();
      }, START_TIME);
    },
    /**
     * Returns the sound frames that the machine has to run for the picture at `time` in milliseconds. The time since the
     * last picture gives an even motion. The queue error keeps the speed at the clock of the sound device. The fast
     * forward runs without sound and has no queue.
     */
    framesDue(time, isFastForward) {
      const elapsedTime = time - (lastTime ?? time);
      lastTime = time;
      const framesPerMillisecond = SAMPLE_RATE / 1000;
      if (isFastForward) {
        const countedTime = Math.min(elapsedTime, FAST_FORWARD_TIME);
        return Math.round(
          countedTime * framesPerMillisecond * FAST_FORWARD_FACTOR,
        );
      }
      const elapsed = elapsedTime * framesPerMillisecond;
      const correction = (QUEUE_FRAMES - queuedFrames) * CORRECTION;
      return Math.max(
        0,
        Math.round(Math.min(elapsed, QUEUE_FRAMES) + correction),
      );
    },
    /** Appends interleaved stereo samples to the queue. */
    push: (samples) => node.port.postMessage(samples, [samples.buffer]),
  };
}
