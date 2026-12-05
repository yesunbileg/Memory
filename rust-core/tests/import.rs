use memory_rust_catalog::import::{ImportError, prepare_normalized, prepare_normalized_packet};
use serde_json::{Value, json};

// Generated from e6fbad1 normalize_conversation -> Store.ingest_outcome -> get_conversation.
// Originals are synthetic; controls exercise Python JSON's non-ASCII and escape representation.
const GOLDEN: &str = r####"
{
  "data": {
    "platform": "chatgpt",
    "account": "profile/ex\u00e4mple\u007f",
    "external_id": "thread/%#/\ud83d\ude00",
    "title": "\u041c\u044d\u043d\u0434 \u04af\u04af? \u2028 title",
    "project": "project\r\nN",
    "models": [
      "demo-\u03b1",
      "demo-\u03b3"
    ],
    "created_at": "2025-01-01T00:00:00.000Z",
    "updated_at": "2025-01-01T00:00:12.123Z",
    "source_url": "https://example.invalid/a?z=%23",
    "messages": [
      {
        "native_id": "user/\u0192",
        "sequence": 1,
        "role": "user",
        "kind": "text",
        "text": " \u0421\u0430\u0439\u043d \u0443\u0443 \ud83d\ude42\r\n\u0000\u001f \"quote\" \\ / backslash   second\tsegment\u2028",
        "timestamp": "2025-01-01T00:00:00.999Z",
        "model": "demo-\u03b1"
      },
      {
        "native_id": "bot/\u03b2:thinking_summary:0",
        "sequence": 2,
        "role": "assistant",
        "kind": "thinking_summary",
        "text": "\u0418\u043b \u0442\u043e\u0439\u043c",
        "timestamp": "2025-01-01T00:00:01.000Z",
        "model": "demo-\u03b3"
      },
      {
        "native_id": "bot/\u03b2",
        "sequence": 3,
        "role": "assistant",
        "kind": "text",
        "text": "\u044d\u0445 \u0445\u0430\u0440\u0438\u0443",
        "timestamp": "2025-01-01T00:00:01.000Z",
        "model": "demo-\u03b3"
      },
      {
        "native_id": "derived:9143073309b55071848907a56c326ad8:0",
        "sequence": 4,
        "role": "assistant",
        "kind": "progress",
        "text": "equal event",
        "timestamp": null
      },
      {
        "native_id": "derived:9143073309b55071848907a56c326ad8:1",
        "sequence": 5,
        "role": "assistant",
        "kind": "progress",
        "text": "equal event",
        "timestamp": null
      }
    ]
  },
  "id": "CG-D64B973C85C23F20",
  "rows": [
    [
      "2315cae442eab6a2623de59ead8badaabf69554d51a27ff82e7f334d9a6b65ad",
      "2254f405aa8372a8470e2641597d41f9ea98fe1a7edaf55fe1c30a381ae7c347"
    ],
    [
      "3258c0ecb2a2e716ebe5068f8b6dc68ad1b365c2aa7272e50d8b0722daac79ff",
      "5b077dba6a8406648d70b6254b536cf099e2455c4898e611c77cf71ec3ce1625"
    ],
    [
      "235c731bc9d8690f03df69f4feeb269b8955058fe7536a00f980d85f27e6b972",
      "70295d9aae582618b7cd97c1433fbd56439f0aec52c89fd512e78e5798327ab5"
    ],
    [
      "65cf991b94e629eb79efa442a90bb900d27d60c8df36be4d8ca26cda75551cde",
      "df709ded3c2fcb5ee5016881763cddc2bc3beb673f606315330942ace72a6553"
    ],
    [
      "c17a9d5273550cdf702f954500606e938f67891ea3808e180a2f7d9716c252b2",
      "83f0e7a0199864d3e9a8e4ee0506ade07bd71ef7b760520af4c41cad311491d3"
    ]
  ],
  "revision": 1
}
"####;

fn fixture() -> Value {
    serde_json::from_str(GOLDEN).unwrap()
}

#[test]
fn normalized_python_ids_hashes_and_exact_text_match() {
    let f = fixture();
    let prepared = prepare_normalized(&f["data"]).unwrap();
    assert_eq!(prepared.id, f["id"].as_str().unwrap());
    assert_eq!(prepared.messages.len(), 5);
    let expected = f["rows"].as_array().unwrap();
    for (i, (m, oracle)) in prepared.messages.iter().zip(expected).enumerate() {
        assert_eq!(m.id, oracle[0].as_str().unwrap());
        assert_eq!(m.content_hash, oracle[1].as_str().unwrap());
        assert_eq!(m.text, f["data"]["messages"][i]["text"].as_str().unwrap());
    }
    assert!(prepared.messages[0].text.contains("\r\n\0\u{001f}"));
    assert_ne!(
        prepared.messages[3].native_id,
        prepared.messages[4].native_id
    );
    assert_ne!(prepared.messages[3].id, prepared.messages[4].id);
    assert!(
        !prepared
            .messages
            .iter()
            .any(|m| m.text.contains("private excluded"))
    );
}

#[test]
fn conservative_replay_preserves_scope_order_and_version_inputs() {
    let f = fixture();
    let original = prepare_normalized(&f["data"]).unwrap();
    assert!(original.is_exact_replay_of(&prepare_normalized(&f["data"]).unwrap()));
    for (field, value) in [
        ("account", json!("other-account")),
        ("platform", json!("claude")),
        ("updated_at", json!("2025-01-01T00:00:12.124Z")),
        ("title", json!("changed title")),
    ] {
        let mut changed = f["data"].clone();
        changed[field] = value;
        let candidate = prepare_normalized(&changed).unwrap();
        assert!(!candidate.is_exact_replay_of(&original));
        if field == "account" || field == "platform" {
            assert_ne!(candidate.id, original.id);
            assert_ne!(candidate.messages[0].id, original.messages[0].id);
        }
    }
    let mut changed = f["data"].clone();
    changed["messages"].as_array_mut().unwrap().swap(0, 1);
    assert!(
        !prepare_normalized(&changed)
            .unwrap()
            .is_exact_replay_of(&original)
    );
    let mut changed = f["data"].clone();
    changed["messages"][0]["updated_at"] = json!("2025-01-01T00:00:12.124Z");
    assert!(
        !prepare_normalized(&changed)
            .unwrap()
            .is_exact_replay_of(&original)
    );
    let mut changed = f["data"].clone();
    changed["messages"][0]["text"] = json!("equal-time alternate");
    let alternate = prepare_normalized(&changed).unwrap();
    assert_eq!(alternate.messages[0].id, original.messages[0].id);
    assert_ne!(
        alternate.messages[0].content_hash,
        original.messages[0].content_hash
    );
    assert!(!alternate.is_exact_replay_of(&original));
}

#[test]
fn packet_validation_is_all_or_nothing_and_does_not_merge_records() {
    let f = fixture();
    let src = &f["data"];
    let mut invalid = src.clone();
    invalid["messages"][1]["native_id"] = src["messages"][0]["native_id"].clone();
    assert_eq!(
        prepare_normalized_packet(&[src.clone(), invalid]).err(),
        Some(ImportError::DuplicateNativeId)
    );
    let mut invalid = src.clone();
    invalid["messages"][1]["sequence"] = src["messages"][0]["sequence"].clone();
    assert_eq!(
        prepare_normalized(&invalid).err(),
        Some(ImportError::DuplicateSequence)
    );
    for invalid in [
        json!(0),
        json!(true),
        json!(1.0),
        json!(9223372036854775808_u64),
    ] {
        let mut changed = src.clone();
        changed["messages"][1]["sequence"] = invalid;
        assert_eq!(
            prepare_normalized(&changed).err(),
            Some(ImportError::InvalidMessage)
        );
    }
    let mut bad_role = src.clone();
    bad_role["messages"][0]["role"] = json!("system");
    assert_eq!(
        prepare_normalized(&bad_role).err(),
        Some(ImportError::InvalidMessage)
    );
    let mut bad_kind = src.clone();
    bad_kind["messages"][0]["kind"] = json!("analysis");
    assert_eq!(
        prepare_normalized(&bad_kind).err(),
        Some(ImportError::InvalidMessage)
    );
    let mut bad_metadata = src.clone();
    bad_metadata["models"] = json!(["approved", false]);
    assert_eq!(
        prepare_normalized(&bad_metadata).err(),
        Some(ImportError::InvalidConversation)
    );
    let packet = vec![src.clone(), src.clone()];
    let matches = prepare_normalized_packet(&packet).unwrap();
    assert_eq!(matches.len(), 2);
    assert!(matches[0].is_exact_replay_of(&matches[1]));
    assert_eq!(prepare_normalized_packet(&[]).unwrap().len(), 0);
    assert_eq!(
        prepare_normalized_packet(&vec![json!({}); 101]).err(),
        Some(ImportError::PacketTooLarge)
    );
}

#[test]
fn codex_or_alias_sensitive_input_requires_existing_python_owner() {
    let f = fixture();
    let mut alias = f["data"].clone();
    alias["messages"][0]["native_aliases"] = json!(["alternate-id"]);
    assert_eq!(
        prepare_normalized(&alias).err(),
        Some(ImportError::RequiresPythonReconciliation)
    );
    let mut codex = f["data"].clone();
    codex["platform"] = json!("codex");
    assert_eq!(
        prepare_normalized(&codex).err(),
        Some(ImportError::RequiresPythonReconciliation)
    );
}

#[test]
fn json_decoder_rejects_unpaired_surrogates_and_keeps_valid_scalars() {
    // Python save_packet rejects a normalized JSON payload that cannot encode
    // to UTF-8. serde_json applies the same rejection at the parsing boundary.
    for invalid in [r#""\ud800""#, r#""\udc00""#, r#""\ud800x""#] {
        assert!(serde_json::from_str::<Value>(invalid).is_err());
    }
    let paired = serde_json::from_str::<Value>(r#""\ud83d\ude00""#).unwrap();
    assert_eq!(paired, json!("😀"));
}
