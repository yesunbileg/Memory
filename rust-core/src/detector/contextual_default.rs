//! Scoped Terraform and YAML default/example literals, verified by the legacy oracle.
use std::ops::Range;

use super::legacy_password::{horizontal, regex_prefix};
use super::{MAX_CANDIDATES, ScanError, python_whitespace, yaml_guard};

fn terraform_header(line: &str) -> bool {
    let Some(rest) = regex_prefix(line.trim_start_matches(horizontal), b"variable")
        .and_then(|tail| tail.strip_prefix(horizontal))
        .map(|tail| tail.trim_start_matches(horizontal))
    else {
        return false;
    };
    let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return false;
    };
    let Some((name, tail)) = rest[1..].split_once(quote) else {
        return false;
    };
    tail.trim_matches(horizontal) == "{" && credential_name(name)
}

fn credential_name(name: &str) -> bool {
    if !name
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
    {
        return false;
    }
    ["password", "secret", "apikey", "api_key", "api-key"]
        .iter()
        .any(|suffix| name[name.len().saturating_sub(suffix.len())..].eq_ignore_ascii_case(suffix))
}

fn yaml_header(line: &str) -> Option<&str> {
    // The v3 YAML alternative's header ends with literal LF, not CRLF.
    let trimmed = line.strip_suffix('\n')?.trim_end_matches(horizontal);
    let name = trimmed.trim_start_matches(horizontal);
    credential_name(name.strip_suffix(':')?).then(|| &trimmed[..trimmed.len() - name.len()])
}

fn raw_literal(line: &str, allow_bare: bool) -> Option<Range<usize>> {
    let body = line.trim_start_matches(horizontal);
    let key = regex_prefix(body, b"default").or_else(|| regex_prefix(body, b"example"))?;
    let value = key
        .trim_start_matches(horizontal)
        .strip_prefix(['=', ':'])?
        .trim_start_matches(horizontal);
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
    let (payload, rest, quote_width) = if let Some(quote) = quote {
        let (payload, rest) = value[1..].split_once(quote)?;
        (payload, rest, 1)
    } else if allow_bare {
        let end = value.find(python_whitespace).unwrap_or(value.len());
        let (payload, rest) = value.split_at(end);
        (payload, rest, 0)
    } else {
        return None;
    };
    if !matches!(rest.trim_matches(horizontal), "" | ";")
        || payload
            .chars()
            .any(|c| python_whitespace(c) || matches!(c, '\\' | ',' | ';' | '\'' | '"' | '{' | '}'))
        || (quote_width == 0 && payload.contains('#'))
        || payload.is_empty()
    {
        return None;
    }
    let offset = line.len() - value.len() + quote_width;
    Some(offset..offset + payload.len())
}

fn definite(value: &str) -> bool {
    !matches!(value.chars().count(), 4 | 8) && yaml_guard::value_requires_mask(value)
}

fn record(out: &mut Vec<Range<usize>>, span: Range<usize>) -> Result<(), ScanError> {
    if out.len() >= MAX_CANDIDATES {
        return Err(ScanError::TooManyCandidates);
    }
    out.push(span);
    Ok(())
}

pub(super) fn append(text: &str, out: &mut Vec<Range<usize>>) -> Result<(), ScanError> {
    let terraform = text.contains('{') && text.contains('}');
    let yaml = text.contains(':');
    if !terraform && !yaml {
        return Ok(());
    }
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0;
    while let Some(raw) = lines.next() {
        let header = raw.trim_end_matches(['\r', '\n']);
        offset += raw.len();
        if yaml {
            if let Some(indent) = yaml_header(raw) {
                let mut inner_offset = offset;
                for next in lines.clone().take(12) {
                    let Some(body) = next.strip_prefix(indent) else {
                        break;
                    };
                    // Python's literal indentation backreference, with at
                    // least one further space or tab in the child line.
                    if !body.starts_with(horizontal) || next.len() > 1024 {
                        break;
                    }
                    let line = next.strip_suffix('\n').unwrap_or(next);
                    let value_line = line.strip_suffix('\r').unwrap_or(line);
                    if let Some(span) = raw_literal(value_line, true) {
                        if definite(&value_line[span.clone()]) {
                            record(out, inner_offset + span.start..inner_offset + span.end)?;
                        }
                        break;
                    }
                    // A CR in a metadata line prevents v3 from passing it.
                    if !next.ends_with('\n') || line.contains('\r') {
                        break;
                    }
                    inner_offset += next.len();
                }
            }
        }
        if !terraform || !terraform_header(header) {
            continue;
        }
        let mut inner_offset = offset;
        let mut selected = None;
        for raw in lines.clone().take(12) {
            let line = raw.trim_end_matches(['\r', '\n']);
            if line.trim_matches(horizontal) == "}" {
                if let Some(span) = selected {
                    record(out, span)?;
                }
                break;
            }
            if line.len() > 1024 || line.contains(['{', '}']) {
                break;
            }
            if selected.is_none() {
                selected = raw_literal(line, false)
                    .filter(|span| definite(&line[span.clone()]))
                    .map(|span| inner_offset + span.start..inner_offset + span.end);
            }
            inner_offset += raw.len();
        }
    }
    Ok(())
}
