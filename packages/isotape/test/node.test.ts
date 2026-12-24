import assert from "node:assert/strict";
import { test } from "node:test";
import { checkNode } from "../src/node.ts";

test("a Node that is new enough", () => {
  checkNode();
  for (const version of ["24.14.1", "24.14.10", "24.15.0", "24.100.0", "25.8.2", "25.8.10", "25.10.0", "26.0.0", "100.0.0", "26.0.0-nightly20261224"]) {
    checkNode(version);
  }
});

test("a Node that is too old: an error that names it and the ones that work", () => {
  for (const version of ["24.14.0", "24.9.9", "24.0.0", "25.8.1", "25.0.0", "23.11.1", "22.22.2", "20.20.2", "4.0.0", "24.14.0-nightly20260301"]) {
    assert.throws(() => checkNode(version), (error: { code: string; message: string }) => {
      assert.equal(error.code, "ISOTAPE_UNSUPPORTED_NODE");
      assert.ok(error.message.startsWith(`This is Node ${version}. isotape needs Node 24 from 24.14.1 on, or 25.8.2 or newer`), error.message);
      return true;
    });
  }
});
