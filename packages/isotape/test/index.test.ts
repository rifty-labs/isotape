import { test } from "node:test";

test("the package loads by its name", async () => {
  await import("isotape");
});
