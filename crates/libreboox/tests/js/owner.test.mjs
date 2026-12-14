import { test } from "node:test";
import assert from "node:assert/strict";
import { uploadPercent, uploadText } from "../../assets/owner.js";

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
