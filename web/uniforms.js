/** The size of `PresentUniforms` in `shaders/present.slang` in bytes. */
export const UNIFORM_SIZE = 272;

/** The number of weights of a composite filter and the samples per pixel. Both match `composite.slang`. */
const TAPS = 25;
const OVERSAMPLE = 2;
/** The cutoff frequencies of the composite filters in cycles per pixel. */
const LUMA_CUTOFF = 0.4;
const CHROMA_CUTOFF = 0.045;
/** The demodulation of the color signal halves its level. */
const CHROMA_GAIN = 2;

/** Returns the weights of a windowed sinc low-pass filter with the sum `gain`. */
function lowPass(cutoff, gain) {
  const weights = Array.from({ length: TAPS }, (_, tap) => {
    const phase = 2 * Math.PI * tap / (TAPS - 1);
    const window = 0.42 - 0.5 * Math.cos(phase) + 0.08 * Math.cos(2 * phase);
    const angle = 2 * Math.PI * cutoff / OVERSAMPLE * (tap - (TAPS - 1) / 2);
    return window * (angle === 0 ? 1 : Math.sin(angle) / angle);
  });
  const sum = weights.reduce((total, weight) => total + weight);
  return weights.map((weight) => weight / sum * gain);
}

const LUMA_WEIGHTS = lowPass(LUMA_CUTOFF, 1);
const CHROMA_WEIGHTS = lowPass(CHROMA_CUTOFF, CHROMA_GAIN);

/** Returns the uniforms that scale the picture of `output` to a canvas of `canvasSize` pixels. */
export function presentUniforms(output, canvasSize) {
  const floats = new Float32Array(UNIFORM_SIZE / 4);
  floats.set([
    ...canvasSize,
    ...output.aspect,
    ...output.size,
    ...output.textureSize,
  ]);
  const integers = new Uint32Array(floats.buffer);
  integers.set([output.scaleMode, output.compositePhase], 8);
  floats.set(LUMA_WEIGHTS, 12);
  floats.set(CHROMA_WEIGHTS, 40);
  return floats;
}
