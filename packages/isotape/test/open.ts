import type { TestContext } from "node:test";
import { Isotape, type IsotapeOptions, type RunOptions, type RunResult } from "isotape";

/** An `Isotape` that ends with the test, and shorter ways to use it. */
export function open(t: TestContext, options?: IsotapeOptions) {
  const isotape = new Isotape(options);
  t.after(() => isotape.close({ cancelRuns: true }));
  const run = (tenant: string, over: Partial<RunOptions> = {}): Promise<RunResult> =>
    isotape.run({ tenant, code: "export default (x) => x", ...over });
  /** A run that takes `wallMs`. */
  const busy = (tenant: string, wallMs: number, over: Partial<RunOptions> = {}) =>
    run(tenant, { code: "for (;;);", limits: { wallMs, cpuMs: wallMs }, ...over });
  return { isotape, run, busy };
}
