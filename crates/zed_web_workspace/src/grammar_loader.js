const CACHE_DB_NAME = "zed-web-grammars";
const CACHE_DB_VERSION = 1;
const CACHE_STORE_NAME = "grammars";

let cacheDatabasePromise;

function openGrammarCache() {
    if (typeof indexedDB === "undefined") {
        return Promise.resolve(null);
    }
    if (!cacheDatabasePromise) {
        cacheDatabasePromise = new Promise((resolve) => {
            try {
                const request = indexedDB.open(CACHE_DB_NAME, CACHE_DB_VERSION);
                request.onupgradeneeded = () => {
                    const db = request.result;
                    if (!db.objectStoreNames.contains(CACHE_STORE_NAME)) {
                        db.createObjectStore(CACHE_STORE_NAME, { keyPath: ["name", "sha256"] });
                    }
                };
                request.onsuccess = () => resolve(request.result);
                request.onerror = () => resolve(null);
                request.onblocked = () => resolve(null);
            } catch {
                resolve(null);
            }
        });
    }
    return cacheDatabasePromise;
}

export async function fetchGrammarBytes(url) {
    const response = await fetch(url);
    if (!response.ok) {
        throw new Error(`Fetching grammar ${url} failed (${response.status})`);
    }
    return new Uint8Array(await response.arrayBuffer());
}

export async function decompressGzipBytes(bytes) {
    if (typeof DecompressionStream !== "function") {
        throw new Error("Browser does not support DecompressionStream");
    }
    // Copy out of shared WASM linear memory before constructing a Blob.
    const unshared = new Uint8Array(bytes.byteLength);
    unshared.set(bytes);
    const stream = new Blob([unshared]).stream().pipeThrough(new DecompressionStream("gzip"));
    return new Uint8Array(await new Response(stream).arrayBuffer());
}

export async function readCachedGrammar(name, expectedSha256) {
    try {
        const db = await openGrammarCache();
        if (!db) return null;
        return await new Promise((resolve) => {
            const transaction = db.transaction(CACHE_STORE_NAME, "readonly");
            const request = transaction.objectStore(CACHE_STORE_NAME).get([name, expectedSha256]);
            request.onsuccess = () => {
                const record = request.result;
                if (
                    record &&
                    record.sha256 === expectedSha256 &&
                    record.bytes instanceof ArrayBuffer
                ) {
                    resolve(new Uint8Array(record.bytes));
                } else {
                    resolve(null);
                }
            };
            request.onerror = () => resolve(null);
            transaction.onabort = () => resolve(null);
        });
    } catch {
        return null;
    }
}

export async function writeCachedGrammar(name, sha256, bytes) {
    try {
        const db = await openGrammarCache();
        if (!db) return;
        const unshared = new Uint8Array(bytes.byteLength);
        unshared.set(bytes);
        await new Promise((resolve) => {
            const transaction = db.transaction(CACHE_STORE_NAME, "readwrite");
            transaction.objectStore(CACHE_STORE_NAME).put({
                name,
                sha256,
                bytes: unshared.buffer,
                savedAt: Date.now(),
            });
            transaction.oncomplete = () => resolve();
            transaction.onabort = () => resolve();
            transaction.onerror = () => resolve();
        });
    } catch {
        // Ignore quota or private-browsing storage failures and keep using in-memory cache.
    }
}
