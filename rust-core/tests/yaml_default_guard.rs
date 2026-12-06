use memory_rust_catalog::detector::{MAX_INPUT_BYTES, ScanError, has_unmasked_yaml_default};
use serde_json::Value;

#[test]
fn scoped_guard_matches_the_current_python_publication_validation() {
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/yaml_default_python_oracle.json")).unwrap();
    for case in oracle["cases"].as_array().unwrap() {
        assert_eq!(
            has_unmasked_yaml_default(case[1].as_str().unwrap()),
            Ok(case[2].as_bool().unwrap()),
            "{}",
            case[0]
        );
    }
}

#[test]
fn oversized_documents_are_not_clean_results() {
    assert_eq!(
        has_unmasked_yaml_default(&" ".repeat(MAX_INPUT_BYTES + 1)),
        Err(ScanError::InputTooLarge)
    );
}

#[test]
fn crossed_synthetic_yaml_shapes_match_the_production_oracle() {
    use sha2::{Digest, Sha256};

    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/yaml_default_python_oracle.json")).unwrap();
    let matrix = &oracle["matrix"];
    let mut outcomes = Vec::new();
    for key in matrix["keys"].as_array().unwrap() {
        let key = key.as_str().unwrap();
        for indent in matrix["indents"].as_array().unwrap() {
            let parent = indent[0].as_str().unwrap();
            let child = indent[1].as_str().unwrap();
            for clause in matrix["clauses"].as_array().unwrap() {
                let clause = clause.as_str().unwrap();
                for ending in matrix["line_endings"].as_array().unwrap() {
                    let ending = ending.as_str().unwrap();
                    let text = format!("{parent}{key}{ending}{child}{clause}");
                    outcomes.push(u8::from(has_unmasked_yaml_default(&text).unwrap()));
                }
            }
        }
    }
    assert_eq!(outcomes.len() as u64, matrix["cases"].as_u64().unwrap());
    assert_eq!(
        outcomes.iter().map(|&value| u64::from(value)).sum::<u64>(),
        matrix["holds"].as_u64().unwrap(),
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(outcomes)),
        matrix["outcomes_sha256"].as_str().unwrap(),
    );
}

#[test]
fn credential_mapping_defaults_are_held_but_siblings_still_pass() {
    for key in [
        r#""api_key""#,
        "'admin.password'",
        "service_api_key ",
        "admin.password  ",
    ] {
        let unsafe_value = format!("{key}:\n  default: 'fictional phrase only'\n");
        assert_eq!(has_unmasked_yaml_default(&unsafe_value), Ok(true), "{key}");
        let safe_sibling = format!("{key}:\n  default: '******'\npublic:\n  default: 'title'\n");
        assert_eq!(has_unmasked_yaml_default(&safe_sibling), Ok(false), "{key}");
    }
}

#[test]
fn complete_snapshot_at_cutoff_keeps_yaml_tail_semantics() {
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/yaml_default_python_oracle.json")).unwrap();
    let cutoff = &oracle["cutoff"];
    assert_eq!(
        cutoff["size_bytes"].as_u64().unwrap(),
        MAX_INPUT_BYTES as u64
    );
    let row = cutoff["row"].as_str().unwrap();
    for case in cutoff["cases"].as_array().unwrap() {
        let tail = case["tail"].as_str().unwrap();
        for (offset, outcome) in case["holds"].as_array().unwrap().iter().enumerate() {
            let size = MAX_INPUT_BYTES + offset;
            let padding = size - tail.len();
            let mut text = row.repeat(padding / row.len());
            text.push_str(&" ".repeat(padding % row.len()));
            text.push_str(tail);
            assert_eq!(text.len(), size);
            let python_hold = outcome.as_bool().unwrap();
            let expected = if offset == 0 {
                Ok(python_hold)
            } else {
                Err(ScanError::InputTooLarge)
            };
            assert_eq!(has_unmasked_yaml_default(&text), expected, "{size} bytes");
        }
    }
}
