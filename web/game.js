/**
 * Prepared games. The page starts the game of a manifest, the file `game.json` next to `index.html`. The address
 * `?game=other/game.json` names another manifest:
 *
 * ```json
 * {
 *   "title": "My Game",
 *   "config": "game.conf",
 *   "files": ["game.conf", "disks/game.d88"]
 * }
 * ```
 *
 * - `title` is optional. The start button shows it.
 * - `config` is the configuration file of the game in the format of `doc/configuration.md`. It needs a line with
 *   `machine`. Its paths are relative to its own folder. Lines with `key.*` have no effect.
 * - `files` lists every file of the game: the configuration file, the disk images and the ROM files. The ROM files lie
 *   in `roms/<system>/` next to the configuration file. All paths are relative to the manifest and stay below its
 *   folder.
 *
 * Another server needs CORS and a place in the list of `index.html`, which separates the servers with spaces:
 * `<meta name="game-servers" content="https://example.org">`. The page itself needs HTTPS or localhost.
 */

import { GAME_FOLDER } from "./files.js";
import { openStorage } from "./storage.js";

/** The manifest of an address without `?game=`. */
const DEFAULT_MANIFEST = "game.json";
const MEGABYTE = 1e6;
/** The time without a disk access before a save in milliseconds. */
const IDLE_TIME = 1000;
/** The size of a file for each millisecond between two saves of it. A hard disk of 100 MB waits for 50 seconds. */
const SAVED_BYTES_PER_MILLISECOND = 2000;

/** Checks the form of a manifest. */
function checkManifest(manifest) {
  const { config, files } = manifest ?? {};
  if (!Array.isArray(files) || !files.includes(config)) {
    throw new Error('"files" needs a list with the path in "config"');
  }
  const isValid = (path) =>
    typeof path === "string" && !/[\\\p{Cc}]/u.test(path) &&
    path.split("/").every((part) => !["", ".", ".."].includes(part));
  for (const path of files) {
    if (!isValid(path)) {
      const text = JSON.stringify(path);
      throw new Error(`${text} is no path below the folder of the manifest`);
    }
  }
}

/** Requests the file at `address`. The browser asks the server for a change of a cached file. */
async function request(address) {
  const response = await fetch(address, { cache: "no-cache" });
  const isPage = response.headers.get("content-type")?.startsWith("text/html");
  if (response.ok && !isPage) return response;
  // A server can answer with a page or a refusal when it has no such file.
  const isMissing = response.ok || [403, 404].includes(response.status);
  const text = isMissing ? "the server has no such file" : "the server failed";
  throw Object.assign(new Error(`${text} (${response.status})`), { isMissing });
}

/** Returns the bytes of the file at `address`. `onProgress` gets a text with the number of the received bytes. */
async function download(address, onProgress) {
  const { body, headers } = await request(address);
  // The length of a compressed answer counts the compressed bytes.
  const length = Number(headers.get("content-length"));
  const size = headers.has("content-encoding") ? 0 : length;
  let received = 0;
  const counter = new TransformStream({
    transform(chunk, controller) {
      received += chunk.length;
      const sizes = received <= size ? [received, size] : [received];
      const texts = sizes.map((bytes) => (bytes / MEGABYTE).toFixed(1));
      onProgress(`${texts.join(" / ")} MB`);
      controller.enqueue(chunk);
    },
  });
  const bytes = await new Response(body.pipeThrough(counter)).arrayBuffer()
    .catch(() => null);
  // Firefox reports no error for a compressed answer that ends too early. Another server can hide the received size.
  const receivedLength = performance.getEntriesByName(address.href).at(-1)
    ?.encodedBodySize;
  if (!bytes || (receivedLength && receivedLength < length)) {
    throw new Error("the download ended too early");
  }
  return new Uint8Array(bytes);
}

/** Returns the prepared game of the page, or `null` without one. */
export async function findGame(text) {
  const name = new URLSearchParams(location.search).get("game");
  let address = name || DEFAULT_MANIFEST;
  const meta = document.querySelector('meta[name="game-servers"]');
  const servers = ["", ...(meta?.content ?? "").split(/\s+/)]
    .map((server) => new URL(server, location.href).origin);
  const checkServer = (url) => {
    const { origin } = new URL(url);
    if (servers.includes(origin)) return;
    throw new Error(`the meta element "game-servers" does not allow ${origin}`);
  };
  try {
    address = new URL(address, location.href);
    checkServer(address);
    const response = await request(address);
    checkServer(response.url);
    const manifest = await response.json();
    checkManifest(manifest);
    return createGame(address, manifest, text);
  } catch (error) {
    if (!name && error.isMissing) return null;
    throw readError(text, address, error);
  }
}

const readError = (text, path, { message }) =>
  new Error(text("errors.read-failed", { path, error: message }));

/** Creates the game with the checked `manifest` from `address`. */
function createGame(address, { title, config, files }, text) {
  const opening = openStorage(address.href).catch((error) => ({
    paths: () => [],
    write: () => Promise.reject(error),
    clear() {},
  }));
  /** The open storage of a loaded game. */
  let storage;
  let isDiscarded = false;

  return {
    title,
    /** The title or the path of the configuration file. */
    name: title || config,
    /**
     * Puts the changed files from the storage and the other files from the host into `fileSystem`. Returns the path of
     * the configuration file. `onProgress` gets a text for the player.
     */
    async load(fileSystem, onProgress) {
      storage = await opening;
      const changedPaths = await storage.paths();
      const addressOf = (path) =>
        new URL(path.split("/").map(encodeURIComponent).join("/"), address);
      async function add(path, load) {
        try {
          fileSystem.write(`${GAME_FOLDER}/${path}`, await load());
        } catch (error) {
          throw readError(text, path, error);
        }
      }
      for (const path of changedPaths) {
        await add(path, async () => {
          const content = await storage.read(path);
          return new Uint8Array(await content.arrayBuffer());
        });
      }
      if (changedPaths.length > 0) navigator.storage.persist();
      const missingPaths = files.filter((path) => !changedPaths.includes(path));
      for (const [index, path] of missingPaths.entries()) {
        const step = `${index + 1} / ${missingPaths.length}: ${path}`;
        onProgress(step);
        await add(
          path,
          () =>
            download(
              addressOf(path),
              (sizes) => onProgress(`${step}, ${sizes}`),
            ),
        );
      }
      return `${GAME_FOLDER}/${config}`;
    },
    /**
     * Returns the functions that store the changed files of the running game. The timed saves wait while
     * `isPaused` returns true. `onFailure` gets the messages of all failures after each new one.
     */
    keepChanges(emulator, fileSystem, isPaused, onFailure) {
      /** The earliest time of the next save of each file. */
      const nextTimes = new Map();
      let runningSaves = 0;
      const messages = new Set();
      let timer;

      function fail(message) {
        if (messages.has(message)) return;
        messages.add(message);
        onFailure(messages);
      }

      async function saveFile(path) {
        const content = fileSystem.read(path);
        const pause = content.size / SAVED_BYTES_PER_MILLISECOND;
        nextTimes.set(path, performance.now() + pause);
        fileSystem.markChanged(path, false);
        runningSaves++;
        try {
          // The write starts at once. A page that ends runs no later code.
          await storage.write(path.slice(GAME_FOLDER.length + 1), content);
        } catch (error) {
          fileSystem.markChanged(path, true);
          fail(error.message);
        }
        runningSaves--;
      }

      /** Saves each changed file. A file that was saved a short time ago waits unless `isUrgent`. */
      function save(isUrgent) {
        if (isDiscarded) return;
        const error = emulator.flush();
        if (error) fail(error);
        clearTimeout(timer);
        for (const path of fileSystem.changedFiles(GAME_FOLDER)) {
          if (isUrgent || performance.now() >= (nextTimes.get(path) ?? 0)) {
            saveFile(path);
          } else scheduleSave();
        }
      }
      function scheduleSave() {
        clearTimeout(timer);
        timer = setTimeout(
          () => isPaused() ? scheduleSave() : save(),
          IDLE_TIME,
        );
      }
      return {
        save,
        scheduleSave,
        isSaving: () => !isDiscarded && runningSaves > 0,
      };
    },
    /** Deletes the changed files from the storage and ends all saves. The saves go on after a failure. */
    async discardChanges() {
      isDiscarded = true;
      try {
        await (await opening).clear();
      } catch (error) {
        isDiscarded = false;
        throw error;
      }
    },
  };
}
