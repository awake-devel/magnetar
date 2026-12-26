// The Swarm card against a minimal fake document: peers known at discovery are not shown as the
// answer of a seed check.

import assert from "node:assert/strict";

class Node0 {
  /** @param {number} type */
  constructor(type) {
    this.nodeType = type;
    /** @type {any[]} */
    this.childNodes = [];
    this.data = "";
  }

  /** @param {any} c */
  appendChild(c) {
    this.childNodes.push(c);
    return c;
  }

  /** @returns {string} */
  get textContent() {
    return this.nodeType === 3 ? this.data : this.childNodes.map((c) => c.textContent).join("\n");
  }

  set textContent(v) {
    this.childNodes = [text(String(v))];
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

/** @type {any} */ (globalThis).document ??= {
  createElement: () => new Node0(1),
  createElementNS: () => new Node0(1),
  createTextNode: text,
};

const { swarmCard } = await import("../js/views/swarm-card.js");

/** @param {import("../js/types-stats.js").Liveness | null} liveness */
function shown(liveness) {
  return swarmCard({
    liveness,
    bestPeers: null,
    checking: false,
    history: null,
    showHistory: false,
    graphs: false,
    infohash: "ab".repeat(20),
    onCheck: () => {},
  }).textContent ?? "";
}

Deno.test("peers known at discovery are not a seed check", () => {
  const seen = { source: "discovery", dht_peers_est: 3, checked_at: 1, trackers_ok: 0, trackers_failed: 0 };
  const card = shown(seen);
  assert.ok(card.includes("3 peers known when its metadata was fetched; no seed check has answered yet"), card);
  for (const no of ["checked", "via", "trackers", "seeders", "seeded"]) assert.ok(!card.includes(no), `${no}: ${card}`);
  assert.ok(shown({ ...seen, dht_peers_est: 1 }).includes("1 peer known"));
});

Deno.test("the answer of a check, and no answer at all", () => {
  const card = shown({ source: "udp", seeders: 7, leechers: 2, dht_peers_est: 3, checked_at: 1, trackers_ok: 1 });
  for (const yes of ["Swarm seeded", "7 seeders · 2 leechers", "≈3 DHT peers", "via udp · trackers 1 ok / 0 failed"]) {
    assert.ok(card.includes(yes), `${yes}: ${card}`);
  }
  assert.ok(shown(null).includes("Not checked yet"));
});
