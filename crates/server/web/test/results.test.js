// The result list against a minimal fake document: while the search index is built, the page says
// that torrents are missing, also above "No results".

import assert from "node:assert/strict";

class Node0 {
  /** @param {number} type */
  constructor(type) {
    this.nodeType = type;
    /** @type {any[]} */
    this.childNodes = [];
    this.data = "";
    this.dataset = {};
  }

  /** @param {any} c */
  appendChild(c) {
    this.childNodes.push(c);
    return c;
  }

  /** @param {any[]} c */
  replaceChildren(...c) {
    this.childNodes = c;
  }

  /** @returns {string} */
  get textContent() {
    return this.nodeType === 3 ? this.data : this.childNodes.map((c) => c.textContent).join("\n");
  }

  set textContent(v) {
    this.childNodes = v === "" ? [] : [text(String(v))];
  }

  getBoundingClientRect() {
    return { top: 0 };
  }

  setAttribute() {}
  addEventListener() {}
}

/** @param {string} s */
function text(s) {
  const n = new Node0(3);
  n.data = s;
  return n;
}

const g = /** @type {any} */ (globalThis);
g.document = {
  createElement: () => new Node0(1),
  createElementNS: () => new Node0(1),
  createTextNode: text,
};
g.IntersectionObserver ??= class {
  observe() {}
  disconnect() {}
};

// Not the Search route: a search then leaves the address alone.
g.location ??= { pathname: "/saved", search: "" };

const prefs = await import("../js/prefs.js");
const { createAppStore } = await import("../js/store.js");
const { createSearchController } = await import("../js/views/search-controller.js");
const { createResults } = await import("../js/views/results.js");

const LINE = "The search index is still being built: some torrents are missing.";

Deno.test("a partial answer says that torrents are missing", async () => {
  /** @type {any} */
  let answer = null;
  const ctx = /** @type {any} */ ({
    store: createAppStore(),
    health: { features: () => new Set(), has: () => false, refresh: () => Promise.resolve({}) },
    cache: { get: () => Promise.resolve(null), put: () => Promise.resolve() },
    api: { post: () => Promise.resolve(answer) },
  });
  const controller = createSearchController(ctx);
  const results = createResults({ ctx, controller, scrollRoot: () => null, selected: () => null });
  /** @param {any} page */
  const shown = async (page) => {
    answer = page;
    const done = new Promise((resolve) => {
      const off = controller.subscribe((v) => {
        if (v.loading) return;
        off();
        resolve(undefined);
      });
    });
    controller.submit();
    await done;
    return results.el.textContent ?? "";
  };
  try {
    const empty = await shown({ hits: [], total: 0, total_is_lower_bound: true, partial: true });
    assert.ok(empty.includes(LINE), empty);
    assert.ok(empty.includes("No results."), empty);
    const whole = await shown({ hits: [], total: 0 });
    assert.ok(!whole.includes(LINE), whole);
  } finally {
    results.destroy();
    // Deno's localStorage persists between runs.
    prefs.setRaw(prefs.KEYS.lastSearch, null);
  }
});
