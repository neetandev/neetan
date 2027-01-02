/** The number of 32-bit fields of `FrameOutput` in `crates/web_frontend`. */
const OUTPUT_FIELDS = 13;

/**
 * Wraps the exported functions of the wasm module. They do nothing after `signal` aborts or after a panic. `onFailure`
 * gets the message of the panic and its cause.
 */
export function wrapEmulator(module, signal, onFailure) {
  const failure = () => module.ccall("emulator_failure", "string") || null;
  let hasPanicked = false;
  const wrap = (name, result, ...types) => (...values) => {
    if (signal.aborted || hasPanicked) return;
    try {
      return module.ccall(`emulator_${name}`, result, types, values);
    } catch (error) {
      hasPanicked = true;
      onFailure(failure() ?? error.message, error);
    }
  };
  const run = wrap("run", "number", "number");
  return {
    /** The message of the first failure. */
    failure,
    /**
     * Creates the machine for the path of a configuration file, a sample rate and a time zone offset in seconds. Returns
     * whether it succeeded.
     */
    start: wrap("start", "boolean", "string", "number", "number"),
    /** Runs the machine for `frames` sound frames. Returns its sound and its picture. */
    run(frames) {
      const address = run(frames);
      if (!address) return null;
      const memory = module.HEAPU8;
      const fields = new Uint32Array(memory.buffer, address, OUTPUT_FIELDS);
      const [isRunning, samples, sampleCount, pixels, ...display] = fields;
      const [width, height, textureWidth, textureHeight] = display;
      return {
        isRunning,
        samples: new Float32Array(memory.buffer, samples, sampleCount).slice(),
        memory,
        pixels,
        size: [width, height],
        textureSize: [textureWidth, textureHeight],
        aspect: display.slice(4, 6),
        scaleMode: display[6],
        compositePhase: display[7],
        driveActivity: display[8],
      };
    },
    /** Passes a key to the machine. Returns whether the machine has the key. */
    key: wrap("key", "boolean", "string", "boolean", "boolean"),
    releaseKeys: wrap("release_keys"),
    mouseMove: wrap("mouse_move", null, "number", "number"),
    mouseButtons: wrap("mouse_buttons", null, "number"),
    gamepad: wrap("gamepad", null, "boolean", "number", "number", "number"),
    /** Returns the number of the selected joystick. */
    toggleJoystick: wrap("toggle_joystick", "number"),
    isMouseBlocked: wrap("is_mouse_blocked", "boolean"),
    hasHotkey: wrap("has_hotkey", "boolean", "string"),
    /** Returns the value of a setting. A list of paths has one path in each line. */
    setting: wrap("setting", "string", "string"),
    setSetting: wrap("set_setting", null, "string", "string"),
    /** Returns the path of the image in a drive or an empty text. */
    medium: wrap("medium", "string", "number"),
    /** Inserts the image at a path or ejects the medium with an empty path. Returns the message of a failure. */
    changeMedium: wrap("change_medium", "string", "number", "string"),
    extensions: wrap("extensions", "string", "number"),
    /** Writes the changed media back to their files. Returns the message of a failure. */
    flush: wrap("flush", "string"),
    hardReset: wrap("hard_reset", "boolean"),
    quickSave: wrap("quick_save", "boolean"),
    quickLoad: wrap("quick_load", "boolean"),
  };
}
