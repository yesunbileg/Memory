//! Parse only the ASCII subset of R92's NotebookLM URL/ID grammar.
//! Inputs outside this subset belong to the incumbent parser.

pub fn valid_provider_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn parse_notebook_id(value: &str) -> Option<&str> {
    if valid_provider_id(value) {
        return Some(value);
    }
    if value.len() > 2048 || !value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return None;
    }
    let value = value.trim_start_matches(' ');
    let (scheme, authority_and_path) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority_and_path = authority_and_path.split(['?', '#']).next()?;
    let (authority, path) = authority_and_path.split_once('/')?;
    if !authority.eq_ignore_ascii_case("notebooklm.google.com") {
        return None;
    }
    let id = path.strip_prefix("notebook/")?;
    let id = id.strip_suffix('/').unwrap_or(id);
    valid_provider_id(id).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::parse_notebook_id;

    #[test]
    fn supports_exact_links_with_query_and_fragment() {
        for value in [
            "abc_123",
            "https://notebooklm.google.com/notebook/abc_123",
            "   HTTPS://NotebookLM.Google.COM/notebook/abc_123/?pli=1#tab",
        ] {
            assert_eq!(parse_notebook_id(value), Some("abc_123"));
        }
    }

    #[test]
    fn refuses_non_google_authority_and_unknown_paths() {
        for value in [
            "http://notebooklm.google.com/notebook/id",
            "https://notebooklm.google.com.evil.invalid/notebook/id",
            "https://notebooklm.google.com@evil.invalid/notebook/id",
            "https://notebooklm.google.com:443/notebook/id",
            "https://notebooklm.google.com/notebook/a//",
            "https://notebooklm.google.com/?next=/notebook/id",
            "https://notebooklm.google.com/notebook/%61",
            "https://notebooklm.google.com/notebook/id\n",
            "https://notebooklm.google.com/notebook/id#\u{200b}",
        ] {
            assert_eq!(parse_notebook_id(value), None, "{value}");
        }
    }
}
