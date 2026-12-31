// Copies manifest.json next to the compiled service worker, so `dist/` is
// the folder to load unpacked or package.
import { copyFileSync } from "node:fs";

copyFileSync(new URL("../manifest.json", import.meta.url), new URL("../dist/manifest.json", import.meta.url));
