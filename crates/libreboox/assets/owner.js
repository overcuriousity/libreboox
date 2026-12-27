// Owner pages. The helpers are exported for the tests; the listeners need a document.

// An upload's progress: the percent never goes back (htmx reports the response's download after the
// upload), and at 100 % the server is still checking the files.
export function uploadPercent(loaded, total, before) {
  if (!(total > 0)) return before;
  return Math.max(before, Math.min(100, Math.floor((loaded * 100) / total)));
}

export function uploadText(files, percent) {
  const what = files === 1 ? "1 file" : `${files} files`;
  return percent >= 100 ? `Sent ${what}; checking them…` : `Uploading ${what}…`;
}

// Whether a successful htmx request came from an element marked data-lb-keep-open. When the swap
// removed that element (the picker replaces itself), htmx fires afterRequest a second time on the
// nearest ancestor still in the page and sets `elt` to it; `requestConfig.elt` stays the sender.
export function keepOpen(detail) {
  const sender = detail.requestConfig?.elt ?? detail.elt;
  return Boolean(detail.successful && sender?.closest?.("[data-lb-keep-open]"));
}

if (typeof document !== "undefined") {
  // htmx settles the `class` of every element whose id is in both the old and the new
  // content (`attributesToSettle`, STK-06): after the swap it puts back the class the server sent.
  // For a select that oc-kit's menu.js upgraded during that swap, this drops `oc-select-native`, and
  // the native control shows next to its menu button. Put the class back once the swap has settled.
  document.addEventListener("htmx:afterSettle", () => {
    for (const s of document.querySelectorAll("select[data-oc-upgraded]:not(.oc-select-native)")) {
      s.classList.add("oc-select-native");
    }
  });

  // The folder picker browses inside its dialog. oc-kit closes a dialog after any successful request
  // from inside it, so a successful request from an element marked data-lb-keep-open stops that event
  // first (both times htmx fires it, see keepOpen). A failed one passes, so oc-kit's busy state is
  // cleared (the dialog stays open anyway).
  document.addEventListener("htmx:afterRequest", (e) => {
    if (keepOpen(e.detail)) e.stopImmediatePropagation();
  }, true);
  // A dialog sent with data-lb-show (the picker after an account was added) opens as a modal.
  const showSent = () => {
    for (const d of document.querySelectorAll("dialog[data-lb-show]:not([open])")) {
      d.removeAttribute("data-lb-show");
      d.showModal();
    }
  };
  document.addEventListener("htmx:afterSettle", showSent);
  document.addEventListener("DOMContentLoaded", showSent);

  // A file over the upload limit is refused before anything is sent: the request is cancelled and
  // the files are named under the upload box.
  document.addEventListener("htmx:beforeRequest", (e) => {
    const input = e.detail.elt.querySelector?.("input[data-lb-max]");
    if (!input) return;
    const max = Number(input.dataset.lbMax);
    const big = [...input.files].filter((f) => f.size > max).map((f) => f.name);
    const box = document.getElementById(input.getAttribute("aria-describedby"));
    if (box) box.hidden = big.length === 0;
    if (big.length === 0) return;
    e.preventDefault();
    input.value = "";
    const text = box?.querySelector(".oc-notice__text");
    if (text) text.textContent = `Larger than 512 MiB, not uploaded: ${big.join(", ")}. Nothing was sent.`;
  });

  // An upload box (form[data-lb-progress]) sends on change: its progress shows under it, the file
  // input is off until the answer, and a failed upload says so. A success's notices report each file.
  const uploads = new WeakMap();
  const part = (box, name) => box.querySelector(`[data-lb-${name}]`);
  document.addEventListener("htmx:beforeRequest", (e) => {
    const form = e.detail.elt;
    const box = form.dataset?.lbProgress && document.getElementById(form.dataset.lbProgress);
    const input = form.querySelector?.('input[type="file"]');
    if (e.defaultPrevented || !box || !input || input.files.length === 0) return;
    uploads.set(form, { box, input, files: input.files.length, percent: 0 });
    box.hidden = false;
    part(box, "failed").hidden = true;
    part(box, "bar").hidden = false;
    part(box, "bar").querySelector("progress").value = 0;
    part(box, "pct").textContent = "0 %";
    part(box, "text").textContent = uploadText(input.files.length, 0);
    input.disabled = true;
    form.setAttribute("aria-busy", "true");
  });
  document.addEventListener("htmx:xhr:progress", (e) => {
    const u = uploads.get(e.target);
    if (!u || !e.detail.lengthComputable) return;
    u.percent = uploadPercent(e.detail.loaded, e.detail.total, u.percent);
    part(u.box, "bar").querySelector("progress").value = u.percent;
    part(u.box, "pct").textContent = `${u.percent} %`;
    const text = uploadText(u.files, u.percent);
    if (part(u.box, "text").textContent !== text) part(u.box, "text").textContent = text;
  });
  document.addEventListener("htmx:afterRequest", (e) => {
    const form = e.detail.elt;
    const u = uploads.get(form);
    if (!u) return;
    uploads.delete(form);
    u.input.disabled = false;
    form.removeAttribute("aria-busy");
    if (e.detail.successful) {
      u.box.hidden = true;
      u.input.value = "";
    } else {
      part(u.box, "bar").hidden = true;
      // A refusal that says why (409, 422: a restore upload) shows its sentence instead.
      const xhr = e.detail.xhr;
      const why = [409, 422].includes(xhr?.status) && xhr.responseText.length < 300 ? xhr.responseText : "";
      part(u.box, "text").textContent = why;
      part(u.box, "failed").hidden = why !== "";
    }
  });

  // A form's submit button shows oc-kit's busy state after 400 ms, like a button that posts itself.
  const busy = new WeakMap();
  document.addEventListener("htmx:beforeRequest", (e) => {
    const button = e.detail.elt instanceof HTMLFormElement && e.detail.elt.querySelector('button[type="submit"]');
    if (!button || e.defaultPrevented) return;
    busy.set(e.detail.elt, setTimeout(() => button.setAttribute("aria-busy", "true"), 400));
  });
  document.addEventListener("htmx:afterRequest", (e) => {
    if (!busy.has(e.detail.elt)) return;
    clearTimeout(busy.get(e.detail.elt));
    busy.delete(e.detail.elt);
    e.detail.elt.querySelector('button[type="submit"]')?.removeAttribute("aria-busy");
  });
}
