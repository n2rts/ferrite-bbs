// What static/app.js does, checked without a browser: sections that
// refresh themselves (a failure said until one works, a page that changed,
// a viewer signed out, a refresh that takes too long, a hidden tab) and a
// chart tooltip kept on screen. The page is a small stand-in for the DOM,
// with sizes, fetch, and timers of its own. Node's own runner and modules,
// nothing installed:
//
//     node --test crates/web/tests/app.test.cjs
//
// FERRITE_APP_JS=<path> checks another copy of the script instead (an
// older one, to see these fail). A browser is still the check for layout.
"use strict";

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const assert = require("node:assert/strict");
const test = require("node:test");

const script = process.env.FERRITE_APP_JS || path.join(__dirname, "..", "static", "app.js");
const source = fs.readFileSync(script, "utf8");

// The script run on a page with these live sections; what it did is in the
// object returned.
function page(ids = ["log"]) {
  const listeners = {};
  const did = { replaced: [] };
  class Element {
    style = {};
    id = "";
    hidden = false;
    classList = { add() {}, remove() {} };
    // A hidden element has no size, as in a browser.
    get offsetWidth() { return this.hidden ? 0 : 180; }
    get offsetHeight() { return this.hidden ? 0 : 60; }
    getAttribute(key) {
      return { "data-live": "30", "data-tip-head": "Dec 29 17:00Z", "data-tip-rows": "AXIP-1\t8\ts1" }[key] ?? null;
    }
    // Near the right edge of a 400-wide window.
    getBoundingClientRect() { return { left: 390, top: 120, width: 4, height: 12 }; }
    matches(selector) { return selector === ".chart .hit"; }
    append() {}
    appendChild() {}
    replaceChildren() {}
    setAttribute() {}
    before(node) { did.notice = node; }
    replaceWith(node) { did.replaced.push(node.id); }
  }
  const sections = ids.map((id) => Object.assign(new Element(), { id }));
  const document = {
    hidden: false,
    addEventListener(type, fn) { listeners[type] = fn; },
    querySelectorAll(s) { return s === "[data-live][id]" ? sections : []; },
    importNode(n) { return n; },
    createElement() { return new Element(); },
    body: { appendChild(node) { did.tip = node; } },
  };
  const window = {
    innerWidth: 400,
    innerHeight: 300,
    location: { href: "/sysop", reload() { did.reloaded = true; } },
    setInterval(fn, ms) { did.tick = fn; did.every = ms; },
    setTimeout(fn, ms) { did.giveUp = fn; did.giveUpAfter = ms; return 1; },
    clearTimeout() { did.giveUp = null; },
  };
  // A fetched page: "all" has every section, a section's id has only that
  // one, anything else none.
  class DOMParser {
    parseFromString(body) {
      return {
        getElementById(id) {
          return body === "all" || body === id ? Object.assign(new Element(), { id }) : null;
        },
      };
    }
  }
  let response = null;
  did.fetches = 0;
  const fetch = (url, options) => {
    did.fetches++;
    if (response) return Promise.resolve(response);
    // No answer yet: only giving up ends it.
    return new Promise((resolve, reject) => {
      options.signal.addEventListener("abort", () => reject(new Error("aborted")), { once: true });
    });
  };
  vm.runInNewContext(source, { document, window, Element, DOMParser, fetch, AbortController });
  did.document = document;
  // One refresh, answered so, and whatever follows from it.
  did.refresh = async (status, body, redirected = false) => {
    response = { status, ok: status >= 200 && status < 300, redirected, text: async () => body };
    did.tick();
    await new Promise((resolve) => setImmediate(resolve));
  };
  did.focus = () => listeners.focusin({ target: new Element() });
  did.blur = () => listeners.focusout();
  return did;
}

test("a refresh sent elsewhere (signed out) loads the page again", async () => {
  const p = page();
  await p.refresh(200, "the login page", true);
  assert.equal(p.reloaded, true);
  assert.deepEqual(p.replaced, []);
});

test("401 or 403 loads the page again, and replaces nothing", async () => {
  for (const status of [401, 403]) {
    const p = page();
    await p.refresh(status, "");
    assert.equal(p.reloaded, true, `${status}`);
    assert.deepEqual(p.replaced, [], `${status}`);
  }
});

test("a refresh that fails says so until one works", async () => {
  const p = page();
  assert.equal(p.notice.hidden, true, "nothing to say at first");
  await p.refresh(503, "busy");
  assert.equal(p.notice.hidden, false);
  assert.equal(p.notice.textContent, "Not up to date: trying again every 30 seconds.");
  assert.deepEqual(p.replaced, []);
  await p.refresh(200, "all");
  assert.deepEqual(p.replaced, ["log"]);
  assert.equal(p.notice.hidden, true);
});

test("the server's Updated line goes with the sections, never alone, and no notice has a time", async () => {
  const ids = ["updated", "health", "kpis", "partners", "status-details"];
  const p = page(ids);
  await p.refresh(503, "");
  assert.deepEqual(p.replaced, []);
  assert.doesNotMatch(p.notice.textContent, /\d\d:\d\d/);
  await p.refresh(200, "all");
  assert.deepEqual(p.replaced, ids);
  assert.equal(p.notice.hidden, true);
  await p.refresh(200, "updated");
  assert.deepEqual(p.replaced, ids, "the time alone, without its sections, isn't shown");
  assert.doesNotMatch(p.notice.textContent, /\d\d:\d\d/);
});

test("a page without its section says it changed", async () => {
  const p = page();
  await p.refresh(200, "something else");
  assert.equal(p.notice.hidden, false);
  assert.equal(p.notice.textContent, "This page has changed: reload it to see it as it is now.");
  assert.deepEqual(p.replaced, []);
});

test("without every section, none is replaced", async () => {
  const p = page(["health", "kpis", "partners"]);
  await p.refresh(200, "kpis");
  assert.deepEqual(p.replaced, [], "kpis alone isn't put in");
  assert.equal(p.notice.hidden, false);
  await p.refresh(200, "all");
  assert.deepEqual(p.replaced, ["health", "kpis", "partners"]);
  assert.equal(p.notice.hidden, true);
});

test("a refresh that takes too long is given up, and the next one goes", async () => {
  const p = page();
  p.tick();
  assert.equal(p.every, 30000);
  assert.equal(p.giveUpAfter, 25000);
  p.tick();
  assert.equal(p.fetches, 1, "one at a time");
  p.giveUp();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(p.notice.hidden, false);
  assert.equal(p.notice.textContent, "Not up to date: trying again every 30 seconds.");
  await p.refresh(200, "all");
  assert.equal(p.fetches, 2);
  assert.deepEqual(p.replaced, ["log"]);
  assert.equal(p.notice.hidden, true);
  assert.equal(p.giveUp, null, "its timer cleared");
});

test("nothing is fetched while the tab is hidden", async () => {
  const p = page();
  p.document.hidden = true;
  p.tick();
  assert.equal(p.fetches, 0);
  p.document.hidden = false;
  await p.refresh(200, "all");
  assert.deepEqual(p.replaced, ["log"]);
});

test("a tooltip shown again near the right edge stays on screen", () => {
  const p = page();
  for (const time of ["first", "second", "third"]) {
    p.focus();
    assert.equal(p.tip.hidden, false, time);
    const right = parseFloat(p.tip.style.left) + p.tip.offsetWidth;
    assert.ok(right <= 400 - 8, `${time} time: its right edge at ${right}`);
    p.blur();
    assert.equal(p.tip.hidden, true, time);
  }
});
