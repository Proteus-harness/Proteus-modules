// Only the wire envelope; each native adapter owns parsing and validation.
export function decodedFunctionCall(id, name, args) {
    return { id, name, args, surface: "function", raw_arguments: null };
}
