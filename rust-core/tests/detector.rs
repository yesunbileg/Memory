use memory_rust_catalog::detector::{Category, MAX_INPUT_BYTES, ScanError, scan_explicit};

fn check(text: &str, category: Category, expected: Vec<(usize, usize)>) {
    let report = scan_explicit(text).unwrap();
    let got: Vec<_> = report
        .candidates()
        .iter()
        .filter(|span| span.category() == category)
        .map(|span| {
            let span = span.byte_range();
            assert!(text.is_char_boundary(span.start) && text.is_char_boundary(span.end));
            (span.start, span.end)
        })
        .collect();
    assert_eq!(got, expected);
    assert!(report.requires_python_verification());
}

#[test]
fn provider_patterns_match_python_lengths_boundaries_and_case() {
    let matches = [
        "sk_live_AAAAAAAAAA",
        "sk_test_zzzzzzzzzz",
        "sk-AAAAAAAAAAAAAAAAAAAA",
        "rk_live_AAAAAAAAAA",
        "rk_test_zzzzzzzzzz",
        "whsec_AAAAAAAAAA",
        "xoxp-AAAAA-AAAA",
        "xoxr-aaaaaaaaaa",
        "AIzaAAAAAAAAAA",
        "ya29.AAAAAAAAAA",
        "SG.AAAAAAAAAAAA.AAAAAAAAAAAAAAAA",
        "hvs.AAAAAAAAAAAAAAAAAAAA",
        "12345678:AAAAAAAAAAAAAAAAAAAAAAAAAA",
        "123456789012:AAAAAAAAAAAAAAAAAAAAAAAAAA",
        "github_pat_AAAAAAAAAA",
        "glpat-AAAAAAAAAA",
        "npm_AAAAAAAAAA",
        "ghp_AAAAAAAAAAAAAAAAAAAA",
        "ghu_AAAAAAAAAAAAAAAAAAAA",
        "AKIAAAAAAAAAAAAAAAAA",
    ];
    let misses = [
        "xsk_live_AAAAAAAAAA",
        "sk_live_AAAAAAAAAA_",
        "SK_live_AAAAAAAAAA",
        "sk_live_AAAAAAAAA",
        "xoxz-aaaaaaaaaa",
        "AIzaAAAAAAAAA",
        "SG.AAAAAAAAAAA.AAAAAAAAAAAAAAAA",
        "1234567:AAAAAAAAAAAAAAAAAAAAAAAAAA",
        "1234567890123:AAAAAAAAAAAAAAAAAAAAAAAAAA",
        "AKIAAAAAAAAAAAAAAAAAA",
        "AKIAaaaaaaaaaaaaaaaa",
        "AKIAAAAAAAAAAAAAAAAa",
    ];
    let mut text = String::from("Mongolian үсэг\r\n");
    let mut expected = Vec::new();
    for token in matches {
        text.push_str("😀[");
        let start = text.len();
        text.push_str(token);
        expected.push((start, text.len()));
        text.push_str("]Ж\r\n");
    }
    for token in misses {
        text.push_str(token);
        text.push('\n');
    }
    check(&text, Category::ProviderToken, expected);
    // Unlike Python's Unicode \b, the token regex uses an ASCII negative lookaround.
    let surrounded = "Жsk_live_AAAAAAAAAAЖ";
    check(
        surrounded,
        Category::ProviderToken,
        vec![(2, surrounded.len() - 2)],
    );
}

#[test]
fn webhook_spans_cover_only_the_complete_python_match() {
    let fixtures = [
        "https://hooks.slack.com/services/TEST/EXAMPLE/ZZ-0_",
        "https://discord.com/api/webhooks/42/demo-value",
        "https://discordapp.com/api/webhooks/8/_fixture_",
    ];
    let mut text = String::from("HTTPS://discord.com/api/webhooks/42/NOT-A-MATCH ¶ ");
    let mut expected = Vec::new();
    for value in fixtures {
        let start = text.len();
        text.push_str(value);
        expected.push((start, text.len()));
        text.push_str("?other=ignored\r\n");
    }
    text.push_str("https://discord.com/api/webhooks/not_numeric/fixture");
    check(&text, Category::Webhook, expected);
}

#[test]
fn webhook_prefix_consumed_by_previous_match_does_not_overlap() {
    let consumed = "https://hooks.slack.com/services/AA/BB/fixturehttps";
    let text = format!("{consumed}://discord.com/api/webhooks/2/fixture");
    check(&text, Category::Webhook, vec![(0, consumed.len())]);
}

#[test]
fn pem_spans_match_python_payload_and_unterminated_fallback() {
    let before = "Ж\r\n-----BEGIN ED25519 TEST PRIVATE KEY BLOCK-----";
    let payload = "\r\nnot-a-real-key🙂\n";
    let after = "-----END ED25519 TEST PRIVATE KEY BLOCK-----\n";
    let broken = "-----BEGIN RSA PRIVATE KEY-----\r\nнема";
    let text = format!("{before}{payload}{after}{broken}");
    let start = before.len();
    check(
        &text,
        Category::PrivateKeyPayload,
        vec![
            (start, start + payload.len()),
            (text.len() - broken.len(), text.len()),
        ],
    );

    let empty = "-----BEGIN PRIVATE KEY----------END PRIVATE KEY-----";
    check(empty, Category::PrivateKeyPayload, vec![]);
}

#[test]
fn pem_shared_delimiter_does_not_create_overlapping_begin_matches() {
    let begin = "-----BEGIN PRIVATE KEY-----";
    let payload = "BEGIN RSA PRIVATE KEY-----
fixture
";
    let close = "-----END PRIVATE KEY-----";
    let text = format!("{begin}{payload}{close}");
    check(
        &text,
        Category::PrivateKeyPayload,
        vec![(begin.len(), begin.len() + payload.len())],
    );
}

#[test]
fn empty_or_unsupported_detection_is_never_clearance_and_bounds_are_closed() {
    let text = "user_password=\"synthetic-only\"";
    let report = scan_explicit(text).unwrap();
    assert!(report.candidates().is_empty());
    assert!(report.requires_python_verification());
    assert_eq!(
        scan_explicit(&"A".repeat(MAX_INPUT_BYTES + 1)).unwrap_err(),
        ScanError::InputTooLarge
    );
    let text = "sk_live_AAAAAAAAAA\n".repeat(25_000);
    assert_eq!(
        scan_explicit(&text).unwrap_err(),
        ScanError::TooManyCandidates
    );
    // Calling the advisory scanner has not changed the source string.
    assert_eq!(text.len(), 25_000 * 19);
}

#[test]
fn credential_query_spans_match_only_values_and_preserve_utf8_boundaries() {
    let mut text = String::from("Markdown demo: ");
    let mut expected = Vec::new();
    for (prefix, value, stop) in [
        ("?ToKeN=", "утга🙂", "\u{2003}"),
        ("&ACCESS_TOKEN=", "fixture=demo?auth_token=nested", "&"),
        ("&auth_token=", "example_1", "<"),
        ("?APİ_KEY=", "example_2", "\u{001c}"),
        ("?ſıG=", "example_3", "\x60"),
        ("?sig=", "example_4", "\r\n"),
        ("?sig=", "example;fragment/#", "'"),
    ] {
        text.push_str(prefix);
        let start = text.len();
        text.push_str(value);
        expected.push(start..text.len());
        text.push_str(stop);
    }
    text.push_str(" ?token= &signature=benign &auth_tokenized=benign ?token=<>");
    check(
        &text,
        Category::CredentialQuery,
        expected
            .into_iter()
            .map(|span| (span.start, span.end))
            .collect(),
    );
}

#[test]
fn database_flag_spans_match_python_prompt_options_and_unicode() {
    let mut text = String::from("documentation\r\n");
    let mut expected = Vec::new();
    for (prefix, value, suffix) in [
        ("  $ mysqldump -u demo -p", "fixture🙂", "\r\n"),
        (
            "\tmariadb\t--host=fixture\t-p",
            "утга",
            "\u{0085}shell-text\n",
        ),
        ("mysql  -p", "fallback-value", "& after\n"),
        ("mysql -p$ENV -p", "later-value", "\u{001d}more\n"),
        ("mysql -u demo -p", "body'quotes", "; ignore -pfake\n"),
    ] {
        text.push_str(prefix);
        let start = text.len();
        text.push_str(value);
        expected.push(start..text.len());
        text.push_str(suffix);
    }
    text.push_str(concat!(
        "mysql -pfixture\n",
        "MYSQL --user=test -pfixture\n",
        "text mysql --user=test -pfixture\n",
        "mysql --user=test | -pfixture\n",
        "mysql --user=test -p'fixture'\n",
        "mysql --user=test -p\n",
        "mysql --user=test -p\u{00a0}fixture\n",
    ));
    check(
        &text,
        Category::DatabasePasswordFlag,
        expected
            .into_iter()
            .map(|span| (span.start, span.end))
            .collect(),
    );
}

#[test]
fn google_cookie_matches_python_value_ranges_and_word_boundary() {
    let text = concat!(
        "αSID=skip _HSID=skip ١SAPISID=skip ",
        "🙂SID=alpha; HSID=beta,gamma SAPISID=δ\u{001c}more\r\n",
        "__Secure-1PSID=first __Secure-3PSID=\"quoted\" ",
        "__Secure-2PSID=skip sid=skip SID=\u{00a0}skip ",
        "e\u{0301}SID=combining SAPISID=outer=SID=inner"
    );
    let expected = [
        "alpha",
        "beta",
        "δ",
        "first",
        "combining",
        "outer=SID=inner",
    ]
    .iter()
    .map(|value| {
        let start = text.find(value).unwrap();
        (start, start + value.len())
    })
    .collect();
    check(text, Category::GoogleCookie, expected);
}

#[test]
fn jwt_matches_python_minimums_greedy_segments_and_word_boundary() {
    let valid = "eyJAAAAAAAAAAAA.BBBBBBBBBBBB.CCCCCCCCCCCC";
    let long = format!("{valid}_tail");
    let text = format!(
        "α{valid} _{valid} ١{valid} eyJAAAAAAAAAAA.BBBBBBBBBBBB.CCCCCCCCCCCC \
         eyJAAAAAAAAAAAA.BBBBBBBBBBB.CCCCCCCCCCCC eyJAAAAAAAAAAAA.BBBBBBBBBBBB.CCCCCCCCCCC \
         🙂{long}.fourth e\u{0301}{valid}! eyjAAAAAAAAAAAA.BBBBBBBBBBBB.CCCCCCCCCCCC"
    );
    let start1 = text.find(&long).unwrap();
    let start2 = text.rfind(valid).unwrap();
    check(
        &text,
        Category::Jwt,
        vec![
            (start1, start1 + long.len()),
            (start2, start2 + valid.len()),
        ],
    );
}

#[test]
fn malformed_jwt_prefixes_do_not_hide_the_next_run() {
    let malformed = "-eyJAAAAAAAAAAAA".repeat(4_096);
    let valid = "eyJAAAAAAAAAAAA.BBBBBBBBBBBB.CCCCCCCCCCCC";
    let token_in_later_run = " eyJA.suffix-";
    let text = format!("{malformed}{token_in_later_run}{valid}");
    check(
        &text,
        Category::Jwt,
        vec![(malformed.len() + token_in_later_run.len(), text.len())],
    );
}

#[test]
fn python312_word_boundary_matches_combining_marks_and_numeric_letters() {
    let jwt = "eyJAAAAAAAAAAAA.BBBBBBBBBBBB.CCCCCCCCCCCC";
    let mut text = String::new();
    let mut cookies = Vec::new();
    let mut jwts = Vec::new();
    for (ch, boundary) in [
        ('\u{093f}', true), // Indic vowel sign, Alphabetic but not Python alnum.
        ('\u{05b0}', true), // Hebrew point.
        ('\u{001c}', true),
        ('\u{0301}', true),
        ('\u{200c}', true),
        ('\u{1c89}', true), // Not assigned in Unicode 15.
        ('\u{2167}', false),
        ('\u{00b2}', false),
        ('\u{10400}', false),
        ('_', false),
    ] {
        text.push(ch);
        text.push_str("SID=");
        let from = text.len();
        text.push_str("fixture");
        if boundary {
            cookies.push((from, text.len()));
        }
        text.push(' ');
        text.push(ch);
        let from = text.len();
        text.push_str(jwt);
        if boundary {
            jwts.push((from, text.len()));
        }
        text.push('\n');
    }
    check(&text, Category::GoogleCookie, cookies);
    check(&text, Category::Jwt, jwts);
}

#[test]
fn url_password_raw_value_spans_match_cpython_policy() {
    let fixtures: Vec<(String, Vec<(usize, usize)>)> =
        serde_json::from_str(include_str!("fixtures/url_password_python_oracle.json")).unwrap();
    for (text, expected) in fixtures {
        check(&text, Category::UrlPassword, expected);
    }
}

#[test]
fn sql_password_matches_active_cpython_regex_utf8_spans() {
    let cases: Vec<(String, Vec<(usize, usize)>)> =
        serde_json::from_str(include_str!("fixtures/sql_password_python_oracle.json")).unwrap();
    for (text, expected) in cases {
        check(&text, Category::SqlPassword, expected);
    }
}

#[test]
fn sql_password_shares_the_global_advisory_candidate_budget() {
    let line = "-- temporary password fixture\n";
    let allowed = line.repeat(10_000);
    let found = scan_explicit(&allowed).unwrap();
    assert_eq!(found.candidates().len(), 10_000);
    assert!(found.requires_python_verification());
    assert_eq!(
        scan_explicit(&(allowed + line)).unwrap_err(),
        ScanError::TooManyCandidates
    );
}

#[test]
fn standalone_simple_password_assignments_have_python_byte_spans() {
    // Outputs sampled from the production Python mask_for_upload, not inferred
    // from the native scanner. All values are invented for this test.
    for (input, expected) in [
        (
            "\tPaSsWoRd = dummy-value_123 \t\r\n",
            "\tPaSsWoRd = *************** \t\r\n",
        ),
        ("passwd = short-demo", "passwd = **********"),
        ("passphrase = DEMO_ONLY", "passphrase = *********"),
        (
            r#"password = "fixture-only""#,
            r#"password = "************""#,
        ),
        ("password = false", "password = false"),
        (
            "password = your_password_here",
            "password = your_password_here",
        ),
        ("password = ******", "password = ******"),
        ("password = get_password()", "password = get_password()"),
    ] {
        let report = scan_explicit(input).unwrap();
        let mut masked = input.as_bytes().to_vec();
        for span in report.candidates() {
            masked[span.byte_range()].fill(b'*');
        }
        assert_eq!(std::str::from_utf8(&masked).unwrap(), expected);
        assert!(report.requires_python_verification());
    }
}

#[test]
fn native_literal_password_scope_does_not_certify_expressions_or_unknown_values() {
    for text in [
        r#"password = "fixture-only" + source"#,
        "password = ('synthetic')",
        "password = f'synthetic'",
        "prefix
password = synthetic",
        "password = synthetic # note",
        "password = туршилт",
    ] {
        check(text, Category::LiteralPasswordAssignment, vec![]);
    }
}
