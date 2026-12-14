// Owner pages. htmx settles the `class` of every element whose id is in both the old and the new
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
// first. A failed one passes, so oc-kit's busy state is cleared (the dialog stays open anyway).
document.addEventListener("htmx:afterRequest", (e) => {
  if (e.detail.successful && e.detail.elt.closest?.("[data-lb-keep-open]")) e.stopImmediatePropagation();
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

// A book over the upload limit is refused before anything is sent: the request is cancelled and
// the files are named under the upload box.
document.addEventListener("htmx:beforeRequest", (e) => {
  const input = e.detail.elt.querySelector?.("input[data-lb-max]");
  if (!input) return;
  const max = Number(input.dataset.lbMax);
  const big = [...input.files].filter((f) => f.size > max).map((f) => f.name);
  const box = document.getElementById("lib-files-error");
  if (box) box.hidden = big.length === 0;
  if (big.length === 0) return;
  e.preventDefault();
  input.value = "";
  const text = box?.querySelector(".oc-notice__text");
  if (text) text.textContent = `Larger than 512 MiB, not uploaded: ${big.join(", ")}. Nothing was sent.`;
});
