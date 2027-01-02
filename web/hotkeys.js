/**
 * The keys after Right Ctrl as `KeyboardEvent.code` values in the order of the shortcut list. The names are the keys of
 * the section `[hotkeys]` of the language files.
 */
export const HOTKEYS = {
  KeyH: "help",
  Escape: "exit",
  Enter: "fullscreen",
  KeyM: "mouse-capture",
  KeyJ: "joystick",
  KeyR: "hard-reset",
  KeyF: "fast-forward",
  KeyC: "crt",
  KeyS: "scaling",
  KeyP: "composite-phase",
  KeyL: "line-doubling",
  Digit1: "floppy-1",
  Digit2: "floppy-2",
  Digit3: "cd-rom",
  Digit5: "quick-save",
  Digit9: "quick-load",
};

/** The hotkeys that work while a dialog covers the paused machine. */
const DIALOG_HOTKEYS = [
  "help",
  "exit",
  "fullscreen",
  "floppy-1",
  "floppy-2",
  "cd-rom",
];

/** Switches the picture between the page and the full screen. */
export async function toggleFullscreen() {
  if (document.fullscreenElement) {
    await document.exitFullscreen();
    return;
  }
  await document.getElementById("screen").requestFullscreen();
  // The machine then also gets Escape. Not every browser has the function.
  await navigator.keyboard?.lock?.();
}

/** Returns the function that runs the hotkey with a name of `HOTKEYS`. `onExit` ends the emulator. */
export function createHotkeys(emulator, overlay, canvas, onExit) {
  const { notify } = overlay;
  let hasQuickSave = false;

  /** Gives the setting `key` the value after its current one in `values` and returns it. */
  function nextValue(key, values) {
    const index = values.indexOf(emulator.setting(key)) + 1;
    const value = values[index % values.length];
    emulator.setSetting(key, value);
    return value;
  }

  const actions = {
    help: overlay.toggleShortcuts,
    exit: () => overlay.confirmEnd(onExit),
    fullscreen: toggleFullscreen,
    "mouse-capture"() {
      if (document.pointerLockElement) document.exitPointerLock();
      else if (emulator.isMouseBlocked()) notify("mouse-blocked");
      else canvas.requestPointerLock();
    },
    joystick() {
      notify("joystick", { number: emulator.toggleJoystick() });
      if (emulator.isMouseBlocked()) document.exitPointerLock?.();
    },
    "hard-reset": () =>
      overlay.changeDisks(() => {
        const isComplete = emulator.hardReset();
        notify(isComplete ? "hard-reset-complete" : "hard-reset-failed");
      }),
    crt: () => notify(`crt-${nextValue("crt", ["off", "on"])}`),
    scaling() {
      const methods = ["nearest", "bilinear", "pixelart"];
      notify("scaling", { method: nextValue("scaling", methods) });
    },
    "composite-phase"() {
      const phase = nextValue("pc6000-phase", ["0", "1", "2", "3"]);
      notify("composite-phase", { phase });
    },
    "line-doubling"() {
      const mode = nextValue("line-doubling", ["auto", "on", "off"]);
      notify(`line-doubling-${mode}`);
    },
    "floppy-1": () => overlay.toggleDrive(0),
    "floppy-2": () => overlay.toggleDrive(1),
    "cd-rom": () => overlay.toggleDrive(3),
    "quick-save"() {
      const isCreated = emulator.quickSave();
      hasQuickSave ||= isCreated;
      notify(isCreated ? "quick-save-created" : "quick-save-failed");
    },
    "quick-load"() {
      if (!hasQuickSave) {
        notify("quick-save-missing");
        return;
      }
      overlay.changeDisks(() => {
        const isLoaded = emulator.quickLoad();
        notify(isLoaded ? "quick-save-loaded" : "quick-load-failed");
      });
    },
  };

  return (name) => {
    if (overlay.isOpen() && !DIALOG_HOTKEYS.includes(name)) return;
    if (emulator.hasHotkey(name)) actions[name]();
    else notify("shortcut-unavailable");
  };
}
