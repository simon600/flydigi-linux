//! flydigi::grip against Flydigi's xHaptics engine, as recorded by openflydigi
//! (tests/fixtures/apex6-encoder.json, apex6-lifecycle.json; MIT).

use flydigi::grip;
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// The hidraw packet without its placeholder report id
fn body(packet: &[u8]) -> &[u8] {
    assert_eq!(packet[0], 0);
    &packet[1..]
}

#[test]
fn quantizer_matches_engine() {
    let f = fixture("apex6-encoder.json");
    for q in f["quantizers"].as_array().unwrap() {
        let input = q["input"].as_f64().unwrap();
        assert_eq!(grip::quantize(input as f32) as u64, q["output"].as_u64().unwrap(), "input {input}");
    }
}

#[test]
fn waveform_frames_match_engine() {
    let f = fixture("apex6-encoder.json");
    for p in f["packets"].as_array().unwrap() {
        let columns: Vec<Vec<f32>> = p["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_array().unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect())
            .collect();
        let enabled: Vec<bool> = p["enabled"].as_array().unwrap().iter().map(|v| v.as_bool().unwrap()).collect();
        let body = grip::waveform_body(
            [&columns[0], &columns[1], &columns[2]],
            [enabled[0], enabled[1], enabled[2]],
            p["selector"].as_u64().unwrap() as u8,
        );
        assert_eq!(body, unhex(p["frame"].as_str().unwrap()), "{p}");
    }
}

#[test]
fn setup_and_stop_match_engine() {
    let f = fixture("apex6-lifecycle.json");
    for case in f["lifecycle"].as_array().unwrap() {
        if !case["fail_write"].is_null() {
            continue;
        }
        let want: Vec<Vec<u8>> = case["frames"].as_array().unwrap().iter().map(|h| unhex(h.as_str().unwrap())).collect();
        let got = match case["action"].as_str().unwrap() {
            "setup" => grip::stream_setup(),
            "stop" => grip::stream_stop(),
            other => panic!("unknown action {other}"),
        };
        let got: Vec<&[u8]> = got.iter().map(|p| body(p)).collect();
        assert_eq!(got, want.iter().map(|v| v.as_slice()).collect::<Vec<_>>(), "{}", case["action"]);
    }
}

#[test]
fn motor_maps_decode_like_engine() {
    let f = fixture("apex6-lifecycle.json");
    for m in f["motor_maps"].as_array().unwrap() {
        let map = unhex(m["mapping"].as_str().unwrap());
        let entries = m["entries"].as_array();
        match (grip::motor_restore(&map), entries) {
            (Ok(packets), Some(entries)) => {
                assert_eq!(packets.len(), entries.len());
                for (packet, e) in packets.iter().zip(entries) {
                    let mut want = vec![1, e["target"].as_u64().unwrap() as u8, e["mode"].as_u64().unwrap() as u8];
                    want.extend(unhex(e["params"].as_str().unwrap()));
                    assert_eq!(&body(packet)[4..4 + want.len()], want.as_slice(), "{m}");
                }
            }
            (Err(_), None) => {}
            (got, _) => panic!("{m}: got {got:?}"),
        }
    }
}

#[test]
fn restore_sequence_matches_engine() {
    let f = fixture("apex6-lifecycle.json");
    let r = &f["restore"];
    let map = unhex(r["mapping"].as_str().unwrap());
    let case = r["cases"].as_array().unwrap().iter().find(|c| c["success"].as_bool() == Some(true)).unwrap();
    let mut got = vec![grip::config_state_request()];
    got.extend((0..grip::MOTOR_MAP_CHUNKS).map(grip::motor_map_request));
    got.extend(grip::motor_restore(&map).unwrap());
    let want: Vec<Vec<u8>> = case["frames"].as_array().unwrap().iter().map(|h| unhex(h.as_str().unwrap())).collect();
    assert_eq!(got.iter().map(|p| body(p).to_vec()).collect::<Vec<_>>(), want);
}

#[test]
fn parses_motor_chunks() {
    // A3 reply: status 0, RAM 6, slot 1, length 64, index 2, 20 bytes
    let mut r = vec![0x5A, 0xA5, 0xA3, 0, 0, 6, 1, 64, 0, 2, 20];
    r.extend(1..=20u8);
    let sum = r[2..].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    r.push(sum);
    r.resize(32, 0);
    assert_eq!(grip::parse_motor_chunk(&r, 1, 2), Some(grip::Chunk::Data((1..=20).collect())));
    assert_eq!(grip::parse_motor_chunk(&r, 1, 3), None);
    assert_eq!(grip::parse_motor_chunk(&r, 0, 2), Some(grip::Chunk::Refused));
}
