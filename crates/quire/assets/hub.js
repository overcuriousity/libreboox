// The Template Hub's only script. A tap hands the button's library JSON to the notes app through the
// bridge it injects (window.native.downloadLibrary); the app reports progress back through
// window.refreshProgress. The script loads nothing and uses no other bridge call except
// checkLocalLibraries, to mark templates that are already added.
(function () {
  "use strict";

  var bridge = window.native;
  var copy = document.body.dataset;
  var buttons = Array.prototype.slice.call(document.querySelectorAll("button[data-library]"));

  // Status values from the app: 0 not started, 1 downloading, 2 downloaded but not imported,
  // 3 added, -1 failed. Only a live report (live is true) makes a button busy; a state read on load
  // leaves every button tappable, and "downloaded but not imported" always offers Add again.
  function show(report, live) {
    var r = report;
    if (typeof r === "string") {
      try {
        r = JSON.parse(r);
      } catch (e) {
        return;
      }
    }
    if (!r || typeof r.id !== "string") {
      return;
    }
    var b = document.getElementById(r.id);
    if (!b || !b.hasAttribute("data-library")) {
      return;
    }
    var status = Number(r.status);
    var percent = Math.max(0, Math.min(100, Math.round(Number(r.percent) || 0)));
    var label = copy.add;
    var busy = false;
    if (status === 1) {
      label = percent + " %";
      busy = live;
    } else if (status === 2) {
      label = live ? "100 %" : copy.add;
    } else if (status === 3) {
      label = copy.added;
    } else if (status === -1) {
      label = copy.retry;
    }
    b.textContent = label;
    b.disabled = busy;
  }

  window.refreshProgress = function (report) {
    show(report, true);
  };

  if (!bridge || typeof bridge.downloadLibrary !== "function") {
    document.getElementById("no-bridge").hidden = false;
    buttons.forEach(function (b) {
      b.disabled = true;
    });
    return;
  }

  buttons.forEach(function (b) {
    b.addEventListener("click", function () {
      b.disabled = true;
      b.textContent = "0 %";
      bridge.downloadLibrary(b.dataset.library);
    });
  });

  if (buttons.length && typeof bridge.checkLocalLibraries === "function") {
    try {
      var list = buttons.map(function (b) {
        return JSON.parse(b.dataset.library);
      });
      var states = JSON.parse(bridge.checkLocalLibraries(JSON.stringify(list)));
      if (Array.isArray(states)) {
        states.forEach(function (s) {
          if (s && Number(s.status) !== 0) {
            show(s, false);
          }
        });
      }
    } catch (e) {
      // The answer is optional; without it every button stays "Add".
    }
  }
})();
