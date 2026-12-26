//! Wire format: round trips, compatibility with 0.1.0, and hostile input.
use audio_sender::network::protocol::*;

#[test]
fn hello_round_trips() {
    let mut buf = [0u8; 64];
    for codec in [None, Some(Codec::Opus), Some(Codec::Pcm16)] {
        let msg = ClientMessage::Hello { session: 0xDEAD_BEEF_0102, codec, client_us: 123_456_789 };
        let n = msg.encode(&mut buf);
        assert_eq!(ClientMessage::decode(&buf[..n]), Some(msg));
    }
}

#[test]
fn bye_round_trips() {
    let mut buf = [0u8; 64];
    let msg = ClientMessage::Bye { session: 7 };
    let n = msg.encode(&mut buf);
    assert_eq!(ClientMessage::decode(&buf[..n]), Some(msg));
}

#[test]
fn welcome_round_trips() {
    let mut buf = [0u8; 64];
    let msg = Welcome {
        stream_id: 9,
        session: 77,
        echo_us: 5,
        server_us: 6,
        codec: Codec::Pcm16,
        frame_samples: 240,
        accepts_microphone: true,
    };
    let n = msg.encode(&mut buf);
    assert_eq!(ServerMessage::decode(&buf[..n]), Some(ServerMessage::Welcome(msg)));
}

#[test]
fn welcome_of_0_2_0_accepts_no_microphone() {
    let mut buf = [0u8; 64];
    let msg = Welcome {
        stream_id: 9,
        session: 77,
        echo_us: 5,
        server_us: 6,
        codec: Codec::Opus,
        frame_samples: 240,
        accepts_microphone: true,
    };
    let n = msg.encode(&mut buf);
    // 0.2.0 sent 36 bytes; the flag is appended, so 0.2.0 receivers read what they know.
    assert_eq!(n, 37);
    let old = ServerMessage::decode(&buf[..36]);
    let expected = Welcome { accepts_microphone: false, ..msg };
    assert_eq!(old, Some(ServerMessage::Welcome(expected)));
}

#[test]
fn audio_round_trips_with_payload() {
    let header = AudioHeader {
        codec: Codec::Opus,
        frame_samples: 120,
        stream_id: 3,
        sequence: u32::MAX,
        capture_us: 1 << 40,
    };
    let mut buf = [0u8; 128];
    header.encode(&mut buf);
    buf[AUDIO_HEADER_LEN..AUDIO_HEADER_LEN + 4].copy_from_slice(&[1, 2, 3, 4]);
    assert_eq!(
        ServerMessage::decode(&buf[..AUDIO_HEADER_LEN + 4]),
        Some(ServerMessage::Audio { header, payload: &[1, 2, 3, 4] })
    );
}

/// 0.1.0 layout, little-endian: u32 sequence, u64 timestamp, u16 length, payload.
#[test]
fn legacy_audio_matches_the_0_1_0_layout() {
    let mut buf = [0u8; 64];
    let n = encode_legacy_audio(&mut buf, 0x0102_0304, 0x1112_1314_1516_1718, &[0xAA, 0xBB]);
    let expected = [4, 3, 2, 1, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, 2, 0, 0xAA, 0xBB];
    assert_eq!(&buf[..n], &expected);
    assert_eq!(
        ServerMessage::decode(&expected),
        Some(ServerMessage::LegacyAudio { sequence: 0x0102_0304, payload: &[0xAA, 0xBB] })
    );
}

#[test]
fn legacy_handshake_is_the_single_byte_0_1_0_sends() {
    let mut buf = [0u8; 8];
    assert_eq!(ClientMessage::decode(&[0x01]), Some(ClientMessage::LegacyHello));
    let n = ClientMessage::LegacyHello.encode(&mut buf);
    assert_eq!(&buf[..n], &[0x01]);
}

#[test]
fn legacy_audio_claiming_more_than_it_carries_is_rejected() {
    let mut packet = vec![0u8; 14];
    packet[12] = 200;
    assert_eq!(ServerMessage::decode(&packet), None);
}

#[test]
fn malformed_packets_never_panic() {
    let mut x = 0x1234_5678_9ABC_DEF0u64;
    for len in 0..200usize {
        for variant in 0..40 {
            let mut data: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            if variant % 2 == 0 && len >= 5 {
                data[..4].copy_from_slice(&MAGIC);
                data[4] = [1, 2, 0x10, 0x11, 0x20, 0xFF][variant / 2 % 6];
            }
            let _ = ClientMessage::decode(&data);
            let _ = ServerMessage::decode(&data);
            let _ = decode_microphone(&data);
        }
    }
}

// ---- Microphone: receiver to sender -----------------------------------------------------------

fn microphone_packet(buf: &mut [u8]) -> (AudioHeader, usize) {
    let header = AudioHeader {
        codec: Codec::Opus,
        frame_samples: 240,
        stream_id: 0xA1B2_C3D4,
        sequence: 77,
        capture_us: 1_234_567,
    };
    header.encode_microphone(buf);
    buf[AUDIO_HEADER_LEN..AUDIO_HEADER_LEN + 3].copy_from_slice(&[1, 2, 3]);
    (header, AUDIO_HEADER_LEN + 3)
}

#[test]
fn microphone_audio_round_trips_with_payload() {
    let mut buf = [0u8; 64];
    let (header, n) = microphone_packet(&mut buf);
    assert_eq!(decode_microphone(&buf[..n]), Some((header, &[1u8, 2, 3][..])));
}

#[test]
fn microphone_audio_is_ignored_by_what_does_not_expect_it() {
    let mut buf = [0u8; 64];
    let (_, n) = microphone_packet(&mut buf);
    // Senders of 0.2.0 only decode client messages; receivers only server messages.
    assert_eq!(ClientMessage::decode(&buf[..n]), None);
    assert_eq!(ServerMessage::decode(&buf[..n]), None);
    // And the microphone decoder takes nothing else for microphone audio.
    let mut audio = [0u8; 64];
    let header = AudioHeader {
        codec: Codec::Opus,
        frame_samples: 240,
        stream_id: 1,
        sequence: 2,
        capture_us: 3,
    };
    header.encode(&mut audio);
    assert_eq!(decode_microphone(&audio[..AUDIO_HEADER_LEN + 1]), None);
    let hello = ClientMessage::Hello { session: 1, codec: None, client_us: 2 };
    let n = hello.encode(&mut audio);
    assert_eq!(decode_microphone(&audio[..n]), None);
}

#[test]
fn truncated_microphone_audio_is_rejected() {
    let mut buf = [0u8; 64];
    let (_, n) = microphone_packet(&mut buf);
    for len in 0..AUDIO_HEADER_LEN + 1 {
        assert_eq!(decode_microphone(&buf[..len]), None, "{len} of {n} bytes");
    }
}
