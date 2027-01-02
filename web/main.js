import { wrapEmulator } from "./emulator.js";
import { wrapFiles } from "./files.js";
import { findGame } from "./game.js";
import { createHotkeys, toggleFullscreen } from "./hotkeys.js";
import { connectInput } from "./input.js";
import { loadTexts } from "./language.js";
import { createOverlay } from "./overlay.js";
import { createRenderer } from "./renderer.js";
import { openSound, SAMPLE_RATE } from "./sound.js";
import createEmulator from "./web_frontend.js";

/** The configuration of a page without a prepared game. */
const PLAIN_CONFIG = "machine = PC9801RS";
/** The bits of the floppy disks and the hard disks in the drive activity. */
const DISK_ACTIVITY = 0b11;

const canvas = document.getElementById("canvas");
const launchScreen = document.getElementById("launch");
const startButton = document.getElementById("start");
const progress = document.getElementById("progress");
const controls = document.getElementById("controls");
/** Aborts when the emulator ends. */
const ending = new AbortController();
/** Saves the changes of the running game. */
let saveChanges = () => {};
/** Returns the changes that end with the page as a text. */
let findLoss = () => "";

/** Shows `text`, saves the changes and stops the emulator. The first call wins. */
function end(text, cause) {
  if (ending.signal.aborted) return;
  if (cause) console.error(cause);
  document.exitPointerLock?.();
  launchScreen.hidden = true;
  progress.hidden = true;
  controls.disabled = true;
  document.getElementById("message-text").textContent = text;
  document.getElementById("message").hidden = false;
  saveChanges();
  ending.abort();
}

/** Shows that the launch failed with `message`. */
const failLaunch = (text, message, cause) =>
  end(`${text("errors.launch-failed-title")}\n${message}`, cause);

/**
 * Creates the machine of the configuration file at `config` with its dialogs and its buttons. The machine does not run
 * yet, and the player can only change its disks. Returns `null` after a failure.
 */
function createMachine(emulator, fileSystem, game, text, config) {
  const { signal } = ending;
  const timeZoneOffset = -60 * new Date().getTimezoneOffset();
  if (!emulator.start(config, SAMPLE_RATE, timeZoneOffset)) {
    failLaunch(text, emulator.failure());
    return null;
  }

  const stop = () => end(text("errors.game-stopped-title"));
  const overlay = createOverlay(
    emulator,
    fileSystem,
    text,
    canvas,
    (name) => runHotkey(name),
    signal,
  );
  findLoss = overlay.findLoss;
  const showFailures = (messages) => {
    const message = text("discard.game", { game: game.name });
    const title = text("errors.media-not-saved-title");
    overlay.showMessage(title, message, ...messages);
  };
  const saver = game?.keepChanges(
    emulator,
    fileSystem,
    overlay.isOpen,
    showFailures,
  );
  saveChanges = () => {
    overlay.close();
    saver?.save(true);
  };
  const runHotkey = createHotkeys(emulator, overlay, canvas, stop);
  for (const button of controls.children) {
    const { hotkey } = button.dataset;
    button.hidden = !emulator.hasHotkey(hotkey);
    button.disabled = hotkey !== "floppy-1";
    button.addEventListener("click", () => runHotkey(hotkey), { signal });
  }
  controls.disabled = false;
  return { overlay, saver, runHotkey, stop };
}

/**
 * Starts the sound, loads the files of `game` and runs the machine. The browsers allow sound only after a click. `game`
 * is `null` on a page without a prepared game, which has its `machine` already.
 */
async function start(emulator, fileSystem, game, renderer, text, machine) {
  const { signal } = ending;
  launchScreen.hidden = true;
  const failSound = (cause) =>
    end(
      "Neetan needs sound output, which this browser does not provide.",
      cause,
    );
  const sound = await openSound(signal, failSound).catch(failSound);
  if (!sound) return;

  if (game) {
    progress.hidden = false;
    try {
      const config = await game.load(
        fileSystem,
        (step) => progress.textContent = step,
      );
      machine = createMachine(emulator, fileSystem, game, text, config);
    } catch (error) {
      failLaunch(text, error.message, error);
    }
    progress.hidden = true;
  }
  if (signal.aborted) return;

  const { overlay, saver, runHotkey, stop } = machine;
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) saver?.save(true);
  });
  globalThis.onbeforeunload = (event) => {
    const loss = findLoss();
    saver?.save(true);
    if (loss || saver?.isSaving()) event.preventDefault();
  };
  const input = connectInput(emulator, overlay, canvas, runHotkey, signal);
  for (const button of controls.children) button.disabled = false;

  const isPaused = () => document.hidden || overlay.isOpen();
  const updateSound = () =>
    sound.setPaused(isPaused() || input.isFastForward());
  document.addEventListener("visibilitychange", updateSound, { signal });

  function runFrame(time) {
    if (signal.aborted) return;
    requestAnimationFrame(runFrame);
    if (overlay.isOpen()) input.release();
    updateSound();
    if (isPaused()) return;
    input.update();
    const isFastForward = input.isFastForward();
    const output = emulator.run(sound.framesDue(time, isFastForward));
    if (!output) return;
    if (!isFastForward) sound.push(output.samples);
    renderer.render(output);
    overlay.showActivity(output.driveActivity);
    if (output.driveActivity & DISK_ACTIVITY) saver?.scheduleSave();
    if (!output.isRunning) stop();
  }
  updateSound();
  requestAnimationFrame(runFrame);
}

/** Lets the player discard the changes of `game`. The page loads again after it. */
function connectDiscard(game, text) {
  const button = document.getElementById("discard");
  const dialog = document.getElementById("discard-dialog");
  function ask(question) {
    document.getElementById("discard-game").textContent = question;
    dialog.returnValue = "";
    dialog.showModal();
  }
  button.hidden = false;
  button.addEventListener("click", () => {
    ask([game.name, findLoss()].filter(Boolean).join(", "));
  });
  dialog.addEventListener("close", async () => {
    if (!dialog.returnValue) return;
    try {
      await game.discardChanges();
    } catch ({ message }) {
      ask(text("errors.path-error", { path: game.name, error: message }));
      return;
    }
    globalThis.onbeforeunload = null;
    location.reload();
  });
}

async function load() {
  const texts = loadTexts();
  const [text, renderer, module, game] = await Promise.all([
    texts,
    createRenderer(canvas, end),
    createEmulator(),
    texts.then(findGame),
  ]);
  const failGame = (message, cause) =>
    end(`${text("errors.game-stopped-title")}\n${message}`, cause);
  const emulator = wrapEmulator(module, ending.signal, failGame);
  const fileSystem = wrapFiles(module.FS);
  if (game) connectDiscard(game, text);
  if (game?.title) startButton.textContent = game.title;
  let machine;
  if (!game) {
    const language = document.documentElement.lang === "ja" ? "ja" : "en";
    document.querySelector(`.demo[lang="${language}"]`).hidden = false;
    const config = "/neetan.conf";
    fileSystem.write(config, new TextEncoder().encode(PLAIN_CONFIG));
    machine = createMachine(emulator, fileSystem, game, text, config);
  }
  startButton.addEventListener(
    "click",
    () => start(emulator, fileSystem, game, renderer, text, machine),
  );
  startButton.disabled = false;
}

document.getElementById("fullscreen").addEventListener(
  "click",
  toggleFullscreen,
);
load().catch((error) => end(error.message, error));
