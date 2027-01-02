import { presentUniforms, UNIFORM_SIZE } from "./uniforms.js";

const BYTES_PER_PIXEL = 4;

/** Keeps the pixel size of `canvas` in the returned array. */
function trackPixelSize(canvas) {
  const size = [canvas.width, canvas.height];
  const observer = new ResizeObserver(([entry]) => {
    const box = entry.devicePixelContentBoxSize?.[0];
    const scale = box ? 1 : devicePixelRatio;
    const { inlineSize, blockSize } = box ?? entry.contentBoxSize[0];
    size[0] = Math.max(1, Math.round(inlineSize * scale));
    size[1] = Math.max(1, Math.round(blockSize * scale));
  });
  try {
    observer.observe(canvas, { box: "device-pixel-content-box" });
  } catch {
    observer.observe(canvas);
  }
  return size;
}

/** Creates the WebGPU renderer of `canvas`. `onFailure` gets the message of a later failure and its cause. */
export async function createRenderer(canvas, onFailure) {
  const adapter = await navigator.gpu?.requestAdapter();
  if (!adapter) {
    throw new Error(
      "Neetan needs WebGPU, which this browser does not provide.",
    );
  }
  const device = await adapter.requestDevice();
  device.lost.then((information) =>
    onFailure("The browser lost the graphics device.", information)
  );
  device.addEventListener(
    "uncapturederror",
    ({ error }) => onFailure("The browser cannot draw the picture.", error),
  );

  const format = navigator.gpu.getPreferredCanvasFormat();
  const viewFormat = `${format}-srgb`;
  const context = canvas.getContext("webgpu");
  context.configure({ device, format, viewFormats: [viewFormat] });
  const shader = await fetch(new URL("present.wgsl", import.meta.url));
  const module = device.createShaderModule({ code: await shader.text() });
  const pipeline = device.createRenderPipeline({
    layout: "auto",
    vertex: { module },
    fragment: { module, targets: [{ format: viewFormat }] },
  });
  const uniforms = device.createBuffer({
    size: UNIFORM_SIZE,
    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
  });
  const nearest = device.createSampler();
  const linear = device.createSampler({
    minFilter: "linear",
    magFilter: "linear",
  });
  const canvasSize = trackPixelSize(canvas);
  let texture = null;
  let bindGroup = null;

  function createTexture(size) {
    texture = device.createTexture({
      size,
      format: "rgba8unorm-srgb",
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
    });
    const resources = [
      { buffer: uniforms },
      texture.createView(),
      nearest,
      texture.createView(),
      linear,
    ];
    bindGroup = device.createBindGroup({
      layout: pipeline.getBindGroupLayout(0),
      entries: resources.map((resource, binding) => ({ binding, resource })),
    });
  }

  return {
    /** Draws the picture of `output` on the canvas. */
    render(output) {
      if (!texture) createTexture(output.textureSize);
      const [width, height] = canvasSize;
      if (canvas.width !== width) canvas.width = width;
      if (canvas.height !== height) canvas.height = height;
      device.queue.writeTexture(
        { texture },
        output.memory,
        {
          offset: output.pixels,
          bytesPerRow: output.size[0] * BYTES_PER_PIXEL,
        },
        output.size,
      );
      device.queue.writeBuffer(
        uniforms,
        0,
        presentUniforms(output, canvasSize),
      );
      const encoder = device.createCommandEncoder();
      const pass = encoder.beginRenderPass({
        colorAttachments: [{
          view: context.getCurrentTexture().createView({ format: viewFormat }),
          loadOp: "clear",
          storeOp: "store",
        }],
      });
      pass.setPipeline(pipeline);
      pass.setBindGroup(0, bindGroup);
      pass.draw(3);
      pass.end();
      device.queue.submit([encoder.finish()]);
    },
  };
}
