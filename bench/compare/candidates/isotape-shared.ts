import { open as isotape } from "./isotape.ts";

export const open = () => isotape({ placement: "shared-process" });
