import { readFileSync } from "node:fs";
const packageEntry = new URL(import.meta.resolve("@earendil-works/pi-coding-agent"));
const packageInfo = JSON.parse(readFileSync(new URL("../package.json", packageEntry), "utf8"));
if (packageInfo.version !== "1.5.2") throw new Error(`Pi runtime requires 1.5.2, found ${packageInfo.version}`);
export const importPi = relative => import(new URL(relative, packageEntry));
