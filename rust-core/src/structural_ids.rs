// Store-issued IDs have this structural shape. It is not authentication of
// ownership by itself; rendering and citation callers must also prove scope.
pub(crate) fn canonical_conversation_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 19
        && matches!(
            &bytes[..3],
            b"CG-" | b"CL-" | b"CX-" | b"CV-" | b"GM-" | b"OC-"
        )
        && bytes[3..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
}
