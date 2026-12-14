import { test } from "node:test";
import assert from "node:assert/strict";
import { keepOpen, uploadPercent, uploadText } from "../../assets/owner.js";

test("the upload percent never goes back and stops at 100", () => {
  assert.equal(uploadPercent(50, 200, 0), 25);
  assert.equal(uploadPercent(10, 200, 25), 25, "the response's download starts again at 0");
  assert.equal(uploadPercent(300, 200, 25), 100);
  assert.equal(uploadPercent(5, 0, 40), 40, "no total: unchanged");
});

test("the upload text counts the files and says when the server checks them", () => {
  assert.equal(uploadText(1, 0), "Uploading 1 file…");
  assert.equal(uploadText(3, 99), "Uploading 3 files…");
  assert.equal(uploadText(3, 100), "Sent 3 files; checking them…");
});

// A stand-in for an element: closest() answers for itself and its ancestors.
const el = (attrs, parent = null) => ({
  attrs,
  closest(sel) {
    const name = sel.slice(1, -1);
    for (let e = this; e; e = e.parent) if (name in e.attrs) return e;
    return null;
  },
  parent,
});

test("a picker request keeps its dialog open, also when htmx fires afterRequest again on the dialog", () => {
  const dialog = el({});
  const open = el({ "data-lb-keep-open": "" }, el({}, dialog));
  // The first event: the button that sent the request.
  assert.equal(keepOpen({ successful: true, elt: open, requestConfig: { elt: open } }), true);
  // The swap removed the button, so htmx fires the event again on the dialog and sets elt to it.
  assert.equal(keepOpen({ successful: true, elt: dialog, requestConfig: { elt: open } }), true);
});

test("other requests from a dialog, and failed picker requests, close as before", () => {
  const dialog = el({});
  const submit = el({}, dialog);
  assert.equal(keepOpen({ successful: true, elt: submit, requestConfig: { elt: submit } }), false);
  const open = el({ "data-lb-keep-open": "" }, dialog);
  assert.equal(keepOpen({ successful: false, elt: open, requestConfig: { elt: open } }), false);
  assert.equal(keepOpen({ successful: true, elt: submit }), false, "no requestConfig: elt decides");
});
