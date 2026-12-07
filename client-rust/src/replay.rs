use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::{DEFAULT_HISTORY_IMAGES, HISTORY_INTERVAL, Session, Turn};
use crate::api::encode_frame;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    image: PathBuf,
    reply: Turn,
    /// An optional assertion about the goal supplied before this reply.
    expected_goal: Option<String>,
}

pub fn run(path: &Path) -> Result<Value> {
    let directory = path.parent().context("Replay fixture needs a file name")?;
    let data = fs::read(path).with_context(|| format!("Reading replay {}", path.display()))?;
    let fixture: Fixture = serde_json::from_slice(&data).context("Invalid replay fixture")?;
    ensure!(!fixture.steps.is_empty(), "Replay needs at least one step");

    let mut session = Session::default();
    let mut trace = Vec::with_capacity(fixture.steps.len());
    let mut completed = false;
    let mut ticks = 0;
    let start = Instant::now();
    for (index, step) in fixture.steps.into_iter().enumerate() {
        let step_number = index + 1;
        ensure!(
            !completed,
            "Replay step {step_number} follows task completion"
        );
        if let Some(expected) = step.expected_goal {
            ensure!(
                session.goal() == expected,
                "Replay step {step_number} expected goal {expected:?}, got {:?}",
                session.goal()
            );
        }
        let image_path = directory.join(&step.image);
        let image = image::open(&image_path)
            .with_context(|| format!("Reading {}", image_path.display()))?;
        let jpeg = encode_frame(&image, (1280, 720))?;
        let captured = start + HISTORY_INTERVAL.mul_f64(index as f64);
        let user = session.user_message(&jpeg, captured, &[], DEFAULT_HISTORY_IMAGES);
        let image_count = user["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "image_url")
            .count();
        let schedule = step
            .reply
            .schedule()
            .with_context(|| format!("Invalid replay step {step_number}"))?;
        ticks += schedule.len();
        let previous_goal = session.goal().to_owned();
        completed = step.reply.complete;
        let milestone = step.reply.milestone.clone();
        session.record(captured, jpeg, step.reply);
        trace.push(
            json!({"step":step_number,"image":step.image,"goal_before":previous_goal,
            "goal_after":session.goal(),"images_for_model":image_count,
            "scheduled_slices":schedule,"milestone":milestone,"completed":completed}),
        );
    }
    Ok(
        json!({"mode":"fixture_replay","mock_decisions":trace.len(),"scheduled_ticks":ticks,
        "completed":completed,"steps":trace}),
    )
}

pub fn compare(baseline: &Path, agent: &Path) -> Result<Value> {
    Ok(json!({"baseline":summarize(baseline)?, "agent":summarize(agent)?}))
}

fn summarize(path: &Path) -> Result<Value> {
    let file = File::open(path).with_context(|| format!("Reading {}", path.display()))?;
    let mut counts = BTreeMap::<String, usize>::new();
    let mut latency = Vec::new();
    let mut action_delay = Vec::new();
    let mut total_tokens = None;
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(&line)
            .with_context(|| format!("{} line {} is not valid JSON", path.display(), index + 1))?;
        let Some(status) = row["action_status"].as_str() else {
            continue;
        };
        *counts.entry(status.to_owned()).or_default() += 1;
        latency.extend(
            row["inference_latency_ms"]
                .as_f64()
                .filter(|time| *time >= 0.0),
        );
        let captured_to_action = row["capture_to_action_ms"].as_f64().or_else(|| {
            Some(
                (row["action_started_at_unix"].as_f64()?
                    - row["observation_captured_at_unix"].as_f64()?)
                    * 1000.0,
            )
        });
        action_delay.extend(captured_to_action.filter(|time| *time >= 0.0));
        if let Some(tokens) = row["usage"]["total_tokens"].as_u64() {
            total_tokens = Some(total_tokens.unwrap_or(0_u64).saturating_add(tokens));
        }
    }
    ensure!(
        !counts.is_empty(),
        "No execution steps in {}",
        path.display()
    );
    latency.sort_by(f64::total_cmp);
    action_delay.sort_by(f64::total_cmp);
    Ok(
        json!({"log":path,"requests":counts.values().sum::<usize>(),"statuses":counts,
        "inference_p50_ms":percentile(&latency, 50),"inference_p95_ms":percentile(&latency, 95),
        "capture_to_action_p95_ms":percentile(&action_delay, 95),"reported_tokens":total_tokens}),
    )
}

fn percentile(sorted: &[f64], percent: usize) -> Option<f64> {
    (sorted.len() * percent)
        .div_ceil(100)
        .checked_sub(1)
        .map(|index| sorted[index])
}
