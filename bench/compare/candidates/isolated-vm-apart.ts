import { apart } from "../apart.ts";

/** The README: "It's a good idea to keep instances of `isolated-vm` in a different nodejs process". One for all tenants. */
export const open = () => apart("isolated-vm", ["--no-node-snapshot"]);
