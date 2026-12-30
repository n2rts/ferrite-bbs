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
    var pad = 14;
    var w = tip.offsetWidth, hgt = tip.offsetHeight;
    var left = Math.min(x + pad, window.innerWidth - w - 8);
    var top = y + pad + hgt > window.innerHeight ? y - hgt - pad : y + pad;
    tip.style.left = Math.max(8, left) + "px";
    tip.style.top = Math.max(8, top) + "px";
    tip.hidden = false;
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
  // until the new one is in.
  var live = document.querySelectorAll("[data-live][id]");
  if (live.length) {
    var every = Math.max(30, Number(live[0].getAttribute("data-live")) || 30) * 1000;
    var busy = false;
    window.setInterval(function () {
      if (busy || document.hidden) return;
      busy = true;
      live.forEach(function (el) { el.classList.add("loading"); });
      fetch(window.location.href, { credentials: "same-origin", headers: { "X-Requested-With": "fetch" } })
        .then(function (r) { return r.ok ? r.text() : Promise.reject(r.status); })
        .then(function (html) {
          var doc = new DOMParser().parseFromString(html, "text/html");
          live = Array.prototype.map.call(live, function (el) {
            var fresh = doc.getElementById(el.id);
            if (!fresh) return el;
            var node = document.importNode(fresh, true);
            el.replaceWith(node);
            return node;
          });
        })
        .catch(function () {})
        .finally(function () {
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
