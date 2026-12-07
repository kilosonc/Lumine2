use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use image::DynamicImage;
use reqwest::{Client, Method, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::action::{self, Batch, Decision, Slice};
use crate::agent::{self, Turn};
use crate::config::{Plan, PromptMode, Settings, duration};

pub const GEMINI_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";
pub const GEMINI_MODEL: &str = "gemini-3.5-flash-lite";
pub const VISION_DEADLINE: Duration = Duration::from_secs(5);
const COMPLETIONS: &str = "/chat/completions";

#[derive(Clone, Default)]
pub struct Stop {
    cancelled: Arc<AtomicBool>,
    hotkey: bool,
}

#[derive(Debug)]
pub struct Stopped;

impl fmt::Display for Stopped {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("Stopped by operator")
    }
}

impl std::error::Error for Stopped {}

impl Stop {
    pub fn with_game_hotkey(&self) -> Self {
        Self {
            hotkey: true,
            ..self.clone()
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn cancelled(&self) -> bool {
        #[cfg(windows)]
        if self.hotkey && crate::windows_game::stop_key_pressed() {
            self.cancel();
        }
        #[cfg(not(windows))]
        let _ = self.hotkey;
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            Err(Stopped.into())
        } else {
            Ok(())
        }
    }

    pub async fn wait(&self) {
        while !self.cancelled() {
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
    }
}

pub fn normalize_endpoint(value: &str) -> Result<Url> {
    let raw = value.trim();
    ensure!(
        !raw.chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\\'),
        "Invalid API URL"
    );
    let mut url = Url::parse(raw).context("Expected an HTTP or HTTPS API URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0),
        "Invalid API URL or credentials embedded in URL"
    );
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with(COMPLETIONS) {
        path.to_owned()
    } else if path.ends_with("/v1") {
        format!("{path}{COMPLETIONS}")
    } else {
        format!("{path}/v1{COMPLETIONS}")
    };
    url.set_path(&path);
    Ok(url)
}

#[derive(Clone, Deserialize, Debug)]
pub struct Health {
    pub reasoning: bool,
    pub force_thinking_steps: i64,
    pub action_window_frames: u64,
    pub max_len: u64,
    pub reasoning_history_rounds: Option<u32>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, Value>,
}

#[derive(Debug)]
pub struct ApiError {
    pub message: String,
    pub retryable: bool,
    pub invalid_action: bool,
    pub stopped: bool,
}

impl fmt::Display for ApiError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    fn transport(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            message: message.into(),
            retryable,
            invalid_action: false,
            stopped: false,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            invalid_action: true,
            stopped: false,
        }
    }
}

pub struct Reply {
    pub request_id: String,
    pub raw: String,
    pub thought: String,
    pub reasoned: bool,
    pub action: Option<Batch>,
    pub decision: Option<Decision>,
    pub history: Option<Value>,
    pub usage: Value,
    pub timing: Option<String>,
    pub latency: Duration,
}

pub struct AgentReply {
    pub request_id: String,
    pub turn: Turn,
    pub schedule: Vec<Slice>,
    pub latency: Duration,
    pub usage: Value,
}

pub struct Backend {
    client: Client,
    pub endpoint: Url,
    pub model: String,
    key: Option<String>,
    max_tokens: u64,
    pub mode: PromptMode,
}

impl Backend {
    pub fn new(settings: &Settings, plan: &Plan) -> Result<Self> {
        let (endpoint, key, model, timeout) = if plan.vision_api {
            let endpoint = normalize_endpoint(
                plan.endpoint
                    .as_deref()
                    .or(settings.get("VISION_API_URL"))
                    .unwrap_or(GEMINI_ENDPOINT),
            )?;
            ensure!(
                endpoint.scheme() == "https",
                "Vision endpoints require HTTPS"
            );
            let gemini = endpoint.host_str() == Some("generativelanguage.googleapis.com");
            let key = settings
                .get("VISION_API_KEY")
                .or_else(|| gemini.then(|| settings.get("GEMINI_API_KEY")).flatten())
                .context("Set VISION_API_KEY or GEMINI_API_KEY for Gemini")?;
            let model = settings
                .get("VISION_API_MODEL")
                .or_else(|| gemini.then_some(GEMINI_MODEL))
                .context("Set VISION_API_MODEL for this endpoint")?;
            (endpoint, Some(key), model, VISION_DEADLINE)
        } else {
            let endpoint = normalize_endpoint(
                plan.endpoint
                    .as_deref()
                    .or(settings.get("MODEL_API_URL"))
                    .or(settings.get("MODEL_BASE_URL"))
                    .unwrap_or("http://localhost:8000"),
            )?;
            let timeout = duration(
                settings.get("MODEL_TIMEOUT").unwrap_or("60").parse()?,
                "MODEL_TIMEOUT",
            )?;
            (
                endpoint,
                settings.get("MODEL_API_KEY"),
                settings.get("MODEL_NAME").unwrap_or("Lumine2"),
                timeout,
            )
        };
        let max_tokens = if plan.vision_api {
            512
        } else {
            settings.get("MODEL_MAX_TOKENS").unwrap_or("512").parse()?
        };
        ensure!(
            max_tokens > 0 && !timeout.is_zero(),
            "Request timeout and token limit must be positive"
        );
        if key.is_some() && endpoint.scheme() == "http" && !loopback(&endpoint) {
            eprintln!(
                "MODEL_API_KEY will be sent over unencrypted HTTP. Use HTTPS for remote credentials."
            );
        }
        let client = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            endpoint,
            model: model.to_owned(),
            key: key.map(str::to_owned),
            max_tokens,
            mode: if plan.vision_api {
                PromptMode::Vision
            } else {
                PromptMode::Instant
            },
        })
    }

    fn service_route(&self, suffix: &str) -> Url {
        let mut url = self.endpoint.clone();
        let mount = url
            .path()
            .trim_end_matches(COMPLETIONS)
            .trim_end_matches("/v1");
        url.set_path(&format!("{mount}{suffix}"));
        url
    }

    pub async fn health(&mut self, stop: &Stop) -> Result<Option<Value>> {
        if self.mode == PromptMode::Vision {
            return Ok(None);
        }
        let (_, _, bytes) = self
            .request(Method::GET, self.service_route("/health"), None, stop)
            .await?;
        let raw: Value = serde_json::from_slice(&bytes).context("Malformed /health response")?;
        let health: Health =
            serde_json::from_value(raw.clone()).context("Incomplete Lumine /health response")?;
        self.mode = if health.reasoning {
            PromptMode::Reasoning(
                health
                    .reasoning_history_rounds
                    .context("/health is missing reasoning_history_rounds")?,
            )
        } else {
            PromptMode::Instant
        };
        Ok(Some(raw))
    }

    pub async fn reset(&self, stop: &Stop) -> std::result::Result<(), ApiError> {
        if self.mode != PromptMode::Vision {
            self.request(Method::POST, self.service_route("/reset"), None, stop)
                .await?;
        }
        Ok(())
    }

    pub async fn complete(
        &self,
        prompt: &str,
        jpeg: &str,
        index: usize,
        recent: &[Decision],
        stop: &Stop,
    ) -> std::result::Result<Reply, ApiError> {
        let started = Instant::now();
        let image = json!({"type":"image_url", "image_url":{"url":format!("data:image/jpeg;base64,{jpeg}")}});
        let mut user = if self.mode == PromptMode::Vision {
            json!({"role":"user", "content":[
                {"type":"text", "text":format!("Recently executed actions: {}", json!(recent))}, image]})
        } else {
            json!({"role":"user", "content":[image]})
        };
        if matches!(self.mode, PromptMode::Reasoning(_)) {
            user["observation_index"] = json!(index);
        }
        let mut payload = json!({"model":self.model,"stream":false,"messages":[
            {"role":"system","content":prompt}, user]});
        match self.mode {
            PromptMode::Vision => {
                payload["response_format"] = json!({"type":"json_schema", "json_schema":{
                "name":"game_action", "strict":true, "schema":action::vision_schema()}})
            }
            PromptMode::Instant => {
                payload["action_only"] = json!(true);
                payload["max_tokens"] = json!(self.max_tokens);
            }
            PromptMode::Reasoning(_) => {
                payload["include_reasoning_context"] = json!(true);
                payload["max_tokens"] = json!(self.max_tokens);
            }
        }
        let (request_id, timing, bytes) = self
            .request(Method::POST, self.endpoint.clone(), Some(&payload), stop)
            .await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| ApiError::transport(error.to_string(), true))?;
        let raw = response_text(&value)?;
        let mut reply = Reply {
            request_id,
            raw,
            thought: String::new(),
            reasoned: false,
            action: None,
            history: None,
            usage: value["usage"].clone(),
            decision: None,
            timing,
            latency: started.elapsed(),
        };
        match self.mode {
            PromptMode::Vision => {
                if value["choices"][0]["finish_reason"]
                    .as_str()
                    .is_some_and(|reason| reason != "stop")
                {
                    return Err(ApiError::invalid(
                        "Vision API did not finish the action response",
                    ));
                }
                let decision: Decision = serde_json::from_str(&reply.raw)
                    .map_err(|e| ApiError::invalid(e.to_string()))?;
                reply.action = decision
                    .batch()
                    .map_err(|e| ApiError::invalid(e.to_string()))?;
                reply.decision = Some(decision);
            }
            mode => {
                if matches!(mode, PromptMode::Reasoning(_)) {
                    let context = &value["reasoning_context"];
                    if !context["history"].is_array() {
                        return Err(ApiError::transport(
                            "Lumine response has no reasoning_context.history",
                            false,
                        ));
                    }
                    reply.history = Some(context.clone());
                }
                let (thought, batch) = action::parse_lumine(&reply.raw)
                    .map_err(|e| ApiError::invalid(e.to_string()))?;
                reply.reasoned = !thought.is_empty()
                    || reply
                        .raw
                        .split_once("<|action_start|>")
                        .is_some_and(|(prefix, _)| prefix.contains("<|thought_start|>"));
                reply.thought = thought;
                reply.action = Some(batch);
            }
        }
        Ok(reply)
    }

    pub async fn complete_agent(
        &self,
        prompt: &str,
        user: Value,
        stop: &Stop,
    ) -> std::result::Result<AgentReply, ApiError> {
        let started = Instant::now();
        let payload = json!({"model": self.model, "stream": false,
            "messages": [{"role":"system", "content":prompt}, user],
            "response_format": {"type":"json_schema", "json_schema":{
                "name":"game_turn", "strict":true, "schema":agent::decision_schema()
            }}
        });
        let (request_id, _, bytes) = self
            .request(Method::POST, self.endpoint.clone(), Some(&payload), stop)
            .await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| ApiError::transport(error.to_string(), true))?;
        if value["choices"][0]["finish_reason"]
            .as_str()
            .is_some_and(|reason| reason != "stop")
        {
            return Err(ApiError::invalid("Vision API did not finish the game turn"));
        }
        let turn: Turn = serde_json::from_str(&response_text(&value)?)
            .map_err(|error| ApiError::invalid(error.to_string()))?;
        let schedule = turn
            .schedule()
            .map_err(|error| ApiError::invalid(error.to_string()))?;
        Ok(AgentReply {
            request_id,
            turn,
            schedule,
            latency: started.elapsed(),
            usage: value["usage"].clone(),
        })
    }

    async fn request(
        &self,
        method: Method,
        endpoint: Url,
        body: Option<&Value>,
        stop: &Stop,
    ) -> std::result::Result<(String, Option<String>, Vec<u8>), ApiError> {
        let request_id = uuid::Uuid::new_v4().simple().to_string();
        let mut request = self
            .client
            .request(method, endpoint)
            .header("X-Evaluation-Request-Id", &request_id);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let send = async {
            let response = request.send().await.map_err(network_error)?;
            let status = response.status();
            let timing = response
                .headers()
                .get("X-Evaluation-Timing")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let bytes = response.bytes().await.map_err(network_error)?;
            if !status.is_success() {
                let body = String::from_utf8_lossy(&bytes);
                let retry = status.is_server_error()
                    || matches!(status.as_u16(), 408 | 429)
                    || (status == StatusCode::CONFLICT
                        && body.to_ascii_lowercase().contains("slot is busy"));
                let mut summary = body.chars().take(500).collect::<String>();
                if let Some(key) = &self.key {
                    summary = summary.replace(key, "[redacted]");
                }
                return Err(ApiError::transport(
                    format!("Model API HTTP {status}: {summary}"),
                    retry,
                ));
            }
            Ok((request_id, timing, bytes.to_vec()))
        };
        tokio::select! {
            biased;
            _ = stop.wait() => Err(ApiError { stopped: true, ..ApiError::transport(Stopped.to_string(), false) }),
            result = send => result,
        }
    }
}

fn network_error(error: reqwest::Error) -> ApiError {
    let retry = !error.is_builder();
    ApiError::transport(error.without_url().to_string(), retry)
}

fn response_text(value: &Value) -> std::result::Result<String, ApiError> {
    let content = &value["choices"][0]["message"]["content"];
    let text = if let Some(text) = content.as_str() {
        text.to_owned()
    } else if let Some(parts) = content.as_array() {
        parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect()
    } else {
        String::new()
    };
    if text.trim().is_empty() {
        Err(ApiError::invalid("The model returned an empty action"))
    } else {
        Ok(text)
    }
}

fn loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) => address.is_loopback(),
        Ok(std::net::IpAddr::V6(address)) => {
            address.is_loopback() || address.to_ipv4_mapped().is_some_and(|a| a.is_loopback())
        }
        Err(_) => host.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
    }
}

pub fn encode_frame(image: &DynamicImage, max_size: (u32, u32)) -> Result<String> {
    let (width, height) = (image.width(), image.height());
    ensure!(width > 0 && height > 0, "Empty screenshot");
    let resized;
    let source = if width > max_size.0 || height > max_size.1 {
        resized = image.resize(
            max_size.0,
            max_size.1,
            image::imageops::FilterType::Triangle,
        );
        &resized
    } else {
        image
    };
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95).encode_image(source)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(jpeg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[tokio::test]
    async fn vision_agent_posts_its_context_and_validates_the_returned_schedule() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "POST /v1/chat/completions HTTP/1.1");
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("Content-Length")
                {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["response_format"]["json_schema"]["name"], "game_turn");
            assert_eq!(
                body["messages"][1]["content"][2]["image_url"]["url"],
                "data:image/jpeg;base64,frame"
            );
            let decision = json!({"next_goal":"Approach the door","milestone":"","complete":false,
                "actions":[{"keys":["W"],"dx":0,"dy":0,"ticks":3}]})
            .to_string();
            let response =
                json!({"choices":[{"finish_reason":"stop","message":{"content":decision}}],
                "usage":{"total_tokens":89}})
                .to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        });
        let backend = Backend {
            client: Client::builder()
                .timeout(Duration::from_secs(3))
                .no_proxy()
                .build()
                .unwrap(),
            endpoint: Url::parse(&url).unwrap(),
            model: "fixture".into(),
            key: None,
            max_tokens: 512,
            mode: PromptMode::Vision,
        };
        let reply = backend
            .complete_agent(
                "Open the door",
                agent::Session::default().user_message(
                    "frame",
                    Instant::now(),
                    &[],
                    agent::DEFAULT_HISTORY_IMAGES,
                ),
                &Stop::default(),
            )
            .await
            .unwrap();
        assert_eq!(reply.turn.next_goal, "Approach the door");
        assert_eq!(reply.schedule.len(), 3);
        assert_eq!(reply.usage["total_tokens"], 89);
        worker.join().unwrap();
    }

    #[test]
    fn endpoint_normalization() {
        let root = "https://host.test/proxy";
        for suffix in ["", "/", "/v1", "/v1/chat/completions/"] {
            assert_eq!(
                normalize_endpoint(&format!("{root}{suffix}"))
                    .unwrap()
                    .as_str(),
                "https://host.test/proxy/v1/chat/completions"
            );
        }
        for url in [
            "http://user:password@host",
            "http://host:0",
            "https://host/?secret=x",
            "file:///path",
        ] {
            assert!(normalize_endpoint(url).is_err(), "{url}");
        }
    }

    #[test]
    fn jpeg_keeps_aspect_ratio_and_does_not_upscale() {
        let image = DynamicImage::new_rgb8(400, 200);
        for (size, expected) in [((200, 200), (200, 100)), ((800, 800), (400, 200))] {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encode_frame(&image, size).unwrap())
                .unwrap();
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), expected);
        }
    }
}
