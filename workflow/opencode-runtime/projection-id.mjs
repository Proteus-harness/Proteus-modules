import { createHash } from "node:crypto";

// Keep the two established UUID layouts: context keeps six bits of byte 8,
// synthetic instructions keep four. The source key belongs to the caller.
function projectionId(key, mask) {
    const bytes = createHash("sha256").update(key).digest();
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & mask) | 0x80;
    const hex = bytes.toString("hex", 0, 16);
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export const contextId = key => projectionId(key, 0x3f);
export const instructionId = key => projectionId(key, 0x0f);
