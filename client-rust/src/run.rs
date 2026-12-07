use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use image::{DynamicImage, GenericImageView};
use serde_json::{Value, json};

use crate::action::{ACTION_HZ, Decision, Slice};
use crate::agent::{MemoryFrame, Session};
use crate::api::{ApiError, Backend, Reply, Stop, Stopped, VISION_DEADLINE, encode_frame};
use crate::config::{ContinuityMode, Plan, PromptMode, Settings};

const FRAME_MAX_AGE: Duration = Duration::from_secs(2);
const CONTINUITY_FRAME_MAX_AGE: Duration = Duration::from_millis(200);

pub enum Event {
    Status(String),
    Step(Value),
    Screenshot(Value),
}

#[derive(Clone)]
pub struct FrameData {
    pub sequence: u64,
    pub captured: Instant,
    pub wall_time: f64,
    pub image: Arc<DynamicImage>,
    signature: [u8; 240],
}

impl FrameData {
    pub fn new(sequence: u64, captured: Instant, image: DynamicImage) -> Self {
        let signature = if image.width() == 0 || image.height() == 0 {
            [0; 240]
        } else {
            std::array::from_fn(|index| {
                let x = ((2 * (index % 20) + 1) as u32 * image.width()) / 40;
                let y = ((2 * (index / 20) + 1) as u32 * image.height()) / 24;
                let [r, g, b, _] = image.get_pixel(x, y).0;
                ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8
            })
        };
        Self {
            sequence,
            captured,
            wall_time: unix_time(),
            image: Arc::new(image),
            signature,
        }
    }
}

pub trait Game {
    fn latest(&self) -> Result<Option<FrameData>>;
    fn history_before(&self, _captured: Instant) -> Result<Vec<MemoryFrame>> {
        Ok(Vec::new())
    }
    fn focused(&self) -> bool;
    fn mouse_paused(&self) -> bool;
    fn mouse_epoch(&self) -> u64;
    fn active_keys(&self) -> &BTreeSet<String>;
    fn release_except(&mut self, keep: &BTreeSet<String>) -> Result<()>;
    fn slice(&mut self, slice: &Slice, stop: &Stop) -> Result<()>;
}

pub fn run(settings: Settings, plan: Plan, stop: Stop, report: impl Fn(Event)) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run_session(settings, plan, &stop, &report));
    if result.as_ref().is_err_and(|error| {
        error.is::<Stopped>() || error.downcast_ref::<ApiError>().is_some_and(|e| e.stopped)
    }) {
        report(Event::Status("Stopped".to_owned()));
        return Ok(());
    }
    result
}

async fn run_session(
    settings: Settings,
    plan: Plan,
    stop: &Stop,
    report: &impl Fn(Event),
) -> Result<()> {
    #[cfg(not(windows))]
    ensure!(
        plan.screenshot.is_some(),
        "Live game capture and input require Windows. Use --vision-screenshot for an image file."
    );
    let stop = if plan.screenshot.is_none() {
        stop.with_game_hotkey()
    } else {
        stop.clone()
    };
    let mut backend = Backend::new(&settings, &plan)?;
    let health = backend.health(&stop).await?;
    let prompt = settings.prompt(&plan, backend.mode)?;
    if let Some(path) = &plan.screenshot {
        let image = image::open(path)
            .with_context(|| format!("Cannot read screenshot {}", path.display()))?;
        let jpeg = encode_frame(&image, plan.frame_size)?;
        let reply = backend.complete(&prompt, &jpeg, 0, &[], &stop).await?;
        let decision = reply.decision.context("Expected a vision action")?;
        report(Event::Screenshot(
            json!({"decision":decision, "latency_ms":ms(reply.latency)}),
        ));
        return Ok(());
    }
    #[cfg(windows)]
    {
        let mut log = Log::open(&plan.log)?;
        if let Some(health) = health {
            let mut sidecar = plan.log.as_os_str().to_owned();
            sidecar.push(".server.jsonl");
            let config = Log::open(Path::new(&sidecar))?;
            config.write(
                json!({"timestamp":chrono::Local::now(), "api_url":backend.endpoint.as_str(),
                "mode":mode_name(backend.mode), "server_config":health}),
            )?;
            config.finish()?;
        }
        backend.reset(&stop).await?;
        report(Event::Status(format!(
            "{} · {} · focus the game within {:.1} s · Ctrl+F12 stops",
            backend.model,
            mode_name(backend.mode),
            plan.start_delay.as_secs_f64()
        )));
        sleep_or_stop(plan.start_delay, &stop).await?;
        let mut game = crate::windows_game::WindowsGame::open(&plan, &stop).await?;
        let result = if plan.vision_agent {
            run_agent_game(&mut game, &backend, &prompt, &plan, &stop, &mut log, report).await
        } else {
            run_game(&mut game, &backend, &prompt, &plan, &stop, &mut log, report).await
        };
        let release = game.release_except(&BTreeSet::new());
        let flushed = log.finish();
        release?;
        flushed?;
        result?;
        stop.check()?;
        report(Event::Status("Finished".to_owned()));
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = health;
        unreachable!("Live sessions were rejected above")
    }
}

pub async fn sleep_or_stop(delay: Duration, stop: &Stop) -> Result<()> {
    tokio::select! {
        biased;
        _ = stop.wait() => Err(Stopped.into()),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

pub struct Log {
    sender: Option<mpsc::SyncSender<Value>>,
    writer: Option<JoinHandle<Result<()>>>,
}

impl Log {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("Cannot open log {}", path.display()))?;
        let (sender, receiver) = mpsc::sync_channel(64);
        let writer = std::thread::spawn(move || {
            let mut file = BufWriter::new(file);
            for row in receiver {
                serde_json::to_writer(&mut file, &row)?;
                file.write_all(b"\n")?;
                file.flush()?;
            }
            Ok(())
        });
        Ok(Self {
            sender: Some(sender),
            writer: Some(writer),
        })
    }

    pub fn write(&self, row: Value) -> Result<()> {
        match self
            .sender
            .as_ref()
            .context("Log writer is closed")?
            .try_send(row)
        {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => bail!("Log writer cannot keep up with inference"),
            Err(mpsc::TrySendError::Disconnected(_)) => bail!("Log writer terminated"),
        }
    }

    pub fn finish(mut self) -> Result<()> {
        self.drain()
    }

    fn drain(&mut self) -> Result<()> {
        self.sender.take();
        self.writer.take().map_or(Ok(()), |writer| {
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("Log writer panicked"))?
        })
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        let _ = self.drain();
    }
}

async fn observe(
    game: &mut impl Game,
    stop: &Stop,
    newer_than: Option<Instant>,
) -> Result<FrameData> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        stop.check()?;
        if !game.focused() || game.mouse_paused() {
            game.release_except(&BTreeSet::new())?;
        } else if let Some(frame) = game.latest()?
            && frame.captured.elapsed() <= FRAME_MAX_AGE
            && newer_than.is_none_or(|at| frame.captured >= at)
        {
            return Ok(frame);
        }
        ensure!(
            Instant::now() < deadline,
            "Focus the selected game and make sure it is producing fresh frames"
        );
        sleep_or_stop(Duration::from_millis(25), stop).await?;
    }
}

struct Inference {
    index: usize,
    frame: FrameData,
    mouse_epoch: u64,
    request_start: f64,
    received: f64,
    jpeg: Option<String>,
    reply: std::result::Result<Reply, ApiError>,
}

struct Observation {
    index: usize,
    frame: FrameData,
    mouse_epoch: u64,
    requested: Instant,
}

async fn infer(
    backend: &Backend,
    prompt: &str,
    viewport: (u32, u32),
    observation: Observation,
    recent: &[Decision],
    stop: &Stop,
) -> Result<Inference> {
    let Observation {
        index,
        frame,
        mouse_epoch,
        ..
    } = observation;
    let image = Arc::clone(&frame.image);
    let jpeg = tokio::task::spawn_blocking(move || encode_frame(&image, viewport)).await??;
    let request_start = unix_time();
    let reply = backend.complete(prompt, &jpeg, index, recent, stop).await;
    let received = unix_time();
    Ok(Inference {
        index,
        frame,
        mouse_epoch,
        request_start,
        received,
        jpeg: (backend.mode != PromptMode::Vision).then_some(jpeg),
        reply,
    })
}

fn allowed(game: &impl Game, epoch: u64, stop: &Stop) -> bool {
    !stop.cancelled() && game.focused() && !game.mouse_paused() && game.mouse_epoch() == epoch
}

#[derive(Default)]
struct Latency {
    average: f64,
    tail: f64,
}

impl Latency {
    fn add(&mut self, reply: &Reply) {
        let seconds = reply.latency.as_secs_f64();
        if reply.reasoned || seconds <= 0.0 || seconds > 60.0 {
            return;
        }
        self.average = if self.average == 0.0 {
            seconds
        } else {
            self.average * 0.75 + seconds * 0.25
        };
        self.tail = seconds.max(self.tail * 0.90);
    }

    fn prediction(&self) -> Duration {
        Duration::from_secs_f64((self.average + self.tail) * 0.5)
    }
}

struct Playback<'a> {
    plan: &'a Plan,
    stop: &'a Stop,
    batch: &'a [Slice],
    mouse_epoch: u64,
    scene: Option<&'a FrameData>,
    next: Option<(Instant, &'a RefCell<Option<Inference>>)>,
    prediction: Duration,
}

#[derive(Default)]
struct PlaybackOutcome {
    started: Option<f64>,
    started_tick: Option<Instant>,
    ended: Option<f64>,
    slices_ms: Option<f64>,
    handoff_reason: Option<&'static str>,
    extension_ms: f64,
    completed: bool,
}

impl Playback<'_> {
    async fn execute(&self, game: &mut impl Game) -> Result<PlaybackOutcome> {
        let mut outcome = PlaybackOutcome::default();
        if !allowed(game, self.mouse_epoch, self.stop) {
            outcome.handoff_reason = Some("focus_or_operator_changed");
            game.release_except(&BTreeSet::new())?;
            return Ok(outcome);
        }
        let before = game.latest()?;
        if self
            .scene
            .is_some_and(|scene| !same_scene(scene, before.as_ref()))
        {
            outcome.handoff_reason = Some("scene_changed");
            game.release_except(&BTreeSet::new())?;
            return Ok(outcome);
        }
        let started = Instant::now();
        outcome.started = Some(unix_time());
        outcome.started_tick = Some(started);
        let played = self.play(game).await;
        let finished = Instant::now();
        outcome.slices_ms = Some(ms(finished.duration_since(started)));
        let result = match played {
            Ok(None) => {
                self.handoff(game, before.as_ref(), finished, &mut outcome)
                    .await
            }
            Ok(Some(reason)) => {
                outcome.handoff_reason = Some(reason);
                Ok(BTreeSet::new())
            }
            Err(error) => Err(error),
        };
        if let Ok(keep) = &result {
            game.release_except(keep)?;
        } else {
            game.release_except(&BTreeSet::new())?;
        }
        result?;
        outcome.ended = Some(unix_time());
        Ok(outcome)
    }

    async fn play(&self, game: &mut impl Game) -> Result<Option<&'static str>> {
        let duration = Duration::from_secs_f64(1.0 / f64::from(ACTION_HZ));
        for slice in self.batch {
            if !allowed(game, self.mouse_epoch, self.stop) {
                return Ok(Some("focus_or_operator_changed"));
            }
            if let Some(scene) = self.scene
                && !same_scene(scene, game.latest()?.as_ref())
            {
                return Ok(Some("scene_changed"));
            }
            let deadline = Instant::now() + duration;
            if let Err(error) = game.slice(slice, self.stop) {
                if !allowed(game, self.mouse_epoch, self.stop) {
                    return Ok(Some("focus_or_operator_changed"));
                }
                return Err(error);
            }
            while Instant::now() < deadline {
                if !allowed(game, self.mouse_epoch, self.stop) {
                    return Ok(Some("focus_or_operator_changed"));
                }
                let interval = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5));
                if sleep_or_stop(interval, self.stop).await.is_err() {
                    return Ok(Some("stopped"));
                }
            }
        }
        Ok(None)
    }

    async fn handoff(
        &self,
        game: &mut impl Game,
        before: Option<&FrameData>,
        finished: Instant,
        outcome: &mut PlaybackOutcome,
    ) -> Result<BTreeSet<String>> {
        outcome.completed = true;
        let empty = BTreeSet::new();
        let Some((requested, next)) = self.next else {
            return Ok(empty);
        };
        let adaptive = self.plan.extension.mode == ContinuityMode::Adaptive;
        let mut eligible = game.active_keys().clone();
        if adaptive {
            eligible.retain(|key| self.plan.continuous.contains(key));
            for slice in self.batch.iter().rev().take(2) {
                if slice.0 != [0, 0, 0] || !slice.1.is_subset(&self.plan.continuous) {
                    eligible.clear();
                    break;
                }
                eligible.retain(|key| slice.1.contains(key));
            }
        } else if next.borrow().is_none() {
            eligible.retain(|key| !self.plan.handoff_release.contains(key));
        }
        game.release_except(&eligible)?;
        if eligible.is_empty() {
            outcome.handoff_reason = Some("no_continuous_intent");
            return Ok(empty);
        }

        let deadline = if adaptive {
            (finished + Duration::from_millis(self.plan.extension.max_extension_ms))
                .min(requested + self.prediction)
        } else {
            finished + Duration::from_millis(100)
        };
        let mut reference = game.latest()?;
        let mut motion_sample = reference.clone();
        if adaptive
            && !fresh_progress(
                if next.borrow().is_none() {
                    before
                } else {
                    reference.as_ref()
                },
                reference.as_ref(),
                self.plan.extension.visual_feedback,
                next.borrow().is_none(),
            )
        {
            outcome.handoff_reason = Some("stale_or_no_visual_progress");
            return Ok(empty);
        }
        let started = next.borrow().is_none().then(Instant::now);
        let reason;
        let mut keep = empty;
        loop {
            if !allowed(game, self.mouse_epoch, self.stop) {
                reason = "focus_or_operator_changed";
                break;
            }
            let ready = next.borrow().as_ref().map(|next| match &next.reply {
                Ok(reply) if !(adaptive && reply.reasoned) && reply.action.is_some() => {
                    Some(reply.action.as_ref().unwrap()[0].1.clone())
                }
                _ => None,
            });
            if let Some(successor) = ready {
                if let Some(keys) = successor {
                    keep = if adaptive {
                        eligible.intersection(&keys).cloned().collect()
                    } else {
                        eligible
                    };
                    reason = "successor";
                } else {
                    reason = "inference_unavailable_or_reasoned";
                }
                break;
            }
            if Instant::now() >= deadline {
                reason = "extension_budget_elapsed";
                break;
            }
            if adaptive {
                let frame = game.latest()?;
                if !fresh_progress(
                    reference.as_ref(),
                    frame.as_ref(),
                    self.plan.extension.visual_feedback,
                    false,
                ) {
                    reason = "stale_or_changed_scene";
                    break;
                }
                if self.plan.extension.visual_feedback
                    && motion_sample
                        .as_ref()
                        .is_some_and(|sample| sample.captured.elapsed() >= CONTINUITY_FRAME_MAX_AGE)
                {
                    if !fresh_progress(motion_sample.as_ref(), frame.as_ref(), true, true) {
                        reason = "no_visual_progress";
                        break;
                    }
                    motion_sample = frame.clone();
                }
                reference = frame;
            }
            tokio::time::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5)),
            )
            .await;
        }
        outcome.handoff_reason = Some(reason);
        if let Some(started) = started {
            outcome.extension_ms = ms(started.elapsed());
        }
        Ok(keep)
    }
}

fn fresh_progress(
    previous: Option<&FrameData>,
    current: Option<&FrameData>,
    visual: bool,
    motion: bool,
) -> bool {
    let Some(current) = current else { return false };
    if current.captured.elapsed() > CONTINUITY_FRAME_MAX_AGE {
        return false;
    }
    let Some(previous) = previous else {
        return !visual;
    };
    if current.sequence < previous.sequence
        || current.image.width() != previous.image.width()
        || current.image.height() != previous.image.height()
    {
        return false;
    }
    if !visual {
        return true;
    }
    let change = scene_delta(previous, current);
    change < 0.23 && (!motion || (current.sequence > previous.sequence && change >= 0.006))
}

fn scene_delta(reference: &FrameData, current: &FrameData) -> f64 {
    let change = reference
        .signature
        .iter()
        .zip(current.signature)
        .map(|(first, second)| u32::from(first.abs_diff(second)))
        .sum::<u32>();
    f64::from(change) / (255.0 * 240.0)
}

fn same_scene(reference: &FrameData, current: Option<&FrameData>) -> bool {
    current.is_some_and(|frame| {
        frame.sequence >= reference.sequence
            && frame.captured.elapsed() <= FRAME_MAX_AGE
            && frame.image.dimensions() == reference.image.dimensions()
            && scene_delta(reference, frame) < 0.23
    })
}

pub async fn run_agent_game(
    game: &mut impl Game,
    backend: &Backend,
    prompt: &str,
    plan: &Plan,
    stop: &Stop,
    log: &mut Log,
    report: &impl Fn(Event),
) -> Result<()> {
    let mut session = Session::default();
    let mut newer_than = None;
    let mut failures = 0;
    for index in 0.. {
        if plan.max_steps != 0 && index >= plan.max_steps {
            break;
        }
        let frame = observe(game, stop, newer_than.take()).await?;
        let mouse_epoch = game.mouse_epoch();
        let pixels = Arc::clone(&frame.image);
        let viewport = plan.frame_size;
        let jpeg = tokio::task::spawn_blocking(move || encode_frame(&pixels, viewport)).await??;
        let history = game.history_before(frame.captured)?;
        let user =
            session.user_message(&jpeg, frame.captured, &history, plan.vision_history_images);
        let images = user["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "image_url")
            .count();
        let requested = Instant::now();
        let response = backend.complete_agent(prompt, user, stop).await;
        let mut row = json!({"mode":"vision_agent","step":index+1,"timestamp":unix_time(),
            "observation_frame_id":frame.sequence,"images_for_model":images,
            "buffered_history_frames":history.len(),"remembered_milestones":session.milestone_count(),
            "inference_latency_ms":ms(requested.elapsed())});
        let reply = match response {
            Ok(reply) => reply,
            Err(error) => {
                game.release_except(&BTreeSet::new())?;
                row["action_status"] = json!("inference_error");
                row["error"] = json!(error.message);
                log.write(row.clone())?;
                report(Event::Step(row));
                stop.check()?;
                failures += 1;
                if !error.retryable || failures >= 5 {
                    return Err(error.into());
                }
                sleep_or_stop(Duration::from_millis(250 * failures), stop).await?;
                continue;
            }
        };
        failures = 0;
        row["latency_ms"] = json!(ms(reply.latency));
        row["request_id"] = json!(reply.request_id);
        row["usage"] = reply.usage;
        row["decision"] = json!(reply.turn);
        row["action_string"] = json!(reply.schedule);
        let blocked = if frame.captured.elapsed() > VISION_DEADLINE {
            Some("expired_observation")
        } else if !allowed(game, mouse_epoch, stop) {
            Some("focus_or_operator_changed")
        } else if !same_scene(&frame, game.latest()?.as_ref()) {
            Some("scene_changed")
        } else {
            None
        };
        let (status, accepted) = if let Some(reason) = blocked {
            game.release_except(&BTreeSet::new())?;
            row["action_reason"] = json!(reason);
            ("discarded", false)
        } else if reply.schedule.is_empty() {
            game.release_except(&BTreeSet::new())?;
            (
                if reply.turn.complete {
                    "complete"
                } else {
                    "wait"
                },
                true,
            )
        } else {
            let playback = Playback {
                plan,
                stop,
                batch: &reply.schedule,
                mouse_epoch,
                scene: Some(&frame),
                next: None,
                prediction: Duration::ZERO,
            };
            let outcome = playback.execute(game).await?;
            row["action_reason"] = json!(outcome.handoff_reason);
            row["capture_to_action_ms"] = json!(
                outcome
                    .started_tick
                    .map(|at| ms(at.saturating_duration_since(frame.captured)))
            );
            row["action_slices_duration_ms"] = json!(outcome.slices_ms);
            if outcome.started.is_some() {
                // Never judge an action against a frame captured before it finished.
                newer_than = Some(Instant::now());
            }
            (
                if outcome.completed {
                    "executed"
                } else if outcome.started.is_some() {
                    "interrupted"
                } else {
                    "discarded"
                },
                outcome.completed,
            )
        };
        if accepted {
            session.record(frame.captured, jpeg, reply.turn);
        }
        row["action_status"] = json!(status);
        row["active_goal"] = json!(session.goal());
        log.write(row.clone())?;
        report(Event::Step(row));
        if status == "complete" {
            break;
        }
        if status != "executed" && (plan.max_steps == 0 || index + 1 < plan.max_steps) {
            sleep_or_stop(Duration::from_millis(500), stop).await?;
        }
    }
    game.release_except(&BTreeSet::new())?;
    Ok(())
}

pub async fn run_game(
    game: &mut impl Game,
    backend: &Backend,
    prompt: &str,
    plan: &Plan,
    stop: &Stop,
    log: &mut Log,
    report: &impl Fn(Event),
) -> Result<()> {
    let vision = backend.mode == PromptMode::Vision;
    let mut recent = VecDeque::<Decision>::with_capacity(4);
    let mut next = None;
    let mut requests = 0;
    let mut invalid_actions = 0;
    let mut retries = 0_u32;
    let mut latency = Latency::default();
    let mut newer_than = None;
    let session_start = unix_time();
    while next.is_some() || plan.max_steps == 0 || requests < plan.max_steps {
        stop.check()?;
        let current = if let Some(inference) = next.take() {
            inference
        } else {
            let frame = observe(game, stop, newer_than.take()).await?;
            let observation = Observation {
                index: requests,
                frame,
                mouse_epoch: game.mouse_epoch(),
                requested: Instant::now(),
            };
            requests += 1;
            infer(
                backend,
                prompt,
                plan.frame_size,
                observation,
                recent.make_contiguous(),
                stop,
            )
            .await?
        };
        let reply = match &current.reply {
            Ok(reply) => {
                invalid_actions = 0;
                retries = 0;
                reply
            }
            Err(error) => {
                game.release_except(&BTreeSet::new())?;
                write_step(
                    log,
                    report,
                    backend.mode,
                    &current,
                    "inference_error",
                    None,
                    session_start,
                )?;
                stop.check()?;
                if !error.retryable {
                    bail!("{error}")
                }
                if error.invalid_action {
                    invalid_actions += 1;
                }
                retries = retries.saturating_add(1);
                if vision && retries >= 5 {
                    bail!("Repeated vision API failures: {error}")
                }
                if !vision && invalid_actions >= 5 {
                    report(Event::Status(
                        "Clearing Lumine inference context after invalid actions".to_owned(),
                    ));
                    loop {
                        match backend.reset(stop).await {
                            Ok(()) => break,
                            Err(error) if error.retryable => {
                                sleep_or_stop(Duration::from_secs(2), stop).await?
                            }
                            Err(error) => bail!("{error}"),
                        }
                    }
                    invalid_actions = 0;
                }
                if plan.max_steps == 0 || requests < plan.max_steps {
                    let delay = if vision { 1_000 } else { 250 };
                    sleep_or_stop(
                        Duration::from_millis(
                            (delay << retries.saturating_sub(1).min(3)).min(2_000),
                        ),
                        stop,
                    )
                    .await?;
                }
                continue;
            }
        };
        latency.add(reply);
        let status;
        let mut outcome = None;
        if !allowed(game, current.mouse_epoch, stop)
            || (vision && current.frame.captured.elapsed() > VISION_DEADLINE)
        {
            game.release_except(&BTreeSet::new())?;
            status = "discarded";
        } else if let Some(batch) = &reply.action {
            let observation = if !vision && (plan.max_steps == 0 || requests < plan.max_steps) {
                let frame = observe(game, stop, None).await?;
                let observation = Observation {
                    index: requests,
                    frame,
                    mouse_epoch: game.mouse_epoch(),
                    requested: Instant::now(),
                };
                requests += 1;
                Some(observation)
            } else {
                None
            };
            let slot = RefCell::new(None);
            let playback = Playback {
                plan,
                stop,
                batch,
                mouse_epoch: current.mouse_epoch,
                scene: None,
                next: observation.as_ref().map(|next| (next.requested, &slot)),
                prediction: latency.prediction(),
            };
            let play = if let Some(observation) = observation {
                let pipeline = async {
                    let result =
                        infer(backend, prompt, plan.frame_size, observation, &[], stop).await?;
                    slot.replace(Some(result));
                    Ok::<_, anyhow::Error>(())
                };
                let (_, played) = tokio::try_join!(pipeline, playback.execute(game))?;
                next = slot.into_inner();
                played
            } else {
                playback.execute(game).await?
            };
            status = if play.completed {
                "executed"
            } else if play.started.is_some() {
                "interrupted"
            } else {
                "discarded"
            };
            if play.completed
                && let Some(decision) = &reply.decision
            {
                if recent.len() == 4 {
                    recent.pop_front();
                }
                recent.push_back(decision.clone());
                newer_than = Some(Instant::now());
            }
            outcome = Some(play);
        } else {
            game.release_except(&BTreeSet::new())?;
            status = "wait";
        }
        write_step(
            log,
            report,
            backend.mode,
            &current,
            status,
            outcome.as_ref(),
            session_start,
        )?;
        if vision && (plan.max_steps == 0 || requests < plan.max_steps) {
            sleep_or_stop(Duration::from_secs(1), stop).await?;
        }
    }
    game.release_except(&BTreeSet::new())?;
    Ok(())
}

fn write_step(
    log: &mut Log,
    report: &impl Fn(Event),
    mode: PromptMode,
    current: &Inference,
    status: &str,
    playback: Option<&PlaybackOutcome>,
    origin: f64,
) -> Result<()> {
    let mut row = json!({"step":current.index + 1, "observation_index":current.index,
        "timestamp":current.received, "wall_time":chrono::Local::now().to_rfc3339(),
        "log_timezone":chrono::Local::now().format("%:z").to_string(), "mode":mode_name(mode),
        "action_status":status, "observation_frame_id":current.frame.sequence,
        "observation_captured_at_unix":current.frame.wall_time,
        "observation_age_ms":(current.request_start-current.frame.wall_time)*1_000.0,
        "request_started_at_unix":current.request_start, "response_received_at_unix":current.received,
        "inference_finished_at_unix":current.received, "response_elapsed_ms":(current.received-origin)*1_000.0,
        "executed_action_observation_index":playback.and_then(|p| p.started.map(|_| current.index)),
        "inference_status": if current.reply.is_ok() { "completed" } else { "error" },
        "inference_latency_ms":(current.received-current.request_start)*1_000.0});
    if let Some(playback) = playback {
        row["action_started_at_unix"] = json!(playback.started);
        row["action_finished_at_unix"] = json!(playback.ended);
        row["action_started_elapsed_ms"] =
            json!(playback.started.map(|at| (at - origin) * 1_000.0));
        row["action_finished_elapsed_ms"] = json!(playback.ended.map(|at| (at - origin) * 1_000.0));
        row["action_slices_duration_ms"] = json!(playback.slices_ms);
        row["capture_to_action_ms"] = json!(
            playback
                .started_tick
                .map(|at| ms(at.saturating_duration_since(current.frame.captured)))
        );
        row["action_continuity"] =
            json!({"reason":playback.handoff_reason,"extension_ms":playback.extension_ms});
    }
    match &current.reply {
        Ok(reply) => {
            row["raw_output"] = json!(reply.raw);
            row["thought"] = json!(reply.thought);
            row["reasoning_emitted"] = json!(reply.reasoned);
            row["action_string"] = json!(reply.action);
            row["decision"] = json!(reply.decision);
            row["request_id"] = json!(reply.request_id);
            row["server_timing"] = json!(reply.timing);
            row["usage"] = reply.usage.clone();
            if let Some(history) = &reply.history {
                let mut context = history.clone();
                row["reasoning_history"] = context
                    .as_object_mut()
                    .and_then(|value| value.remove("history"))
                    .unwrap_or(Value::Null);
                row["reasoning_context"] = context;
            }
        }
        Err(error) => {
            row["error"] = json!(error.message);
            row["retryable"] = json!(error.retryable);
        }
    }
    report(Event::Step(
        json!({"step":current.index+1,"action_status":status,"decision":row["decision"],
        "action_string":row["action_string"],"thought":row["thought"],"error":row["error"],
        "latency_ms":row["inference_latency_ms"]}),
    ));
    if let Some(jpeg) = &current.jpeg {
        row["processed_frame"] = json!(jpeg);
    }
    log.write(row)
}

fn mode_name(mode: PromptMode) -> &'static str {
    match mode {
        PromptMode::Instant => "instant",
        PromptMode::Reasoning(_) => "reasoning",
        PromptMode::Vision => "vision_api",
    }
}

fn unix_time() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

#[cfg(test)]
mod agent_tests {
    use super::*;
    use crate::config::Options;
    use clap::Parser;
    use image::{Rgba, RgbaImage};

    struct ChangingScene {
        frame: FrameData,
        keys: BTreeSet<String>,
        sent: usize,
    }

    impl Game for ChangingScene {
        fn latest(&self) -> Result<Option<FrameData>> {
            Ok(Some(self.frame.clone()))
        }
        fn focused(&self) -> bool {
            true
        }
        fn mouse_paused(&self) -> bool {
            false
        }
        fn mouse_epoch(&self) -> u64 {
            0
        }
        fn active_keys(&self) -> &BTreeSet<String> {
            &self.keys
        }
        fn release_except(&mut self, keys: &BTreeSet<String>) -> Result<()> {
            self.keys.retain(|key| keys.contains(key));
            Ok(())
        }
        fn slice(&mut self, slice: &Slice, _: &Stop) -> Result<()> {
            self.keys.clone_from(&slice.1);
            self.sent += 1;
            self.frame = FrameData::new(
                1,
                Instant::now(),
                DynamicImage::ImageRgba8(RgbaImage::from_pixel(64, 64, Rgba([255; 4]))),
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn agent_segment_aborts_after_scene_change_and_releases_keys() {
        let options = Options::try_parse_from([
            "client",
            "--game",
            "cyberpunk_2077_en",
            "--vision-api",
            "--vision-agent",
        ])
        .unwrap();
        let plan = Settings::load().unwrap().prepare(options).unwrap();
        let frame = FrameData::new(0, Instant::now(), DynamicImage::new_rgba8(64, 64));
        let mut game = ChangingScene {
            frame: frame.clone(),
            keys: BTreeSet::new(),
            sent: 0,
        };
        let slice = Slice([0, 0, 0], BTreeSet::from(["w".into()]));
        let batch = [slice.clone(), slice];
        let stop = Stop::default();
        let playback = Playback {
            plan: &plan,
            stop: &stop,
            batch: &batch,
            scene: Some(&frame),
            mouse_epoch: 0,
            next: None,
            prediction: Duration::ZERO,
        };
        let outcome = playback.execute(&mut game).await.unwrap();
        assert!(!outcome.completed);
        assert_eq!(outcome.handoff_reason, Some("scene_changed"));
        assert_eq!(game.sent, 1);
        assert!(game.keys.is_empty());

        let stale = playback.execute(&mut game).await.unwrap();
        assert!(stale.started.is_none());
        assert_eq!(game.sent, 1);
    }
}
