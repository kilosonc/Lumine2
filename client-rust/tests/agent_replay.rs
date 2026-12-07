use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

#[test]
fn cli_replays_a_multi_step_task_without_a_provider() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/door/replay.json");
    let result = Command::new(env!("CARGO_BIN_EXE_lumine2-client"))
        .arg("--vision-replay")
        .arg(fixture)
        .env_remove("VISION_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["mock_decisions"], 3);
    assert_eq!(report["scheduled_ticks"], 8);
    assert_eq!(report["steps"][1]["goal_before"], "Approach the door");
    assert_eq!(report["steps"][2]["goal_before"], "Open the door");
    assert_eq!(report["steps"][2]["milestone"], "The door is open");
    assert_eq!(report["completed"], true);
}

#[test]
fn compares_baseline_and_agent_timing_with_missing_usage() {
    let directory = std::env::temp_dir().join(format!("lumine-compare-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&directory).unwrap();
    let baseline = directory.join("baseline.jsonl");
    let agent = directory.join("agent.jsonl");
    let first = json!({"action_status":"executed", "inference_latency_ms":340,
        "capture_to_action_ms":361, "usage":{"total_tokens":30}});
    let second = json!({"action_status":"complete", "inference_latency_ms":220});
    fs::write(&baseline, format!("{first}\n{first}\n")).unwrap();
    fs::write(&agent, format!("{second}\n")).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_lumine2-client"))
        .arg("--vision-compare")
        .arg(&baseline)
        .arg(&agent)
        .output()
        .unwrap();
    fs::remove_dir_all(directory).unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["baseline"]["requests"], 2);
    assert_eq!(report["baseline"]["capture_to_action_p95_ms"], 361.0);
    assert_eq!(report["baseline"]["reported_tokens"], 60);
    assert_eq!(report["agent"]["statuses"]["complete"], 1);
    assert!(report["agent"]["reported_tokens"].is_null());
    assert!(report["agent"]["capture_to_action_p95_ms"].is_null());
}
