import { HOTKEYS } from "./hotkeys.js";

/** The largest value of a gamepad axis in the machine. */
const AXIS_MAXIMUM = 32767;

/**
 * Passes the keyboard, the captured mouse and the gamepad to `emulator` until `signal` aborts. Right Ctrl with a key
 * runs its hotkey through `runHotkey`.
 */
export function connectInput(emulator, overlay, canvas, runHotkey, signal) {
  const listen = (target, type, listener) =>
    target.addEventListener(type, listener, { signal });

  let isRightControlHeld = false;
  let isFastForward = false;
  function release() {
    isFastForward = false;
    emulator.releaseKeys();
  }
  listen(window, "blur", () => {
    isRightControlHeld = false;
    release();
  });
  listen(window, "keydown", (event) => {
    if (event.code === "ControlRight") isRightControlHeld = true;
    // The machine gets no keys while Right Ctrl or Meta is held. macOS reports no release of a key while Meta is held.
    const isBlocked = isRightControlHeld || event.metaKey;
    if (isBlocked) emulator.releaseKeys();
    if (isRightControlHeld) {
      event.preventDefault();
      const hotkey = HOTKEYS[event.code];
      if (hotkey === "fast-forward") isFastForward = !overlay.isOpen();
      else if (hotkey && !event.repeat) runHotkey(hotkey);
    } else if (
      !isBlocked && !overlay.isOpen() &&
      emulator.key(event.code, true, event.repeat)
    ) event.preventDefault();
  });
  listen(window, "keyup", (event) => {
    if (event.code === "ControlRight") isRightControlHeld = false;
    if (["ControlRight", "KeyF"].includes(event.code)) isFastForward = false;
    if (!overlay.isOpen() && emulator.key(event.code, false, false)) {
      event.preventDefault();
    }
  });

  let movement = [0, 0];
  const isCaptured = () => document.pointerLockElement === canvas;
  listen(document, "pointerlockchange", () => {
    movement = [0, 0];
    emulator.mouseButtons(0);
  });
  listen(canvas, "mousemove", ({ movementX, movementY }) => {
    movement[0] += movementX;
    movement[1] += movementY;
  });
  for (const type of ["mousedown", "mouseup"]) {
    listen(canvas, type, ({ buttons }) => {
      if (isCaptured()) emulator.mouseButtons(buttons);
    });
  }
  listen(canvas, "contextmenu", (event) => event.preventDefault());

  function updateGamepad() {
    const gamepad = navigator.getGamepads().find((gamepad) =>
      gamepad?.mapping === "standard"
    );
    if (!gamepad) {
      emulator.gamepad(false, 0, 0, 0);
      return;
    }
    const buttons = gamepad.buttons.reduce(
      (bits, { pressed }, index) => bits | pressed << index,
      0,
    );
    const axes = gamepad.axes.slice(0, 2);
    emulator.gamepad(
      true,
      buttons,
      ...axes.map((value) => Math.round(value * AXIS_MAXIMUM)),
    );
  }

  return {
    /** Releases the held keys and ends the fast forward. */
    release,
    isFastForward: () => isFastForward,
    /** Passes the mouse movement and the gamepad state before the machine runs for a picture. */
    update() {
      if (isCaptured()) emulator.mouseMove(...movement.map(Math.round));
      movement = [0, 0];
      updateGamepad();
    },
  };
}
