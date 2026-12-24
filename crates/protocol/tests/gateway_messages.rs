//! Web gateway messages: one bincode value per WebSocket message, no length prefix,
//! size cap checked before decoding.

use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::{ClientRequest, PRE_AUTH_MAX_FRAME_BYTES, ProtocolError, ServerResponse, decode_message, encode_message, write_frame};

#[test]
fn messages_round_trip_without_the_frame_header() {
    let req = ClientRequest::GatewayAuth(GatewayAuth::Token { token: "abc".into() });
    let body = encode_message(&req).unwrap();
    let mut framed = Vec::new();
    write_frame(&mut framed, &req).unwrap();
    assert_eq!(&framed[4..], &body[..], "same bincode body as a TCP frame");
    match decode_message::<ClientRequest>(&body, PRE_AUTH_MAX_FRAME_BYTES).unwrap() {
        ClientRequest::GatewayAuth(GatewayAuth::Token { token }) => assert_eq!(token, "abc"),
        other => panic!("{other:?}"),
    }
    let ok = ServerResponse::GatewaySignedIn { token: "t".into(), user: Default::default() };
    assert!(matches!(decode_message::<ServerResponse>(&encode_message(&ok).unwrap(), 1 << 20).unwrap(), ServerResponse::GatewaySignedIn { .. }));
}

#[test]
fn oversized_messages_are_refused_before_decoding() {
    let req = ClientRequest::GatewayAuth(GatewayAuth::Password { email: "a@b.c".into(), password: "x".repeat(PRE_AUTH_MAX_FRAME_BYTES) });
    let body = encode_message(&req).unwrap();
    assert!(matches!(decode_message::<ClientRequest>(&body, PRE_AUTH_MAX_FRAME_BYTES), Err(ProtocolError::FrameTooLarge(n)) if n == body.len()));
    assert!(decode_message::<ClientRequest>(&[0xff, 0xff, 0xff], 64).is_err(), "garbage is an error, not a panic");
}
