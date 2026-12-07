use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use image::DynamicImage;
use lumine2_client_rs::action::Slice;
use lumine2_client_rs::api::{Backend, Stop};
use lumine2_client_rs::config::{Options, PromptMode, Settings};
use lumine2_client_rs::run::{FrameData, Game, Log, run_game};
use serde_json::{Value, json};

// Test the same HTTP endpoints and wire payload used by the Windows client.
fn fixture(
    responses: Vec<Value>,
) -> (
    String,
    mpsc::Receiver<(String, Value)>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (send, received) = mpsc::channel();
    listener.set_nonblocking(true).unwrap();
    let worker = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(12);
        for response in responses {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(4));
                    }
                    Err(error) => panic!("Test fixture did not receive a request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let route = line
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((header, value)) = line.split_once(':')
                    && header.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            send.send((route, serde_json::from_slice(&body).unwrap_or(Value::Null)))
                .ok();
            let body = serde_json::to_vec(&response).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (format!("http://{address}/lumine"), received, worker)
}

fn health(reasoning: bool) -> Value {
    json!({"reasoning":reasoning, "force_thinking_steps":120, "action_window_frames":120,
        "max_len":131072,"reasoning_history_rounds":15})
}

fn reply(reasoning: bool) -> Value {
    let mut response = json!({"choices":[{"message":{"content":"<|action_start|>0 0 0<|action_sep|>W<|action_end|>"},"finish_reason":"stop"}]});
    if reasoning {
        response["reasoning_context"] = json!({"history":[]});
    }
    response
}

#[test]
fn reasoning_mode_sends_only_current_frame_and_requests_history() {
    let (url, requests, worker) = fixture(vec![health(true), json!({}), reply(true)]);
    let settings = Settings::load().unwrap();
    let args = Options::try_parse_from([
        "client",
        "--game",
        "cyberpunk_2077_en",
        "--model-api-url",
        &url,
    ])
    .unwrap();
    let plan = settings.prepare(args).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut backend = Backend::new(&settings, &plan).unwrap();
            let stop = Stop::default();
            backend.health(&stop).await.unwrap();
            assert!(backend.mode == PromptMode::Reasoning(15));
            backend.reset(&stop).await.unwrap();
            let reply = backend
                .complete("game prompt", "encoded", 7, &[], &stop)
                .await
                .unwrap();
            assert!(reply.history.is_some());
            assert_eq!(reply.action.unwrap()[0].1, BTreeSet::from(["w".into()]));
        });
    worker.join().unwrap();
    let all = requests.into_iter().collect::<Vec<_>>();
    assert_eq!(
        all.iter()
            .map(|(route, _)| route.as_str())
            .collect::<Vec<_>>(),
        [
            "GET /lumine/health",
            "POST /lumine/reset",
            "POST /lumine/v1/chat/completions"
        ]
    );
    let payload = &all[2].1;
    assert_eq!(payload["include_reasoning_context"], true);
    assert_eq!(payload["messages"].as_array().unwrap().len(), 2);
    assert_eq!(payload["messages"][1]["observation_index"], 7);
    assert_eq!(
        payload["messages"][1]["content"][0]["image_url"]["url"],
        "data:image/jpeg;base64,encoded"
    );
}

struct GameFixture {
    pressed: BTreeSet<String>,
    calls: usize,
    presses: usize,
    interrupt_after_press: bool,
}

impl Game for GameFixture {
    fn latest(&self) -> Result<Option<FrameData>> {
        Ok(Some(FrameData::new(
            1,
            Instant::now(),
            DynamicImage::new_rgb8(32, 32),
        )))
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
        &self.pressed
    }
    fn release_except(&mut self, keep: &BTreeSet<String>) -> Result<()> {
        self.pressed.retain(|key| keep.contains(key));
        Ok(())
    }
    fn slice(&mut self, slice: &Slice, stop: &Stop) -> Result<()> {
        self.calls += 1;
        if slice.1.contains("w") {
            self.presses += 1;
        }
        self.pressed = slice.1.clone();
        if self.interrupt_after_press && !self.pressed.is_empty() {
            stop.cancel();
        }
        Ok(())
    }
}

#[test]
fn instant_mode_dispatches_six_slices_and_releases_keys() {
    let (url, requests, worker) =
        fixture(vec![health(false), json!({}), reply(false), reply(false)]);
    let settings = Settings::load().unwrap();
    let args = Options::try_parse_from([
        "client",
        "--game",
        "cyberpunk_2077_en",
        "--model-api-url",
        &url,
        "--max-steps",
        "2",
    ])
    .unwrap();
    let plan = settings.prepare(args).unwrap();
    let path = std::env::temp_dir().join(format!("rust-client-{}.jsonl", uuid::Uuid::new_v4()));
    let mut log = Log::open(&path).unwrap();
    let mut game = GameFixture {
        pressed: BTreeSet::new(),
        calls: 0,
        presses: 0,
        interrupt_after_press: false,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut backend = Backend::new(&settings, &plan).unwrap();
            let stop = Stop::default();
            backend.health(&stop).await.unwrap();
            backend.reset(&stop).await.unwrap();
            run_game(
                &mut game,
                &backend,
                "game prompt",
                &plan,
                &stop,
                &mut log,
                &|_| {},
            )
            .await
            .unwrap();
        });
    drop(log);
    assert_eq!(game.calls, 12);
    assert_eq!(game.presses, 2);
    assert!(game.pressed.is_empty());
    worker.join().unwrap();
    for (_, payload) in requests.into_iter().skip(2) {
        assert_eq!(payload["action_only"], true);
    }
    let records = std::fs::read_to_string(&path).unwrap();
    let rows = records
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["action_status"] == "executed"
        && row["action_string"].as_array().unwrap().len() == 6));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn stop_during_a_slice_releases_the_already_pressed_key() {
    let (url, _requests, worker) = fixture(vec![health(false), json!({}), reply(false)]);
    let settings = Settings::load().unwrap();
    let args = Options::try_parse_from([
        "client",
        "--game",
        "cyberpunk_2077_en",
        "--model-api-url",
        &url,
        "--max-steps",
        "1",
    ])
    .unwrap();
    let plan = settings.prepare(args).unwrap();
    let path =
        std::env::temp_dir().join(format!("rust-client-stop-{}.jsonl", uuid::Uuid::new_v4()));
    let mut log = Log::open(&path).unwrap();
    let mut game = GameFixture {
        pressed: BTreeSet::new(),
        calls: 0,
        presses: 0,
        interrupt_after_press: true,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut backend = Backend::new(&settings, &plan).unwrap();
            let stop = Stop::default();
            backend.health(&stop).await.unwrap();
            backend.reset(&stop).await.unwrap();
            run_game(
                &mut game,
                &backend,
                "game prompt",
                &plan,
                &stop,
                &mut log,
                &|_| {},
            )
            .await
            .unwrap();
            assert!(stop.cancelled());
        });
    log.finish().unwrap();
    worker.join().unwrap();
    assert_eq!(game.calls, 1);
    assert!(game.pressed.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap()["action_status"],
        "interrupted"
    );
    std::fs::remove_file(path).unwrap();
}
