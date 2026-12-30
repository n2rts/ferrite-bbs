// ferrite-bbs web interface: small enhancements, all optional. Every page
// works without this file; it adds chart tooltips, sections that refresh
// themselves, the theme switch without a reload, and select all or none in
// the hold queue. Text from the page is set with textContent, never parsed
// as markup; refreshed sections are the server's own escaped HTML.
"use strict";

(function () {
  // Chart tooltips: each chart's hit areas carry data-tip-head (the bucket)
  // and data-tip-rows ("name\tvalue\tslot" lines). Same on keyboard focus.
  var tip = null;

  function showTip(target, x, y) {
    var head = target.getAttribute("data-tip-head");
    var rows = target.getAttribute("data-tip-rows");
    if (head === null || rows === null) return;
    if (!tip) {
      tip = document.createElement("div");
      tip.className = "tip";
      tip.setAttribute("role", "status");
      document.body.appendChild(tip);
    }
    tip.replaceChildren();
    var h = document.createElement("div");
    h.className = "tip-head";
    h.textContent = head;
    tip.appendChild(h);
    rows.split("\n").forEach(function (line) {
      var parts = line.split("\t");
      if (parts.length < 3) return;
      var row = document.createElement("div");
      row.className = "tip-row";
      var key = document.createElement("span");
      key.className = "tip-key key " + parts[2];
      var value = document.createElement("strong");
      value.textContent = parts[1];
      var name = document.createElement("span");
      name.textContent = parts[0];
      row.append(key, value, name);
      tip.appendChild(row);
    });
    // Shown before it's measured: hidden, it has no size, and a tip near
    // the right edge would be placed past it. Nothing is drawn in between.
    tip.hidden = false;
    var pad = 14;
    var w = tip.offsetWidth, hgt = tip.offsetHeight;
    var left = Math.min(x + pad, window.innerWidth - w - 8);
    var top = y + pad + hgt > window.innerHeight ? y - hgt - pad : y + pad;
    tip.style.left = Math.max(8, left) + "px";
    tip.style.top = Math.max(8, top) + "px";
    crosshair(target);
  }

  function hideTip() {
    if (tip) tip.hidden = true;
    document.querySelectorAll(".chart .crosshair").forEach(function (l) { l.remove(); });
  }

  // On a line chart, a hairline at the bucket under the pointer.
  function crosshair(target) {
    var x = target.getAttribute("data-x");
    var svg = target.ownerSVGElement;
    if (x === null || !svg) return;
    var line = svg.querySelector(".crosshair");
    if (!line) {
      line = document.createElementNS("http://www.w3.org/2000/svg", "line");
      line.setAttribute("class", "crosshair");
      svg.insertBefore(line, svg.querySelector(".hit"));
    }
    var y = target.getAttribute("y"), h = target.getAttribute("height");
    line.setAttribute("x1", x);
    line.setAttribute("x2", x);
    line.setAttribute("y1", y);
    line.setAttribute("y2", String(Number(y) + Number(h)));
  }

  document.addEventListener("pointermove", function (e) {
    var t = e.target;
    if (t instanceof Element && t.matches(".chart .hit")) {
      showTip(t, e.clientX, e.clientY);
    } else if (tip && !tip.hidden) {
      hideTip();
    }
  });
  document.addEventListener("focusin", function (e) {
    var t = e.target;
    if (t instanceof Element && t.matches(".chart .hit")) {
      var r = t.getBoundingClientRect();
      showTip(t, r.left + r.width / 2, r.top + r.height / 3);
    }
  });
  document.addEventListener("focusout", hideTip);
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") hideTip();
  });

  // Sections marked data-live refresh themselves: the page is fetched
  // again and each such section replaced by its new self, at most every
  // 30 seconds, and not while the tab is hidden. The old one stays, dimmed,
  // until the new one is in. A refresh that fails, takes too long, or
  // comes back without every section leaves them all as they were, and
  // says so above them until one works; signed out (the server sends the
  // fetch elsewhere), the page is loaded again, and the server says where
  // to go. Every live section is on its page whatever it holds, so one
  // missing means the page isn't what it was: reload it to see it now.
  var live = document.querySelectorAll("[data-live][id]");
  if (live.length) {
    var every = Math.max(30, Number(live[0].getAttribute("data-live")) || 30) * 1000;
    var busy = false;
    var shownAt = new Date();
    var stale = document.createElement("p");
    stale.className = "alert warn";
    stale.setAttribute("role", "status");
    stale.hidden = true;
    live[0].before(stale);
    var utc = function (d) { return d.toISOString().slice(11, 16) + " UTC"; };
    window.setInterval(function () {
      if (busy || document.hidden) return;
      busy = true;
      var abort = new AbortController();
      var timer = window.setTimeout(function () { abort.abort(); }, every - 5000);
      live.forEach(function (el) { el.classList.add("loading"); });
      fetch(window.location.href, {
        credentials: "same-origin",
        headers: { "X-Requested-With": "fetch" },
        signal: abort.signal
      })
        .then(function (r) {
          if (r.redirected || r.status === 401 || r.status === 403) {
            window.location.reload();
            return null;
          }
          if (!r.ok) throw new Error("status " + r.status);
          return r.text();
        })
        .then(function (html) {
          if (html === null) return;
          var doc = new DOMParser().parseFromString(html, "text/html");
          var fresh = Array.prototype.map.call(live, function (el) { return doc.getElementById(el.id); });
          if (fresh.some(function (f) { return !f; })) throw new Error("changed");
          live = fresh.map(function (f, i) {
            var node = document.importNode(f, true);
            live[i].replaceWith(node);
            return node;
          });
          shownAt = new Date();
          stale.hidden = true;
        })
        .catch(function (e) {
          stale.textContent = e && e.message === "changed"
            ? "This page has changed since " + utc(shownAt) + ": reload it to see it as it is now."
            : "Not up to date: this is the page as of " + utc(shownAt) + ". Trying again every " +
              every / 1000 + " seconds.";
          stale.hidden = false;
        })
        .finally(function () {
          window.clearTimeout(timer);
          live.forEach(function (el) { el.classList.remove("loading"); });
          busy = false;
        });
    }, every);
  }

  // The theme switch: set without a reload (the form works without this).
  document.addEventListener("submit", function (e) {
    var form = e.target;
    if (!(form instanceof HTMLFormElement) || !form.classList.contains("theme-form")) return;
    var button = e.submitter;
    if (!button || button.name !== "theme") return;
    e.preventDefault();
    var body = new URLSearchParams({ theme: button.value, back: "/" });
    fetch("/theme", { method: "POST", credentials: "same-origin", body: body, redirect: "manual" })
      .then(function () {
        var root = document.documentElement;
        if (button.value === "auto") root.removeAttribute("data-theme");
        else root.setAttribute("data-theme", button.value);
        document.querySelectorAll(".theme-form button[name=theme]").forEach(function (b) {
          b.setAttribute("aria-pressed", b.value === button.value ? "true" : "false");
        });
      })
      .catch(function () { form.submit(); });
  });

  // Select all or none in the hold queue, in place (the buttons reload the
  // page with every box ticked or none, without this).
  document.addEventListener("click", function (e) {
    var b = e.target;
    if (!(b instanceof HTMLButtonElement) || b.name !== "select" || !b.form) return;
    e.preventDefault();
    var on = b.value === "all";
    b.form.querySelectorAll("input[type=checkbox][name=pick]").forEach(function (c) { c.checked = on; });
  });
})();
