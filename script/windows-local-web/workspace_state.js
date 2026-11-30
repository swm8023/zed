let database;

function open() {
    return database ??= new Promise((resolve, reject) => {
        const request = indexedDB.open("zed-workspaces", 2);
        request.onupgradeneeded = event => {
            if (event.oldVersion < 1) request.result
                .createObjectStore("states", { keyPath: ["project", "tab"] })
                .createIndex("project", "project");
            request.result.createObjectStore("drafts", { keyPath: ["project", "tab", "file"] })
                .createIndex("project", "project");
        };
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
    });
}

export async function loadState(project, tab, previousTab) {
    const db = await open();
    return new Promise((resolve, reject) => {
        const transaction = db.transaction(["states", "drafts"]);
        const layouts = transaction.objectStore("states").index("project").getAll(project);
        const drafts = transaction.objectStore("drafts").index("project").getAll(project);
        transaction.onabort = () => reject(transaction.error);
        transaction.oncomplete = () => {
            const states = layouts.result;
            const ownState = states.find(state => state.tab === tab)
                ?? states.find(state => state.tab === previousTab);
            const state = ownState ?? states.sort((left, right) => right.savedAt - left.savedAt)[0];
            const draftTab = ownState?.tab
                ?? drafts.result.find(draft => draft.tab === tab)?.tab
                ?? drafts.result.find(draft => draft.tab === previousTab)?.tab
                ?? state?.tab
                ?? drafts.result.sort((left, right) => right.savedAt - left.savedAt)[0]?.tab;
            resolve({ workspace: state?.workspace, drafts: drafts.result.filter(draft => draft.tab === draftTab) });
        };
    });
}

export async function saveState(project, tab, state) {
    const db = await open();
    return new Promise((resolve, reject) => {
        const transaction = db.transaction("states", "readwrite");
        transaction.oncomplete = () => resolve();
        transaction.onabort = () => reject(transaction.error);
        transaction.objectStore("states").put({ project, tab, savedAt: Date.now(), ...state });
    });
}

export async function saveDraft(project, tab, draft) {
    const db = await open();
    return new Promise((resolve, reject) => {
        const transaction = db.transaction("drafts", "readwrite");
        transaction.oncomplete = () => resolve();
        transaction.onabort = () => reject(transaction.error);
        const store = transaction.objectStore("drafts");
        const file = draft.path ?? `draft:${draft.workspace_id}:${draft.item_id}`;
        if (draft.contents == null) store.delete([project, tab, file]);
        else store.put({ ...draft, project, tab, file, savedAt: Date.now() });
    });
}
