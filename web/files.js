/** The folder with the files of a prepared game. */
export const GAME_FOLDER = "/game";
/** The folder with the images from the computer of the player. */
export const OWN_FOLDER = "/own";

/** The time that a browser has for the start of a download in milliseconds. */
const DOWNLOAD_START_TIME = 60000;

/** Returns the last part of `path`. */
export const nameOf = (path) => path.split("/").at(-1);

/**
 * Wraps the file system `FS` of the emulator. A file without changes has the modification time zero, and each write of
 * the machine gives it the current time.
 */
export function wrapFiles(FS) {
  let folderCount = 0;
  FS.mkdir(GAME_FOLDER);
  FS.mkdir(OWN_FOLDER);

  function markChanged(path, isChanged) {
    const time = isChanged ? Date.now() : 0;
    FS.utime(path, time, time);
  }

  /** Creates the unchanged file `path` with its folder. The file system takes `bytes` over without a copy. */
  function write(path, bytes) {
    FS.mkdirTree(path.slice(0, path.lastIndexOf("/")));
    FS.writeFile(path, bytes, { canOwn: true });
    markChanged(path, false);
  }

  /** Returns the paths of the changed files below `folder`. */
  function changedFiles(folder) {
    return FS.readdir(folder).flatMap((name) => {
      if ([".", ".."].includes(name)) return [];
      const path = `${folder}/${name}`;
      const { mode, mtime } = FS.stat(path);
      if (FS.isDir(mode)) return changedFiles(path);
      return mtime.getTime() === 0 ? [] : [path];
    });
  }

  /** Returns the content of the file `path`. The blob takes the only copy of the bytes. */
  function read(path) {
    const { contents, usedBytes } = FS.lookupPath(path).node;
    return new Blob([contents.subarray(0, usedBytes)]);
  }

  return {
    write,
    read,
    markChanged,
    changedFiles,
    /** Saves the file `path` to the computer of the player. */
    download(path) {
      const href = URL.createObjectURL(read(path));
      Object.assign(document.createElement("a"), {
        href,
        download: nameOf(path),
      }).click();
      setTimeout(() => URL.revokeObjectURL(href), DOWNLOAD_START_TIME);
      if (path.startsWith(OWN_FOLDER)) markChanged(path, false);
    },
    /**
     * Puts `files` of the player into one new folder. Returns their names and paths. `onError` gets the name of each
     * file that fails and the message.
     */
    async add(files, onError) {
      const folder = `${OWN_FOLDER}/${folderCount++}`;
      const images = [];
      for (const file of files) {
        const path = `${folder}/${file.name.toWellFormed()}`;
        try {
          write(path, new Uint8Array(await file.arrayBuffer()));
          images.push({ name: file.name, path });
        } catch (error) {
          onError(file.name, error.message);
        }
      }
      return images;
    },
  };
}
