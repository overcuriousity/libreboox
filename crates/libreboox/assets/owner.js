// Owner pages. htmx settles the `class` of every element whose id is in both the old and the new
// content (`attributesToSettle`, STK-06): after the swap it puts back the class the server sent.
// For a select that oc-kit's menu.js upgraded during that swap, this drops `oc-select-native`, and
// the native control shows next to its menu button. Put the class back once the swap has settled.
document.addEventListener("htmx:afterSettle", () => {
  for (const s of document.querySelectorAll("select[data-oc-upgraded]:not(.oc-select-native)")) {
    s.classList.add("oc-select-native");
  }
});
