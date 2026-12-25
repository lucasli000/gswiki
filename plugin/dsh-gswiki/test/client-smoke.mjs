import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

let definition;
const created = [];
const observers = [];
const nav = {
  children: [],
  appendChild(element) {
    element.parentNode = this;
    this.children.push(element);
    return element;
  },
};

const document = {
  readyState: "complete",
  body: {},
  createElement(tagName) {
    const element = {
      tagName,
      id: "",
      style: {},
      parentNode: null,
      remove() {
        if (!this.parentNode) return;
        const siblings = this.parentNode.children;
        siblings.splice(siblings.indexOf(this), 1);
        this.parentNode = null;
      },
    };
    created.push(element);
    return element;
  },
  getElementById(id) {
    return created.find((element) => element.id === id) ?? null;
  },
  querySelector(selector) {
    return selector === 'nav[role="navigation"]' ? nav : null;
  },
  addEventListener() {},
  removeEventListener() {},
};

class MutationObserver {
  constructor(callback) {
    this.callback = callback;
    observers.push(this);
  }

  observe(target, options) {
    this.observed = { target, options };
  }

  disconnect() {
    this.disconnected = true;
  }
}

const window = {
  __ModuleLoader__: {
    load(value) {
      definition = value;
    },
  },
};

vm.runInNewContext(
  readFileSync(new URL("../client.js", import.meta.url), "utf8"),
  { window, document, MutationObserver },
);

const plugin = definition.factory(() => ({}));
assert.equal(typeof plugin, "object", "the client factory returns a plugin object");
assert.equal(typeof plugin.apply, "function", "the client plugin exposes apply()");
assert.equal(Array.isArray(plugin.inject), true, "the client plugin declares an inject array");
assert.equal(plugin.inject.length, 0, "the client plugin has no service dependencies");
assert.equal(observers.length, 0, "the factory has no DOM side effects");

const cleanups = [];
const ctx = {
  effect(fn) {
    const cleanup = fn();
    cleanups.push(cleanup);
    return cleanup;
  },
};

plugin.apply(ctx);
assert.equal(observers.length, 1, "apply creates one DOM observer");
assert.equal(nav.children.length, 1, "apply mounts the GS Wiki navigation link");
assert.equal(nav.children[0].href, "/gswiki/");
assert.equal(cleanups.length, 1, "apply owns its resources through ctx.effect");

cleanups[0]();
assert.equal(observers[0].disconnected, true, "disposal disconnects the observer");
assert.equal(nav.children.length, 0, "disposal removes the navigation link");

console.log("dsh-gswiki client smoke test passed: export contract, mount, cleanup");
