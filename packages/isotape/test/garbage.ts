import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

setFlagsFromString("--expose-gc");
export const collect = runInNewContext("gc") as () => void;

/** How many of them are still there after some turns of the event loop, each with a collection. */
export async function left(refs: WeakRef<object>[]): Promise<number> {
  const count = () => refs.filter((ref) => ref.deref() !== undefined).length;
  let turns = 0;
  do {
    await new Promise((resolve) => setImmediate(resolve));
    collect();
  } while (count() > 0 && ++turns < 50);
  return count();
}
