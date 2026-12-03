//! flydigi::profile against openflydigi's decoder (gpa6_profile.describe,
//! layer 0) on its recorded profile blobs: apex6-overrides-expected.json was
//! generated from tests/fixtures/apex6-activators.json and apex6-hardware.json
//! (RAM 5 read from an Apex 6 Pro) by openflydigi itself.

use flydigi::profile::{layer0, Binding, BUTTONS};
use serde_json::{json, Map, Value};

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// openflydigi's names: LM / RM are its "m5" / "m6"
fn name(id: u8) -> String {
    match BUTTONS.get(id as usize) {
        Some(&"lm") => "m5".into(),
        Some(&"rm") => "m6".into(),
        Some(n) => n.to_string(),
        None => format!("button:{id}"),
    }
}

#[test]
fn layer0_overrides_match_openflydigi() {
    let path = format!("{}/tests/fixtures/apex6-overrides-expected.json", env!("CARGO_MANIFEST_DIR"));
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() > 100);
    for case in cases {
        let blob = unhex(case["hex"].as_str().unwrap());
        let got: Map<String, Value> = layer0(&blob)
            .unwrap_or_else(|e| panic!("{}: {e}", case["name"]))
            .into_iter()
            .map(|(src, b)| {
                let v = match b {
                    Binding::Button(t) => json!(name(t)),
                    Binding::Nothing => Value::Null,
                    Binding::Other => json!("unsupported"),
                };
                (name(src), v)
            })
            .collect();
        assert_eq!(Value::Object(got), case["layer0"], "{}", case["name"]);
    }
}

#[test]
fn hardware_block_checks_out() {
    let path = format!("{}/tests/fixtures/apex6-hardware.json", env!("CARGO_MANIFEST_DIR"));
    let hw: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let blob = unhex(hw["ram"]["5"]["hex"].as_str().unwrap());
    let crc = u32::from_str_radix(hw["ram"]["5"]["crc32"].as_str().unwrap(), 16).unwrap();
    let info = flydigi::profile::RamInfo { slot: 0, len: blob.len() as u16, crc32: crc };
    assert!(flydigi::profile::verify(&info, &blob));
    assert_eq!(flydigi::profile::chunks(&info), 12);
}
