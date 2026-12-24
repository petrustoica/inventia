//! Frame codec limits: a peer's 4-byte length header must never make the reader
//! allocate the announced size up front, and pre-auth readers refuse anything above
//! `PRE_AUTH_MAX_FRAME_BYTES`.

use std::io::Read;

use inventia_protocol::{
    ClientRequest, MAX_FRAME_BYTES, PRE_AUTH_MAX_FRAME_BYTES, ProtocolError, read_frame, read_frame_limited, write_frame,
};

/// Serves `data` and records the largest buffer the codec asked to fill (a proxy for how
/// much it allocated for the payload).
struct Probe {
    data: Vec<u8>,
    pos: usize,
    largest_request: usize,
}

impl Probe {
    fn new(data: Vec<u8>) -> Self {
        Self { data, pos: 0, largest_request: 0 }
    }
}

impl Read for Probe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.largest_request = self.largest_request.max(buf.len());
        let n = buf.len().min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn header(len: u32) -> Vec<u8> {
    len.to_le_bytes().to_vec()
}

#[test]
fn pre_auth_reader_refuses_a_1_gib_header_without_reading_the_body() {
    let mut data = header(MAX_FRAME_BYTES as u32);
    data.extend_from_slice(&[0u8; 16]);
    let mut probe = Probe::new(data);
    match read_frame_limited::<_, ClientRequest>(&mut probe, PRE_AUTH_MAX_FRAME_BYTES) {
        Err(ProtocolError::FrameTooLarge(n)) => assert_eq!(n, MAX_FRAME_BYTES),
        other => panic!("expected FrameTooLarge, got {other:?}"),
    }
    assert_eq!(probe.pos, 4, "only the header is consumed");
    assert!(probe.largest_request <= 4, "no payload buffer was requested");
}

#[test]
fn header_announcing_1_gib_with_a_short_body_does_not_preallocate() {
    // Accepted by the full-size reader (== MAX), but the peer only sends 16 bytes.
    let mut data = header(MAX_FRAME_BYTES as u32);
    data.extend_from_slice(&[0u8; 16]);
    let mut probe = Probe::new(data);
    match read_frame::<_, ClientRequest>(&mut probe) {
        Err(ProtocolError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof),
        other => panic!("expected UnexpectedEof, got {other:?}"),
    }
    assert!(
        probe.largest_request <= 1024 * 1024,
        "the reader asked for a {} byte buffer: it pre-allocated the announced size",
        probe.largest_request
    );
}

#[test]
fn frames_at_and_above_the_limit() {
    // A real frame round-trips through the limited reader when it fits.
    let mut buf = Vec::new();
    write_frame(&mut buf, &ClientRequest::Ping).unwrap();
    assert!(matches!(read_frame_limited::<_, ClientRequest>(&mut buf.as_slice(), 64), Ok(ClientRequest::Ping)));

    // One byte over the limit is refused.
    let payload_len = buf.len() - 4;
    match read_frame_limited::<_, ClientRequest>(&mut buf.as_slice(), payload_len - 1) {
        Err(ProtocolError::FrameTooLarge(n)) => assert_eq!(n, payload_len),
        other => panic!("expected FrameTooLarge, got {other:?}"),
    }

    // Above the absolute maximum is refused even when a larger limit is asked for.
    let data = header(MAX_FRAME_BYTES as u32 + 1);
    assert!(matches!(
        read_frame_limited::<_, ClientRequest>(&mut data.as_slice(), usize::MAX),
        Err(ProtocolError::FrameTooLarge(_))
    ));
}

#[test]
fn large_frames_still_round_trip() {
    // A multi-megabyte payload arrives through the growing buffer intact.
    let names: Vec<String> = (0..20_000).map(|i| format!("variable-name-number-{i:08}")).collect();
    let req = ClientRequest::ExportStep { path: names.join(",") };
    let mut buf = Vec::new();
    write_frame(&mut buf, &req).unwrap();
    assert!(buf.len() > 512 * 1024);
    match read_frame::<_, ClientRequest>(&mut buf.as_slice()) {
        Ok(ClientRequest::ExportStep { path }) => assert_eq!(path, names.join(",")),
        other => panic!("decoded as {other:?}"),
    }
}
