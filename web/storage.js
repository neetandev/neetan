const DATABASE = "neetan";
const STORE = "changed-files";

/**
 * Opens the changed files of the game at `address` in the storage of the browser. Each file is one blob, and its key
 * holds the address and the path of the file.
 */
export async function openStorage(address) {
  const database = await new Promise((resolve, reject) => {
    const request = indexedDB.open(DATABASE, 1);
    request.onupgradeneeded = () => request.result.createObjectStore(STORE);
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
  /** Runs `action` on the store in one transaction. Firefox finishes a committed one also after the page ended. */
  const run = (mode, action) =>
    new Promise((resolve, reject) => {
      const transaction = database.transaction(STORE, mode);
      const request = action(transaction.objectStore(STORE));
      transaction.commit();
      transaction.oncomplete = () => resolve(request.result);
      transaction.onabort = () => reject(transaction.error);
    });
  const files = IDBKeyRange.bound([address], [address, []]);
  return {
    async paths() {
      const keys = await run("readonly", (store) => store.getAllKeys(files));
      return keys.map(([, path]) => path);
    },
    read: (path) => run("readonly", (store) => store.get([address, path])),
    write: (path, content) =>
      run("readwrite", (store) => store.put(content, [address, path])),
    clear: () => run("readwrite", (store) => store.delete(files)),
  };
}
