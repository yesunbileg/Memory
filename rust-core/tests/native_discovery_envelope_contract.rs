use memory_rust_catalog::native_discovery_envelope::{
    DiscoveryError, MAX_DISCOVERY_BODY, admit_discovery, write_discovery_response,
};
use std::io::{self, Cursor, Read};

const ALLOWED: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";

fn frame(body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    write_discovery_response(&mut frame, body).unwrap();
    frame
}

fn admit(body: &[u8]) -> Result<(), DiscoveryError> {
    admit_discovery(ALLOWED, ALLOWED, &mut Cursor::new(frame(body)))
}

struct NeverRead;

impl Read for NeverRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("unauthorized origin must not read bytes");
    }
}

#[test]
fn origin_is_exact_and_checked_before_input() {
    for origin in [ALLOWED.trim_end_matches('/'), "", "https://example.test/"] {
        assert_eq!(
            admit_discovery(ALLOWED, origin, &mut NeverRead),
            Err(DiscoveryError::Unauthorized),
        );
    }
}

#[test]
fn payload_is_one_discovery_shape_with_json_semantics() {
    assert_eq!(admit(br#"{"op":"discover"}"#), Ok(()));
    assert_eq!(admit(b" { \"\\u006fp\" : \"discov\\u0065r\" }\n"), Ok(()));
    // Python's decoder and serde_json keep the last duplicate key.
    assert_eq!(admit(br#"{"op":42,"op":"discover"}"#), Ok(()));
    for invalid in [
        b"".as_slice(),
        b"{}",
        b"null",
        b"[]",
        br#"{"op":"check"}"#,
        br#"{"op":"discover","x":0}"#,
        br#"{"op":"discover","op":false}"#,
        br#"{"op":"discover"}{"op":"discover"}"#,
        b"{",
        b"{\"op\":\"\xff\"}",
    ] {
        assert_eq!(
            admit(invalid),
            Err(DiscoveryError::InvalidPayload),
            "{invalid:?}"
        );
    }
}

#[test]
fn native_length_is_bounded_and_trailing_frames_are_not_read() {
    let packet = frame(br#"{"op":"discover"}"#);
    let mut data = packet.clone();
    data.extend_from_slice(&packet);
    let mut cursor = Cursor::new(data);
    assert_eq!(admit_discovery(ALLOWED, ALLOWED, &mut cursor), Ok(()));
    assert_eq!(cursor.position(), packet.len() as u64);
    for cut in [0, 3, 4, packet.len() - 1] {
        assert_eq!(
            admit_discovery(ALLOWED, ALLOWED, &mut &packet[..cut]),
            Err(DiscoveryError::InvalidPayload)
        );
    }
    assert_eq!(
        admit_discovery(
            ALLOWED,
            ALLOWED,
            &mut &(MAX_DISCOVERY_BODY + 1).to_ne_bytes()[..]
        ),
        Err(DiscoveryError::BodyTooLarge)
    );
    let mut limit = br#"{"op":"discover"}"#.to_vec();
    limit.resize(MAX_DISCOVERY_BODY as usize, b' ');
    assert_eq!(admit(&limit), Ok(()));
}

#[test]
fn native_response_uses_exact_length_and_transport_errors_stay_distinct() {
    struct Disconnected;
    impl Read for Disconnected {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }
    assert_eq!(
        admit_discovery(ALLOWED, ALLOWED, &mut Disconnected),
        Err(DiscoveryError::ArchiveUnavailable)
    );
    let body = br#"{"error":"invalid_payload"}"#;
    let wire = frame(body);
    assert_eq!(&wire[..4], &(body.len() as u32).to_ne_bytes());
    assert_eq!(&wire[4..], body);
}
