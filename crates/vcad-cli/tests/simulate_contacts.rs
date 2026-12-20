//! Test the public CLI with a spring-loaded axis resting against a fixed part.
use serde_json::{json, Value};
use std::{fs, process::Command};

#[test]
fn log_each_impulse_even_with_progress_disabled_and_never_overwrite_an_input() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("fixture.vcad");
    let config = dir.path().join("pairs.json");
    let log = dir.path().join("contacts.jsonl");
    let origin = json!({"x":0,"y":0,"z":0});
    let doc = json!({
        "version":"0.1","materials":{},"part_materials":{},"roots":[],
        "nodes":{"1":{"id":1,"op":{"type":"Sphere","radius":5,"segments":24}}},
        "partDefs":{"s":{"id":"s","root":1}},
        "instances":[{"id":"base","partDefId":"s"},{"id":"stage","partDefId":"s"}],
        "groundInstanceId":"base","joints":[{
            "id":"axis","parentInstanceId":"base","childInstanceId":"stage",
            "parentAnchor":{"x":10,"y":0,"z":0},"childAnchor":origin,
            "kind":{"type":"Slider","axis":{"x":1,"y":0,"z":0}},"state":0,
            "dynamics":{"stiffness":1,"restPosition":-1}
        }]
    });
    fs::write(&input, doc.to_string()).unwrap();
    fs::write(&config, r#"[{"a":"stage","b":"base"}]"#).unwrap();
    let run = |out: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_vcad"))
            .arg("simulate")
            .arg(&input)
            .args([
                "--steps",
                "3",
                "--dt",
                "0.001",
                "--log-every",
                "0",
                "--contact-pairs",
            ])
            .arg(&config)
            .arg("--contact-log")
            .arg(out)
            .output()
            .unwrap()
    };
    let ok = run(&log);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 3);
    for (i, line) in text.lines().enumerate() {
        let row: Value = serde_json::from_str(line).unwrap();
        assert_eq!(row["step"], i + 1);
        assert_eq!(row["a"], "stage");
        assert_eq!(row["b"], "base");
        assert!(row["normalImpulseNs"].as_f64().unwrap() > 0.);
        assert!((row["timeSeconds"].as_f64().unwrap() - 0.001 * i as f64).abs() < 1e-8);
    }
    assert!(!run(&input).status.success());
    assert_eq!(fs::read_to_string(input).unwrap(), doc.to_string());
}
