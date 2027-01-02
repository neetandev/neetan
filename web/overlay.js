import { nameOf, OWN_FOLDER } from "./files.js";
import { HOTKEYS } from "./hotkeys.js";

/** The names, the captions, the settings and the file types of the drives in the order of their numbers. */
const DRIVES = [
  ["floppy-1", "media.fdd-1", "fdd1", "floppy"],
  ["floppy-2", "media.fdd-2", "fdd2", "floppy"],
  ["hard-disk", "setting.hdd1.label", "hdd1", "hard-disk"],
  ["cd-rom", "media.cd-rom", "cdrom", "cdrom"],
];

/** Creates an element with `properties` and `children`. */
function create(tag, properties, ...children) {
  const element = Object.assign(document.createElement(tag), properties);
  element.append(...children);
  return element;
}

/** Creates a button with the text `textContent` that runs `onclick`. */
const createButton = (textContent, onclick, properties) =>
  create("button", { textContent, onclick, ...properties });

/** Returns a function that shows `element` for `hold` milliseconds and then fades it out in `fade` milliseconds. */
function createFlash(element, hold, fade) {
  const animation = element.animate([
    { opacity: 1 },
    { opacity: 1, offset: hold / (hold + fade) },
    { opacity: 0 },
  ], hold + fade);
  animation.cancel();
  return () => {
    animation.cancel();
    animation.play();
  };
}

/**
 * Creates the access lights, the messages and the dialogs over the picture. `runHotkey` runs a hotkey by its name.
 * The machine pauses while a dialog is open.
 */
export function createOverlay(
  emulator,
  fileSystem,
  text,
  canvas,
  runHotkey,
  signal,
) {
  const dialog = document.getElementById("dialog");
  const message = document.getElementById("notification");
  const lights = document.getElementById("lights");
  const launchScreen = document.getElementById("launch");
  const flashMessage = createFlash(message, 1500, 300);
  const flashLights = [...lights.children].map((light) =>
    createFlash(light, 250, 150)
  );
  lights.dataset.size = emulator.setting("access-lights");

  /** The files of the player with their names and paths. */
  const files = [];
  /** The content of the dialog: a drive number, "shortcuts", "unsaved" or "message". */
  let view = null;
  /** The close of the dialog captures the mouse again. */
  let wasMouseCaptured = false;
  /** The next change of the pointer lock shows no message. */
  let isRecapture = false;

  /** Shows a dialog with `title` and `content` in place of an open one. */
  function show(newView, title, ...content) {
    view = newView;
    if (document.pointerLockElement) {
      wasMouseCaptured = true;
      document.exitPointerLock();
    }
    dialog.replaceChildren(
      create("h1", { id: "dialog-title", textContent: title }),
      ...content,
    );
    bringToFront(dialog);
  }

  /** Opens `element` above all other elements and focuses its element with `autofocus`. */
  function bringToFront(element) {
    element.close();
    element.showModal();
  }

  /** Shows the message with the key `key` of the section `[hotkey-message]` while the machine runs without a dialog. */
  function notify(key, values) {
    if (signal.aborted || dialog.open || !launchScreen.hidden) return;
    message.textContent = text(`hotkey-message.${key}`, values);
    flashMessage();
  }

  const createActions = (...buttons) =>
    create("div", { className: "actions" }, ...buttons);

  function toggleShortcuts() {
    if (dialog.open && view === "shortcuts") {
      dialog.close();
      return;
    }
    const control = text("keys.right-ctrl");
    const names = { Enter: text("keys.enter"), Escape: text("keys.escape") };
    const rows = Object.entries(HOTKEYS)
      .filter(([, name]) => emulator.hasHotkey(name))
      .map(([code, name]) => {
        const run = () => {
          dialog.close();
          if (name === "mouse-capture" && wasMouseCaptured) {
            wasMouseCaptured = false;
            notify("mouse-released");
          } else if (name !== "help") runHotkey(name);
        };
        // A click cannot hold the key for the fast forward.
        const isHeld = name === "fast-forward";
        const key = names[code] ?? code.at(-1);
        return create(
          isHeld ? "div" : "button",
          {
            className: "row",
            autofocus: name === "help",
            onclick: !isHeld && run,
          },
          create("kbd", { textContent: `${control} + ${key}` }),
          text(`hotkeys.${name}`),
        );
      });
    show(
      "shortcuts",
      text("hotkeys.title"),
      create("div", { className: "list" }, ...rows),
      createActions(
        createButton(text("common.close"), () => dialog.close()),
      ),
    );
  }

  /** Runs `action`. The player decides first when it loses changes. `reason` names them or is empty. */
  function confirmLoss(reason, action) {
    if (!reason) {
      action();
      return;
    }
    const discard = () => {
      dialog.close();
      action();
    };
    show(
      "unsaved",
      text("errors.media-not-saved-title"),
      create("p", { textContent: text("errors.disk-change-cancelled") }),
      create("p", { textContent: reason }),
      createActions(
        createButton(text("errors.discard-changes"), discard),
        createButton(text("common.cancel"), () => dialog.close(), {
          autofocus: true,
        }),
      ),
    );
  }

  /**
   * Writes the changed media back and runs `change`. The player decides first when a file does not take the changes of
   * its disk. `path` limits the question to the disk of one file.
   */
  function changeDisks(change, path = "") {
    const error = emulator.flush();
    confirmLoss(error?.includes(path) ? error : "", change);
  }

  /**
   * Writes the changed media back. Returns the message of a failure and the names of the images from the computer of the
   * player with unsaved changes. The player can save them only while the emulator runs.
   */
  function findLoss() {
    if (signal.aborted) return "";
    const error = emulator.flush();
    const names = fileSystem.changedFiles(OWN_FOLDER).map(nameOf);
    return [error, ...names].filter(Boolean).join(", ");
  }

  /** Shows the images for `drive` and the message `error`. The focus goes to the image at `focusedPath`. */
  function showDrive(drive, error = "", focusedPath = emulator.medium(drive)) {
    const [, , setting, type] = DRIVES[drive];
    const isHardDisk = type === "hard-disk";
    const medium = type === "cdrom" ? "disc" : "disk";
    const loadedPath = emulator.medium(drive);
    const extensions = emulator.extensions(drive);
    const endings = extensions.match(/\.\w+/g);
    /** Returns the images of the setting `key` in the configuration file. */
    const configuredImages = (key) =>
      emulator.setting(key).split("\n").filter(Boolean)
        .map((path) => ({ name: nameOf(path), path }));
    const images = [
      ...configuredImages(setting),
      ...files.filter(({ name }) =>
        endings.some((ending) => name.toLowerCase().endsWith(ending))
      ),
    ];
    const isInOtherDrive = (path) =>
      DRIVES.some((_, other) =>
        other !== drive && emulator.medium(other) === path
      );

    /**
     * Inserts the image at `path`, or ejects the medium with an empty path. A change of the hard disk restarts the
     * machine, which reads all disks again.
     */
    function choose(name, path) {
      const change = () => {
        const failure = emulator.changeMedium(drive, path);
        if (failure) {
          const values = { path: name, error: failure };
          showDrive(drive, text("errors.path-error", values));
          return;
        }
        dialog.close();
        if (isHardDisk) notify("hard-reset-complete");
      };
      if (isHardDisk && path === loadedPath) dialog.close();
      else if (isHardDisk) changeDisks(change);
      else if (loadedPath) changeDisks(change, loadedPath);
      else change();
    }
    const createRow = (name, path, properties) =>
      createButton(name, () => choose(name, path), {
        className: "row",
        ariaCurrent: path === loadedPath,
        autofocus: path === focusedPath,
        ...properties,
      });
    /** Adds a button to `row` that saves the image at `path` to the computer of the player. */
    const createImageRow = (row, path) =>
      create(
        "div",
        { className: "image" },
        row,
        createButton(text("common.save"), () => {
          const error = emulator.flush();
          if (error.includes(path)) showDrive(drive, error, path);
          else fileSystem.download(path);
        }),
      );
    /** The image of the second hard disk. The player can save it. */
    const fixedImages = isHardDisk ? configuredImages("hdd2") : [];
    const ejectText = text(`media.${loadedPath ? "eject" : "no"}-${medium}`);

    const picker = create("input", {
      type: "file",
      multiple: true,
      hidden: true,
      onchange: () => openFiles(picker.files),
    });
    show(
      drive,
      text(`media.insert-${medium}-title`),
      create(
        "nav",
        {},
        ...DRIVES.map(([hotkey, caption], tab) =>
          createButton(text(caption), () => showDrive(tab), {
            hidden: !emulator.hasHotkey(hotkey),
            ariaCurrent: tab === drive,
          })
        ),
      ),
      create(
        "div",
        { className: "list" },
        createRow(ejectText, ""),
        ...images.map(({ name, path }) => {
          const row = createRow(name, path, { disabled: isInOtherDrive(path) });
          return type === "cdrom" ? row : createImageRow(row, path);
        }),
        ...fixedImages.map(({ name, path }) => {
          const caption = `${text("setting.hdd2.label")}: ${name}`;
          const row = create("span", { className: "row" }, caption);
          return createImageRow(row, path);
        }),
      ),
      create("p", { role: "alert", textContent: error }),
      create("small", {
        textContent: text("browser.extensions", {
          files: text(`file-type.${type}.name`),
          extensions,
        }),
      }),
      createActions(
        picker,
        createButton(text("common.open"), () => picker.click()),
        createButton(text("common.close"), () => dialog.close()),
      ),
    );
  }

  const isDriveOpen = () => dialog.open && typeof view === "number";

  /** Adds `newFiles` from the computer of the player to the images and shows them in an open disk dialog. */
  async function openFiles(newFiles) {
    const errors = [];
    dialog.ariaBusy = true;
    const images = await fileSystem.add(newFiles, (path, error) => {
      errors.push(text("errors.read-failed", { path, error }));
    });
    dialog.ariaBusy = false;
    files.push(...images);
    if (isDriveOpen()) showDrive(view, errors.join(" "), images[0]?.path);
  }

  const listen = (target, type, listener) =>
    target.addEventListener(type, listener, { signal });
  listen(dialog, "close", () => {
    if (dialog.open || !wasMouseCaptured) return;
    wasMouseCaptured = false;
    isRecapture = !emulator.isMouseBlocked();
    if (isRecapture) canvas.requestPointerLock();
  });
  listen(document, "pointerlockchange", () => {
    const isCaptured = Boolean(document.pointerLockElement);
    if (!isRecapture) notify(isCaptured ? "mouse-captured" : "mouse-released");
    isRecapture = false;
  });
  listen(document, "pointerlockerror", () => isRecapture = false);
  listen(document, "fullscreenchange", () => {
    const openDialog = document.querySelector("dialog[open]");
    if (openDialog) bringToFront(openDialog);
  });
  // Without these listeners a browser leaves the page and opens the dropped file.
  listen(window, "dragover", (event) => event.preventDefault());
  listen(window, "drop", (event) => {
    event.preventDefault();
    if (isDriveOpen()) openFiles(event.dataTransfer.files);
  });

  return {
    /** Returns whether a dialog covers the page. */
    isOpen: () => document.querySelector("dialog[open]") !== null,
    toggleShortcuts,
    toggleDrive(drive) {
      if (dialog.open && view === drive) dialog.close();
      else showDrive(drive);
    },
    changeDisks,
    findLoss,
    /** Runs `end`. The player decides first when it loses changes. */
    confirmEnd: (end) => confirmLoss(findLoss(), end),
    notify,
    close: () => dialog.close(),
    /** Shows a dialog with `title` and `texts`. */
    showMessage(title, ...texts) {
      show(
        "message",
        title,
        ...texts.map((textContent) => create("p", { textContent })),
        createActions(createButton(text("common.close"), () => dialog.close())),
      );
    },
    /** Lights the access lights of the drive types in the bits of `driveActivity`. */
    showActivity(driveActivity) {
      flashLights.forEach((flash, index) => {
        if (driveActivity & 1 << index) flash();
      });
    },
  };
}
