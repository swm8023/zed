const databaseName = "zed-directory-pages";
const storeName = "pages";
const maximumPages = 256;
const maximumPageBytes = 96 * 1024;
const lifetime = 12 * 60 * 60 * 1000;
let database;

function openDatabase() {
    if (typeof indexedDB === "undefined") return Promise.resolve(null);
    database ??= new Promise(resolve => {
        const request = indexedDB.open(databaseName, 1);
        request.onupgradeneeded = () => {
            const store = request.result.createObjectStore(storeName, { keyPath: "key" });
            store.createIndex("updated", "updated");
        };
        request.onsuccess = () => resolve(request.result);
        request.onerror = request.onblocked = () => resolve(null);
    });
    return database;
}

export async function readDirectoryPage(key) {
    const read = (async () => {
        const db = await openDatabase();
        if (!db) return undefined;
        return new Promise(resolve => {
            const transaction = db.transaction(storeName);
            const request = transaction.objectStore(storeName).get(key);
            request.onerror = () => resolve(undefined);
            request.onsuccess = () => {
                const record = request.result;
                if (record?.bytes instanceof Uint8Array
                    && record.bytes.byteLength <= maximumPageBytes
                    && Date.now() - record.updated < lifetime) {
                    resolve(record.bytes);
                } else {
                    resolve(undefined);
                }
            };
        });
    })();
    let timeout;
    try {
        return await Promise.race([
            read,
            new Promise(resolve => { timeout = setTimeout(resolve, 100); }),
        ]);
    } catch {
        return undefined;
    } finally {
        clearTimeout(timeout);
    }
}

export function writeDirectoryPage(key, bytes) {
    if (bytes.byteLength > maximumPageBytes) return;
    openDatabase().then(db => {
        if (!db) return;
        const transaction = db.transaction(storeName, "readwrite");
        const store = transaction.objectStore(storeName);
        store.put({ key, bytes, updated: Date.now() });
        const count = store.count();
        count.onsuccess = () => {
            let surplus = count.result - maximumPages;
            const oldest = store.index("updated").openCursor();
            oldest.onsuccess = () => {
                const cursor = oldest.result;
                if (!cursor || (surplus <= 0 && Date.now() - cursor.key < lifetime)) return;
                cursor.delete();
                surplus--;
                cursor.continue();
            };
        };
    }).catch(() => {});
}

function expansionStorageKey() {
    const frame = window.frameElement?.dataset;
    if (!frame?.project || !frame.tab) return undefined;
    return "zed-directory-expansion:" + JSON.stringify([frame.project, frame.tab]);
}

export function readDirectoryExpansion() {
    try {
        const key = expansionStorageKey();
        return key ? window.sessionStorage.getItem(key) ?? undefined : undefined;
    } catch {
        return undefined;
    }
}

export function writeDirectoryExpansion(value) {
    try {
        const key = expansionStorageKey();
        if (key && value.length <= 256 * 1024) window.sessionStorage.setItem(key, value);
    } catch {}
}
