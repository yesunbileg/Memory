//! Source display labels for canonical ASCII archive segment IDs.
//! The caller owns the cold-markdown receipt; no schema probe infers it here.

fn parse_segment_number(segment_id: &str) -> Option<&str> {
    let n = segment_id.strip_prefix("SEG-")?;
    (n.len() >= 3 && n.bytes().all(|b| b.is_ascii_digit())).then_some(n)
}

pub fn markdown_name(segment_id: &str, cold_markdown: bool) -> Option<String> {
    let number = parse_segment_number(segment_id)?;
    Some(if cold_markdown {
        format!("Архив {number} · 30+ хоног")
    } else {
        format!("Чатын багц {number}")
    })
}

pub fn docs_name(segment_id: &str, part: i64) -> Option<String> {
    let number = parse_segment_number(segment_id)?;
    // Python integer addition cannot wrap even at the signed wire boundary.
    Some(format!("Docs {number}.{}", i128::from(part) + 1))
}

#[cfg(test)]
mod tests {
    use super::{docs_name, markdown_name};

    #[test]
    fn labels_preserve_exact_canonical_digits() {
        assert_eq!(
            markdown_name("SEG-001", true).as_deref(),
            Some("Архив 001 · 30+ хоног")
        );
        assert_eq!(
            markdown_name("SEG-0123", false).as_deref(),
            Some("Чатын багц 0123")
        );
        assert_eq!(docs_name("SEG-0123", 0).as_deref(), Some("Docs 0123.1"));
        assert_eq!(
            docs_name("SEG-001", i64::MAX).as_deref(),
            Some("Docs 001.9223372036854775808")
        );
        assert!(docs_name("SEG-12", 0).is_none());
        assert!(markdown_name("SEG-001\n", false).is_none());
    }
}
