#[path = "../src/tracked_sdk_upload.rs"]
mod tracked_sdk_upload;
use std::{path::Path, time::Instant};
use tracked_sdk_upload::{Outcome, Upload, upload_tracked};

#[test]
fn invalid_preflight_never_spawns_sidecar() {
    assert_eq!(
        upload_tracked(
            Path::new("not-an-absolute-interpreter"),
            Upload {
                request_id: "",
                notebook_id: "",
                storage_path: None,
                title: "",
                snapshot: &[],
                sha256: "",
            },
            Instant::now(),
            |_| panic!("preflight never calls the native recorder"),
        ),
        Outcome::NotStarted,
    );
}

#[test]
#[ignore = "requires test-only pinned MockTransport subprocess fixture"]
fn resident_upload_keeps_the_same_native_session_and_gives_only_one_grant() {
    use sha2::{Digest, Sha256};
    use std::{env, fs, time::Duration};
    use tracked_sdk_upload::ResidentUpload;

    let (Some(python), Some(state)) = (
        env::var_os("AI_MEMORY_TEST_RESIDENT_PYTHON"),
        env::var_os("AI_MEMORY_TEST_RESIDENT_STATE"),
    ) else {
        panic!("requires the test-only pinned MockTransport subprocess fixture");
    };
    let python = Path::new(&python);
    let state = Path::new(&state);
    let deadline = || Instant::now() + Duration::from_secs(8);
    let open = || ResidentUpload::open(python, "notebook-1", None, deadline()).unwrap();
    let data = b"synthetic approved resident bytes\n";
    let hash = format!("{:x}", Sha256::digest(data));
    let title = format!("SEG-001-r1-{}.md", &hash[..16]);
    // Inventory bytes are equivalent but authority is not transferable.
    let first = open();
    let second = open();
    let (sources, wrong_witness) = first.inventory();
    assert!(sources.is_empty());
    for source in sources {
        let _ = (&source.title, source.ready, &source.drive_document_id);
    }
    assert_eq!(
        second.upload(wrong_witness, &title, data, &hash, deadline(), |_| panic!(
            "wrong session reached registration"
        )),
        Outcome::NotStarted
    );
    drop(first);

    let denied = open();
    let (_, witness) = denied.inventory();
    let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    assert_eq!(
        denied.upload(witness, &title, data, &hash, deadline(), |source| {
            assert_eq!(source, id);
            false
        }),
        Outcome::Unconfirmed {
            source_id: Some(id.into())
        }
    );
    // The fixture independently checks this marker on the first SDK upload
    // session request. A refusal, prior equivalent inventory or lost grant
    // must not cause a body or write this exact durable-owner stand-in.
    assert!(!state.join("grant").exists());
    fs::write(state.join("lose-registration"), "").unwrap();
    let dropped = open();
    let (_, witness) = dropped.inventory();
    assert_eq!(
        dropped.upload(witness, &title, data, &hash, deadline(), |_| {
            panic!("lost registration was incorrectly granted")
        }),
        Outcome::Unconfirmed { source_id: None }
    );
    fs::remove_file(state.join("lose-registration")).unwrap();
    let allowed = open();
    let (_, witness) = allowed.inventory();
    let mut continuation = allowed
        .upload_for_readiness(witness, &title, data, &hash, deadline(), |source| {
            assert_eq!(source, id);
            fs::write(state.join("grant"), source).unwrap();
            true
        })
        .unwrap_or_else(|error| panic!("body unconfirmed: {error:?}"));
    assert_eq!(continuation.source_id(), id);
    assert_eq!(continuation.notebook_id(), "notebook-1");
    assert_eq!(continuation.storage_path(), None);
    assert_eq!(continuation.acknowledged_sha256(), hash.as_str());
    assert!(continuation.cleanup_inventory(deadline()).is_none());
    let requests = fs::read_to_string(state.join("sdk-events")).unwrap();
    assert_eq!(
        requests.lines().collect::<Vec<_>>(),
        ["register", "register", "register", "start", "body"]
    );
    // Calling prove represents the independent native owner settling its
    // typed body receipt and admitting that exact readiness transition.
    let session_nonce = continuation.session_nonce().to_owned();
    assert_eq!(session_nonce.len(), 32);
    let proof = continuation.prove(deadline()).expect("indexed exact bytes");
    assert_eq!(proof.session_nonce, session_nonce);
    assert_eq!(
        (proof.source_id.as_str(), proof.indexed_sha256),
        (id, hash.clone())
    );
    assert!(continuation.prove(deadline()).is_none());
    let inventory = continuation
        .cleanup_inventory(deadline())
        .expect("fresh same-session list");
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].id, id);
    assert_eq!(inventory[0].title.as_deref(), Some(title.as_str()));
    assert!(inventory[0].ready && inventory[0].drive_document_id.is_none());
    assert!(continuation.cleanup_inventory(deadline()).is_none());
    assert!(continuation.close(deadline()));
    let requests = fs::read_to_string(state.join("sdk-events")).unwrap();
    assert_eq!(
        requests.lines().collect::<Vec<_>>(),
        [
            "register",
            "register",
            "register",
            "start",
            "body",
            "readiness",
            "readback",
            "cleanup"
        ]
    );
}

#[test]
#[ignore = "requires test-only pinned MockTransport subprocess fixture"]
fn resident_readiness_rejects_indexed_mismatch_without_retry() {
    use sha2::{Digest, Sha256};
    use std::{env, fs, time::Duration};
    use tracked_sdk_upload::ResidentUpload;
    let python = env::var_os("AI_MEMORY_TEST_RESIDENT_PYTHON").unwrap();
    let state = env::var_os("AI_MEMORY_TEST_RESIDENT_STATE").unwrap();
    let state = Path::new(&state);
    let data = b"synthetic approved resident bytes\n";
    let sha = format!("{:x}", Sha256::digest(data));
    let title = format!("SEG-001-r1-{}.md", &sha[..16]);
    let deadline = || Instant::now() + Duration::from_secs(8);
    let session = ResidentUpload::open(Path::new(&python), "notebook-1", None, deadline()).unwrap();
    let (_, witness) = session.inventory();
    let fault =
        env::var("AI_MEMORY_TEST_READBACK_FAULT").unwrap_or_else(|_| "wrong-content".to_owned());
    assert!(matches!(fault.as_str(), "wrong-content" | "wrong-source"));
    fs::write(state.join(fault), "").unwrap();
    let mut ready = session
        .upload_for_readiness(witness, &title, data, &sha, deadline(), |source| {
            fs::write(state.join("grant"), source).unwrap();
            true
        })
        .unwrap_or_else(|error| panic!("body unconfirmed: {error:?}"));
    assert!(ready.prove(deadline()).is_none());
    assert!(ready.prove(deadline()).is_none());
    assert!(ready.cleanup_inventory(deadline()).is_none());
    assert!(!ready.close(deadline()));
    let requests = fs::read_to_string(state.join("sdk-events")).unwrap();
    assert_eq!(
        requests.lines().collect::<Vec<_>>(),
        ["register", "start", "body", "readiness", "readback"]
    );
}
