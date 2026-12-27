//! Link only the wire adapters a registry package can use. This is not an
//! allowlist: serde, the SDK and contract authority still check every binding
//! and method. A false positive here can only keep extra code in the binary.

pub(super) const ALL: u8 = u8::MAX;
pub(super) const HOOK: u8 = 1 << 0;
pub(super) const MODEL: u8 = 1 << 1;
pub(super) const TOOL: u8 = 1 << 2;
pub(super) const POLICY: u8 = 1 << 3;
pub(super) const CONTEXT: u8 = 1 << 4;
pub(super) const CONTEXT_PROVIDER: u8 = 1 << 5;
pub(super) const WORKFLOW: u8 = 1 << 6;

pub(super) const fn bit(name: &[u8]) -> u8 {
    match name {
        b"hook" => HOOK,
        b"model" => MODEL,
        b"tool" => TOOL,
        b"policy" => POLICY,
        b"context" => CONTEXT,
        b"context_provider" => CONTEXT_PROVIDER,
        b"workflow" => WORKFLOW,
        _ => 0,
    }
}

/// Every unescaped key occurs verbatim between quotes. Check all such
/// spans, even values, rather than parsing JSON twice. A backslash can
/// hide a key behind an escape, so keep every adapter in that case.
pub const fn package_slots(exports: &str) -> u8 {
    let mut bytes = exports.as_bytes();
    let mut len = 0;
    let mut slots = 0;
    while len < bytes.len() {
        match bytes[len] {
            b'\\' => return ALL,
            b'"' => {
                let (span, rest) = bytes.split_at(len);
                slots |= bit(span);
                bytes = rest.split_at(1).1;
                len = 0;
            }
            _ => len += 1,
        }
    }
    slots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_specialization_keeps_all_declared_adapters() {
        const CONTEXT_ONLY: u8 = package_slots(r#"{"context":["simple"]}"#);
        assert_eq!(CONTEXT_ONLY, CONTEXT);
        assert_eq!(package_slots(r#"{ "model" : ["*"] }"#), MODEL);
        assert_eq!(
            package_slots(r#"{"policy":["ask"],"tool":["act"]}"#),
            POLICY | TOOL
        );
        assert_eq!(
            package_slots(r#"{"tool":["search"],"context_provider":["search"]}"#),
            TOOL | CONTEXT_PROVIDER
        );
        assert_eq!(
            package_slots(r#"{"hook":["h"],"workflow":["w"]}"#),
            HOOK | WORKFLOW
        );
    }

    #[test]
    fn ambiguous_input_can_only_keep_extra_adapters() {
        assert_eq!(package_slots(r#"{"\u0074ool":["act"]}"#), ALL);
        assert_eq!(package_slots(r#"{"context":["tool"]}"#), CONTEXT | TOOL);
    }
}
