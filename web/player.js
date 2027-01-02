/** Plays a queue of interleaved stereo samples. It answers each message with the number of queued frames. */
class Player extends AudioWorkletProcessor {
  #chunks = [];
  /** The position in the first chunk. */
  #position = 0;
  #queuedFrames = 0;

  constructor() {
    super();
    this.port.onmessage = ({ data }) => {
      if (data.length > 0) this.#chunks.push(data);
      this.#queuedFrames += data.length / 2;
      this.port.postMessage(this.#queuedFrames);
    };
  }

  /** Fills one block. An empty queue gives silence. */
  process(_inputs, [[left, right]]) {
    const frames = Math.min(left.length, this.#queuedFrames);
    for (let frame = 0; frame < frames; frame++) {
      const chunk = this.#chunks[0];
      left[frame] = chunk[this.#position++];
      right[frame] = chunk[this.#position++];
      if (this.#position === chunk.length) {
        this.#chunks.shift();
        this.#position = 0;
      }
    }
    this.#queuedFrames -= frames;
    return true;
  }
}

registerProcessor("player", Player);
