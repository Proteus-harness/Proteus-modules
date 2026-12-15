// The model slot and compaction refer to the same OpenCode message roles.
// Developer is a request-side alias; a native system row restores as System.
export const canonicalRoles = Object.freeze({ user: "User", assistant: "Assistant", tool: "Tool", system: "System" });
export const nativeRoles = Object.freeze({
    ...Object.fromEntries(Object.entries(canonicalRoles).map(([native, canonical]) => [canonical, native])),
    Developer: "system",
});
