#![cfg_attr(windows, windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::Duration;

use clap::Parser;
use eframe::egui::{self, Color32, RichText};
use lumine2_client_rs::agent::{DEFAULT_HISTORY_IMAGES, MAX_HISTORY_IMAGES};
use lumine2_client_rs::api::{GEMINI_MODEL, Stop};
use lumine2_client_rs::config::{Options, Settings};
use lumine2_client_rs::run::{Event, run};
use serde_json::Value;

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    lumine2_client_rs::windows_game::enable_dpi_awareness();
    eframe::run_native(
        "Lumine2",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1060.0, 720.0])
                .with_min_inner_size([820.0, 540.0]),
            ..Default::default()
        },
        Box::new(|context| Ok(Box::new(Desktop::new(&context.egui_ctx)))),
    )
}

#[derive(PartialEq, Eq)]
enum Mode {
    Screenshot,
    Agent,
    Vision,
    Lumine,
}

struct Task {
    stop: Stop,
    events: Receiver<Message>,
}
enum Message {
    Event(Event),
    Done(anyhow::Result<()>),
}

struct Desktop {
    mode: Mode,
    games: Vec<String>,
    game: String,
    instruction: String,
    process: String,
    screenshot: String,
    endpoint: String,
    model: String,
    api_key: String,
    config: String,
    log: String,
    frame_size: String,
    start_delay: f64,
    max_steps: usize,
    monitor: usize,
    mouse_pause: f64,
    history_images: usize,
    full_monitor: bool,
    selected_window: Option<isize>,
    #[cfg(windows)]
    windows: Vec<(String, String, isize)>,
    task: Option<Task>,
    close_after_stop: bool,
    state: String,
    error: Option<String>,
    result: Option<Value>,
    activity: VecDeque<String>,
    preview: Option<(String, egui::TextureHandle)>,
}

impl Desktop {
    fn new(context: &egui::Context) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(17, 22, 29);
        visuals.window_fill = Color32::from_rgb(24, 31, 40);
        visuals.extreme_bg_color = Color32::from_rgb(27, 36, 49);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(35, 48, 64);
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(35, 48, 64);
        visuals.selection.bg_fill = Color32::from_rgb(47, 90, 129);
        context.set_visuals(visuals);
        context.global_style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(10.0, 9.0);
            style.spacing.button_padding = egui::vec2(14.0, 8.0);
        });
        let mut fonts = egui::FontDefinitions::default();
        let aliases = [
            "C:\\Windows\\Fonts\\msyh.ttc",
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ];
        if let Some(data) = aliases.iter().find_map(|path| std::fs::read(path).ok()) {
            fonts
                .font_data
                .insert("system-cjk".into(), egui::FontData::from_owned(data).into());
            if let Some(proportional) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                proportional.push("system-cjk".into());
            }
            if let Some(monospace) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                monospace.push("system-cjk".into());
            }
            context.set_fonts(fonts);
        }
        let settings = Settings::load();
        let games = settings
            .as_ref()
            .map(|settings| settings.games.keys().cloned().collect())
            .unwrap_or_default();
        Self {
            mode: Mode::Screenshot,
            games,
            game: String::new(),
            instruction: String::new(),
            process: String::new(),
            screenshot: String::new(),
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            config: String::new(),
            log: String::new(),
            frame_size: String::new(),
            start_delay: 5.0,
            max_steps: 0,
            monitor: 1,
            mouse_pause: 0.0,
            history_images: DEFAULT_HISTORY_IMAGES,
            full_monitor: false,
            selected_window: None,
            #[cfg(windows)]
            windows: Vec::new(),
            task: None,
            close_after_stop: false,
            state: "Ready".into(),
            error: settings.err().map(|error| error.to_string()),
            result: None,
            activity: VecDeque::new(),
            preview: None,
        }
    }

    fn add_activity(&mut self, message: String) {
        if self.activity.len() == 100 {
            self.activity.pop_front();
        }
        self.activity.push_back(message);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Some(task) = &self.task {
            match task.events.try_recv() {
                Ok(Message::Event(Event::Status(status))) => {
                    self.state = status.clone();
                    self.add_activity(status);
                }
                Ok(Message::Event(Event::Step(step))) => {
                    self.add_activity(format!(
                        "#{}  {}  {:.0} ms",
                        step["step"],
                        step["action_status"].as_str().unwrap_or("action"),
                        step["latency_ms"].as_f64().unwrap_or(0.0)
                    ));
                    self.result = Some(step);
                }
                Ok(Message::Event(Event::Screenshot(result))) => {
                    self.add_activity(format!(
                        "Screenshot analyzed in {:.0} ms",
                        result["latency_ms"].as_f64().unwrap_or(0.0)
                    ));
                    self.result = Some(result);
                }
                Ok(Message::Done(result)) => {
                    let stopped = task.stop.cancelled();
                    self.task = None;
                    match result {
                        Ok(()) => self.state = if stopped { "Stopped" } else { "Finished" }.into(),
                        Err(error) => {
                            self.state = "Session failed".into();
                            self.error = Some(format!("{error:#}"));
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.task = None;
                    self.state = "Session ended".into();
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if self.close_after_stop && self.task.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn start(&mut self, ctx: &egui::Context) -> anyhow::Result<()> {
        let mut settings = Settings::load()?;
        let trimmed = |value: &str| (!value.trim().is_empty()).then(|| value.trim().to_owned());
        let vision = self.mode != Mode::Lumine;
        if let Some(value) = trimmed(&self.api_key) {
            settings.set(
                if vision {
                    "VISION_API_KEY"
                } else {
                    "MODEL_API_KEY"
                },
                value,
            );
        }
        if let Some(value) = trimmed(&self.model) {
            settings.set(
                if vision {
                    "VISION_API_MODEL"
                } else {
                    "MODEL_NAME"
                },
                value,
            );
        }
        let mut options = Options::try_parse_from(["lumine2-desktop"])?;
        options.game = trimmed(&self.game);
        options.instruction = trimmed(&self.instruction);
        options.process_name = trimmed(&self.process);
        options.window_handle = self.selected_window;
        options.model_api_url = trimmed(&self.endpoint);
        options.config = trimmed(&self.config).map(PathBuf::from);
        options.execution_data_path = trimmed(&self.log).map(PathBuf::from);
        options.frame_size = trimmed(&self.frame_size);
        options.monitor_index = self.monitor;
        options.no_crop_window = self.mode == Mode::Lumine && self.full_monitor;
        options.max_steps = self.max_steps;
        options.start_delay = self.start_delay;
        options.user_mouse_pause_ms = self.mouse_pause;
        options.vision_api = vision;
        options.vision_agent = self.mode == Mode::Agent;
        options.vision_history_images = options.vision_agent.then_some(self.history_images);
        if self.mode == Mode::Screenshot {
            options.vision_screenshot = Some(PathBuf::from(
                trimmed(&self.screenshot).ok_or_else(|| anyhow::anyhow!("Choose a screenshot"))?,
            ));
        }
        let plan = settings.prepare(options)?;
        self.error = None;
        self.result = None;
        self.activity.clear();
        self.state = "Connecting".into();
        let stop = Stop::default();
        let worker_stop = stop.clone();
        let worker_ui = ctx.clone();
        let (sender, receiver) = channel();
        if plan.screenshot.is_none() {
            self.add_activity(format!("Log · {}", plan.log.display()));
        }
        std::thread::spawn(move || {
            let result = run(settings, plan, worker_stop, |event| {
                let _ = sender.send(Message::Event(event));
                worker_ui.request_repaint();
            });
            let _ = sender.send(Message::Done(result));
            worker_ui.request_repaint();
        });
        self.task = Some(Task {
            stop,
            events: receiver,
        });
        Ok(())
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Game & task").strong());
        egui::ComboBox::from_id_salt("presets")
            .width(258.0)
            .selected_text("Game presets")
            .show_ui(ui, |ui| {
                for game in &self.games {
                    if ui.selectable_label(game == &self.game, game).clicked() {
                        self.game.clone_from(game);
                        self.process.clear();
                        self.selected_window = None;
                    }
                }
            });
        field(
            ui,
            "Game name",
            &mut self.game,
            "Select a preset or type a title",
        );
        ui.label("Task instruction");
        ui.add(
            egui::TextEdit::multiline(&mut self.instruction)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("Identify the interaction key on screen"),
        );
        if self.mode == Mode::Screenshot {
            ui.label("Screenshot");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.screenshot)
                        .desired_width((ui.available_width() - 88.0).max(100.0))
                        .hint_text("PNG, JPEG or WebP file"),
                );
                #[cfg(any(windows, target_os = "macos"))]
                if ui.button("Browse").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("Images", &["png", "jpg", "jpeg", "webp"])
                        .pick_file()
                {
                    self.screenshot = path.to_string_lossy().into_owned();
                }
            });
        } else {
            if field(
                ui,
                "Game executable",
                &mut self.process,
                "Use preset default or enter game.exe",
            )
            .changed()
            {
                self.selected_window = None;
            }
            #[cfg(windows)]
            {
                if ui.small_button("List running windows").clicked() {
                    self.windows = lumine2_client_rs::windows_game::available_windows();
                }
                if !self.windows.is_empty() {
                    egui::ComboBox::from_id_salt("windows")
                        .width(258.0)
                        .selected_text("Choose a process")
                        .show_ui(ui, |ui| {
                            for (process, title, handle) in &self.windows {
                                if ui
                                    .selectable_label(
                                        self.selected_window == Some(*handle),
                                        format!("{title} · {process}"),
                                    )
                                    .clicked()
                                {
                                    self.process.clone_from(process);
                                    self.selected_window = Some(*handle);
                                }
                            }
                        });
                }
            }
        }
        ui.add_space(6.0);
        ui.separator();
        ui.label(RichText::new("Model connection").strong());
        let vision = self.mode != Mode::Lumine;
        field(
            ui,
            "Endpoint",
            &mut self.endpoint,
            if vision {
                "Gemini default or compatible HTTPS URL"
            } else {
                "http://localhost:8000"
            },
        );
        field(
            ui,
            "Model",
            &mut self.model,
            if vision { GEMINI_MODEL } else { "Lumine2" },
        );
        ui.label("API key");
        ui.add(
            egui::TextEdit::singleline(&mut self.api_key)
                .password(true)
                .desired_width(f32::INFINITY)
                .hint_text("Use environment or enter for this session"),
        );
        egui::CollapsingHeader::new("Advanced settings").show(ui, |ui| {
            field(ui, "Client config", &mut self.config, "Default config.json");
            field(ui, "Frame size", &mut self.frame_size, "1280x720");
            if self.mode == Mode::Agent {
                ui.horizontal(|ui| {
                    ui.label("Historical images per request");
                    ui.add(
                        egui::DragValue::new(&mut self.history_images)
                            .range(0..=MAX_HISTORY_IMAGES),
                    );
                });
            }
            if self.mode != Mode::Screenshot {
                field(ui, "JSONL log path", &mut self.log, "execution_data/");
                ui.horizontal(|ui| {
                    ui.label("Countdown");
                    ui.add(
                        egui::DragValue::new(&mut self.start_delay)
                            .range(0.0..=60.0)
                            .suffix(" s"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Max steps (0 = until stopped)");
                    ui.add(egui::DragValue::new(&mut self.max_steps));
                });
                ui.horizontal(|ui| {
                    ui.label("Pause after mouse input");
                    ui.add(
                        egui::DragValue::new(&mut self.mouse_pause)
                            .range(0.0..=30_000.0)
                            .suffix(" ms"),
                    );
                });
                if self.mode == Mode::Lumine {
                    ui.checkbox(&mut self.full_monitor, "Capture entire display");
                    if self.full_monitor {
                        ui.horizontal(|ui| {
                            ui.label("Display number");
                            ui.add(egui::DragValue::new(&mut self.monitor).range(1..=32));
                        });
                    }
                }
            }
        });
    }

    fn output(&mut self, ui: &mut egui::Ui) {
        ui.heading(if self.mode == Mode::Screenshot {
            "Screenshot analysis"
        } else {
            "Session activity"
        });
        ui.label(RichText::new(&self.state).color(Color32::from_rgb(125, 198, 229)));
        if let Some(error) = &self.error {
            ui.colored_label(Color32::from_rgb(255, 145, 134), error);
        }
        if self.mode == Mode::Screenshot && !self.screenshot.is_empty() {
            if self
                .preview
                .as_ref()
                .is_none_or(|(path, _)| path != &self.screenshot)
                && let Ok(image) = image::open(&self.screenshot)
            {
                let image = image.thumbnail(900, 450).to_rgba8();
                let size = [image.width() as usize, image.height() as usize];
                let pixels = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
                self.preview = Some((
                    self.screenshot.clone(),
                    ui.ctx()
                        .load_texture("screenshot", pixels, egui::TextureOptions::LINEAR),
                ));
            }
            if let Some((path, texture)) = &self.preview
                && path == &self.screenshot
            {
                ui.add(
                    egui::Image::new(texture)
                        .max_width(ui.available_width())
                        .max_height(225.0),
                );
            }
        }
        if let Some(result) = &self.result {
            ui.add_space(8.0);
            if let Some(goal) = result["active_goal"]
                .as_str()
                .filter(|goal| !goal.is_empty())
            {
                ui.label(format!("Current goal · {goal}"));
            }
            ui.label(RichText::new("Latest action").strong());
            let action = result
                .get("decision")
                .filter(|value| !value.is_null())
                .unwrap_or(result);
            let mut pretty = serde_json::to_string_pretty(action).unwrap_or_default();
            ui.add(
                egui::TextEdit::multiline(&mut pretty)
                    .interactive(false)
                    .code_editor()
                    .desired_width(f32::INFINITY)
                    .desired_rows(6),
            );
        }
        if !self.activity.is_empty() {
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height(190.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.activity {
                        ui.monospace(line);
                    }
                });
        }
    }
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) -> egui::Response {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(f32::INFINITY),
    )
}

impl eframe::App for Desktop {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if ctx.input(|input| input.viewport().close_requested())
            && let Some(task) = &self.task
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_after_stop = true;
            task.stop.cancel();
        }
        self.poll(ctx);
        if self.task.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let size = ui.available_size() - egui::vec2(40.0, 40.0);
        egui::Frame::NONE
            .fill(ui.visuals().panel_fill)
            .inner_margin(20)
            .show(ui, |ui| {
                ui.set_min_size(size);
                self.workspace(ui);
            });
    }
}

impl Desktop {
    fn workspace(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Lumine2").size(28.0).strong());
            ui.add_space(16.0);
            ui.add_enabled_ui(self.task.is_none(), |ui| {
                ui.selectable_value(&mut self.mode, Mode::Screenshot, "Screenshot");
                ui.add_enabled_ui(cfg!(windows), |ui| {
                    ui.selectable_value(&mut self.mode, Mode::Agent, "Live · Vision Agent");
                    ui.selectable_value(&mut self.mode, Mode::Vision, "Live · Vision API");
                    ui.selectable_value(&mut self.mode, Mode::Lumine, "Live · Lumine");
                })
                .response
                .on_disabled_hover_text("Live capture and keyboard control require Windows");
            });
        });
        ui.separator();
        ui.columns(2, |columns| {
            egui::ScrollArea::vertical()
                .id_salt("settings")
                .show(&mut columns[0], |ui| {
                    ui.add_enabled_ui(self.task.is_none(), |ui| self.settings(ui));
                    ui.add_space(10.0);
                    if let Some(task) = &self.task {
                        if ui.button("Stop").clicked() {
                            task.stop.cancel();
                            self.state = "Stopping…".into();
                        }
                        if self.mode != Mode::Screenshot {
                            ui.label("Ctrl+F12 also stops live input");
                        }
                    } else if ui
                        .button(if self.mode == Mode::Screenshot {
                            "Analyze screenshot"
                        } else {
                            "Start session"
                        })
                        .clicked()
                        && let Err(error) = self.start(ui.ctx())
                    {
                        self.error = Some(format!("{error:#}"));
                    }
                });
            egui::ScrollArea::vertical()
                .id_salt("output")
                .show(&mut columns[1], |ui| self.output(ui));
        });
    }
}
