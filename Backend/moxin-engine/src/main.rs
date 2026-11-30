mod pipeline;

use anyhow::{anyhow, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use pipeline::{read_wav, OutEvent, Pipeline, Worker};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
struct App {
    token: String,
    pipeline: Arc<Mutex<Pipeline>>,
    busy: Arc<Mutex<Busy>>,
}

/// Replies that may run at once. Each has its own worker process, so separate chats answer
/// side by side; the cap keeps memory in check. The app starts at most three chats at once,
/// which leaves room for a demo page or a background job.
const MAX_REPLIES: usize = 4;

/// What the engine is doing. A recording and chat replies may run together;
/// switching or unloading a model waits until all are idle.
#[derive(Default)]
struct Busy {
    recording: bool,
    replies: usize,
    model: bool,
    /// The chat workers answering right now, by reply id, so a recording can lower their
    /// priority and Stop reaches only its own reply.
    reply_pids: HashMap<String, u32>,
}

#[derive(Clone, Copy)]
enum Job {
    Recording,
    Assistant,
    Model,
}

impl Busy {
    fn claim(&mut self, job: Job) -> bool {
        let free = match job {
            Job::Recording => !self.recording && !self.model,
            Job::Assistant => self.replies < MAX_REPLIES && !self.model,
            Job::Model => !self.recording && self.replies == 0 && !self.model,
        };
        if free {
            match job {
                Job::Recording => self.recording = true,
                Job::Assistant => self.replies += 1,
                Job::Model => self.model = true,
            }
        }
        free
    }

    fn release(&mut self, job: Job) {
        match job {
            Job::Recording => self.recording = false,
            Job::Assistant => self.replies = self.replies.saturating_sub(1),
            Job::Model => self.model = false,
        }
    }

    fn reply_pids(&self) -> Vec<u32> {
        self.reply_pids.values().copied().collect()
    }
}

/// Releases a job when its request ends, including when the work panics.
struct Release(Arc<Mutex<Busy>>, Job);

impl Drop for Release {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.0.lock() {
            busy.release(self.1);
        }
    }
}

#[derive(Deserialize, Default)]
struct CancelRequest {
    reply_id: Option<String>,
}

/// Stops a chat reply: the one named by `reply_id`, or all of them. The worker ends at its next
/// token and returns what it wrote.
async fn cancel_assistant(State(app): State<App>, headers: HeaderMap, body: axum::body::Bytes) -> axum::response::Response {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let request: CancelRequest = serde_json::from_slice(&body).unwrap_or_default();
    let pids = {
        let busy = app.busy.lock().expect("busy");
        match request.reply_id {
            Some(id) => busy.reply_pids.get(&id).copied().into_iter().collect(),
            None => busy.reply_pids(),
        }
    };
    for pid in pids {
        cancel_reply(pid);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(unix)]
fn cancel_reply(pid: u32) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGUSR1);
    }
}

/// Windows has no SIGUSR1. The worker watches a cancel file named after its pid.
#[cfg(not(unix))]
fn cancel_reply(pid: u32) {
    let _ = std::fs::write(std::env::temp_dir().join(format!("nomi-cancel-{pid}")), b"");
}

/// Live transcription comes first. During a recording the chat worker runs in the
/// background priority band, which lowers its CPU and disk priority.
#[cfg(target_os = "macos")]
fn set_background(pid: u32, background: bool) {
    let value = if background { libc::PRIO_DARWIN_BG } else { 0 };
    unsafe {
        libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, value);
    }
}

#[cfg(not(target_os = "macos"))]
fn set_background(_pid: u32, _background: bool) {}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|arg| arg == "--managed-by-app") {
        manage_app_lifetime()?;
    }
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .init();

    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("replay-wav") => replay_wav(args.collect()),
        _ => serve().await,
    }
}

// The app owns stdin's write end. EOF also covers an app crash or forced quit.
// Use a private process group so only this engine and its workers are terminated.
#[cfg(unix)]
fn manage_app_lifetime() -> Result<()> {
    if unsafe { libc::setpgid(0, 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    std::thread::spawn(|| {
        let mut buffer = [0u8; 64];
        loop {
            match io::stdin().read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {},
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        unsafe { libc::kill(0, libc::SIGTERM); }
    });
    Ok(())
}

// On Windows the app puts the engine in a job object that ends it and its workers with the app.
// EOF on stdin still ends the engine; each worker then sees EOF on its own stdin and exits.
#[cfg(not(unix))]
fn manage_app_lifetime() -> Result<()> {
    std::thread::spawn(|| {
        let mut buffer = [0u8; 64];
        loop {
            match io::stdin().read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {},
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        std::process::exit(0);
    });
    Ok(())
}

fn replay_wav(args: Vec<String>) -> Result<()> {
    let input = args.first().cloned().ok_or_else(|| anyhow!("用法：moxin-engine replay-wav 文件.wav --out 输出.jsonl"))?;
    let output = flag(&args, "--out").ok_or_else(|| anyhow!("replay-wav 需要 --out"))?;
    let source = flag(&args, "--source-language").unwrap_or_else(|| "zh".into());
    let target = flag(&args, "--target-language").unwrap_or_else(|| "en".into());
    let asr = model_path(flag(&args, "--asr-model"), "qwen3-asr-1.7b");
    let llm = model_path(flag(&args, "--llm-model"), "Qwen3.5-2B-MLX-4bit");
    let mut pipeline = Pipeline::start(asr, llm, &source, &target)?;
    pipeline.set_topic(&flag(&args, "--context").unwrap_or_default());
    let mut file = std::fs::File::create(output)?;
    write_event(&mut file, &state_event(&pipeline, "loading"))?;
    if pipeline.asr_label() != "ready" {
        write_event(
            &mut file,
            &OutEvent::Error {
                code: "asr_missing".into(),
                message: "识别模型没有加载".into(),
            },
        )?;
        return Err(anyhow!("asr_missing"));
    }
    let samples = read_wav(Path::new(&input))?;
    write_event(&mut file, &state_event(&pipeline, "listening"))?;
    let started = Instant::now();
    let mut latencies_ms = Vec::new();
    // --live feeds the audio at the speed it was spoken, as the microphone does, and reports how
    // long after the words were said each line and each grey preview reached the screen.
    let live = args.iter().any(|arg| arg == "--live");
    let mut live_lags = Vec::new();
    let mut preview_lags = Vec::new();
    let mut fed = 0.0_f64;
    for chunk in samples.chunks(1600) {
        if live {
            let due = started + Duration::from_secs_f64(fed);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        fed += chunk.len() as f64 / 16_000.0;
        let chunk_started = Instant::now();
        for event in pipeline.push_audio(chunk) {
            if let OutEvent::Commit { id, end, .. } = &event {
                let latency_ms = chunk_started.elapsed().as_millis();
                latencies_ms.push(latency_ms);
                if live {
                    let lag = started.elapsed().as_secs_f64() - end;
                    live_lags.push(lag);
                    eprintln!("commit id={id} audio_end={end:.2} shown_after_s={lag:.2}");
                } else {
                    eprintln!("commit id={id} audio_end={end:.2} latency_ms={latency_ms}");
                }
            }
            if live && matches!(event, OutEvent::Tail { .. }) {
                preview_lags.push(started.elapsed().as_secs_f64() - fed);
            }
            write_event(&mut file, &event)?;
        }
    }
    if live {
        let summary = |name: &str, values: &mut Vec<f64>| {
            if values.is_empty() {
                return;
            }
            values.sort_by(f64::total_cmp);
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            let p90 = values[((values.len() - 1) as f64 * 0.9).round() as usize];
            eprintln!("{name} count={} mean_s={mean:.2} p90_s={p90:.2} max_s={:.2}", values.len(), values[values.len() - 1]);
        };
        summary("live_commit_lag", &mut live_lags);
        summary("live_preview_lag", &mut preview_lags);
        eprintln!("live_behind_at_end_s={:.2}", started.elapsed().as_secs_f64() - fed);
    }
    write_event(&mut file, &state_event(&pipeline, "stopping"))?;
    let finish_started = Instant::now();
    for event in pipeline.finish() {
        if let OutEvent::Commit { id, end, .. } = &event {
            let latency_ms = finish_started.elapsed().as_millis();
            latencies_ms.push(latency_ms);
            eprintln!("commit id={id} audio_end={end:.2} latency_ms={latency_ms}");
        }
        write_event(&mut file, &event)?;
    }
    write_event(&mut file, &state_event(&pipeline, "idle"))?;
    let audio_secs = samples.len() as f64 / 16_000.0;
    let wall_secs = started.elapsed().as_secs_f64();
    let (p50, p95) = percentiles_ms(&latencies_ms);
    eprintln!(
        "latency_summary commits={} p50_ms={p50} p95_ms={p95} audio_secs={audio_secs:.1} wall_secs={wall_secs:.1}",
        latencies_ms.len()
    );
    Ok(())
}

fn percentiles_ms(values: &[u128]) -> (u128, u128) {
    if values.is_empty() {
        return (0, 0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let pick = |fraction: f64| sorted[((sorted.len() - 1) as f64 * fraction).round() as usize];
    (pick(0.50), pick(0.95))
}

fn write_event(file: &mut impl Write, event: &OutEvent) -> Result<()> {
    writeln!(file, "{}", serde_json::to_string(event)?)?;
    Ok(())
}

fn state_event(pipeline: &Pipeline, value: &str) -> OutEvent {
    OutEvent::State {
        value: value.into(),
        asr: pipeline.asr_label().into(),
        translator: pipeline.translator_label().into(),
    }
}

async fn serve() -> Result<()> {
    let port = flag_from_env("--port").unwrap_or_else(|| "0".into()).parse::<u16>()?;
    let asr = model_path(flag_from_env("--asr-model"), "qwen3-asr-1.7b");
    let llm = model_path(flag_from_env("--llm-model"), "Qwen3.5-2B-MLX-4bit");
    let mut pipeline = Pipeline::start(asr, llm, "zh", "en")?;
    pipeline.configure_assistant(model_path(flag_from_env("--assistant-model"), "Qwen3.5-2B-MLX-4bit"));
    let token = random_token();
    let app = App {
        token: token.clone(),
        pipeline: Arc::new(Mutex::new(pipeline)),
        busy: Arc::new(Mutex::new(Busy::default())),
    };
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let bound = listener.local_addr()?.port();
    println!("{}", serde_json::json!({ "port": bound, "token": token }));
    io::stdout().flush()?;
    let router = Router::new()
        .route("/health", get(health))
        .route("/v1/status", get(status))
        .route("/v1/session", get(session))
        .route("/v1/models/asr/load", post(load_asr))
        .route("/v1/models/asr/unload", post(unload_asr))
        .route("/v1/models/llm/load", post(load_llm))
        .route("/v1/models/llm/unload", post(unload_llm))
        .route("/v1/models/select", post(select_model))
        .route("/v1/models/unload-path", post(unload_path))
        .route("/v1/assistant/generate", post(generate_assistant))
        .route("/v1/assistant/cancel", post(cancel_assistant))
        .with_state(app);
    axum::serve(listener, router).await?;
    Ok(())
}

async fn health(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    (StatusCode::OK, "ok").into_response()
}

async fn status(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let body = app.pipeline.lock().expect("pipeline").status_json();
    axum::Json(body).into_response()
}

async fn load_asr(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    model_action(app, headers, |pipeline| pipeline.load_asr()).await
}

async fn unload_asr(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    model_action(app, headers, |pipeline| {
        pipeline.unload_asr();
        Ok(())
    })
    .await
}

async fn load_llm(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    model_action(app, headers, |pipeline| pipeline.load_llm()).await
}

async fn unload_llm(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    model_action(app, headers, |pipeline| {
        pipeline.unload_llm();
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
struct ModelSelection {
    role: String,
    path: PathBuf,
}

async fn select_model(State(app): State<App>, headers: HeaderMap, axum::Json(selection): axum::Json<ModelSelection>) -> impl IntoResponse {
    exclusive_model_action(app, headers, move |pipeline| {
        pipeline.select_model(&selection.role, selection.path)?;
        Ok(pipeline.status_json())
    }).await
}

#[derive(Deserialize)]
struct ModelPath { path: PathBuf }

async fn unload_path(State(app): State<App>, headers: HeaderMap, axum::Json(model): axum::Json<ModelPath>) -> impl IntoResponse {
    exclusive_model_action(app, headers, move |pipeline| {
        pipeline.unload_path(&model.path);
        Ok(pipeline.status_json())
    }).await
}

#[derive(Deserialize)]
struct AssistantRequest { system: String, prompt: String, max_tokens: usize, reply_id: Option<String> }

async fn generate_assistant(State(app): State<App>, headers: HeaderMap, axum::Json(request): axum::Json<AssistantRequest>) -> axum::response::Response {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !app.busy.lock().expect("busy").claim(Job::Assistant) {
        return (StatusCode::CONFLICT, "同时回答的对话太多，或本地模型正在切换，请稍后再试").into_response();
    }
    let reply_id = request.reply_id.clone().unwrap_or_else(random_token);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let busy = app.busy.clone();
    let pipeline = app.pipeline.clone();
    tokio::task::spawn_blocking(move || {
        let _release = Release(busy.clone(), Job::Assistant);
        let send = |value: serde_json::Value| {
            let _ = tx.send(format!("data: {value}\n\n"));
        };
        let outcome = (|| -> Result<String> {
            // The pipeline lock is only held to hand the worker over and back,
            // so audio from a recording keeps being transcribed during the reply.
            let (worker, path, id) = pipeline.lock().expect("pipeline").checkout_assistant()?;
            let mut worker = match worker {
                Some(worker) => worker,
                None => Worker::spawn_assistant(&path)?,
            };
            let pid = worker.pid();
            {
                let mut state = busy.lock().expect("busy");
                state.reply_pids.insert(reply_id.clone(), pid);
                set_background(pid, state.recording);
            }
            let mut stopped = false;
            let result = worker.generate(id, request.system, request.prompt, request.max_tokens, &mut |text| {
                if text.is_empty() {
                    return;
                }
                let line = format!("data: {}\n\n", serde_json::json!({ "text": text }));
                // The app went away (Stop, or a newer question): end the reply instead of finishing it unseen.
                if tx.send(line).is_err() && !stopped {
                    stopped = true;
                    cancel_reply(pid);
                }
            });
            busy.lock().expect("busy").reply_pids.remove(&reply_id);
            set_background(pid, false);
            // A worker that failed mid-reply may be out of step; start a fresh one next time.
            if result.is_ok() {
                let spare = pipeline.lock().expect("pipeline").checkin_assistant(worker, &path);
                drop(spare);
            }
            result
        })();
        match outcome {
            Ok(text) => send(serde_json::json!({ "done": true, "text": text })),
            Err(error) => send(serde_json::json!({ "error": error.to_string() })),
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        let next = rx.recv().await?;
        Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(next)), rx))
    });
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn exclusive_model_action(app: App, headers: HeaderMap, action: impl FnOnce(&mut Pipeline) -> Result<serde_json::Value> + Send + 'static) -> axum::response::Response {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !app.busy.lock().expect("busy").claim(Job::Model) {
        return (StatusCode::CONFLICT, "录制或其他本地模型操作正在进行，请稍后再试").into_response();
    }
    let busy = app.busy.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _release = Release(busy, Job::Model);
        let mut pipeline = app.pipeline.lock().expect("pipeline");
        action(&mut pipeline)
    }).await;
    match result {
        Ok(Ok(status)) => axum::Json(status).into_response(),
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn model_action(app: App, headers: HeaderMap, action: impl FnOnce(&mut Pipeline) -> Result<()> + Send + 'static) -> impl IntoResponse {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let result = tokio::task::spawn_blocking(move || {
        let mut pipeline = app.pipeline.lock().expect("pipeline");
        action(&mut pipeline)
    })
    .await;
    match result {
        Ok(Ok(())) => StatusCode::OK.into_response(),
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn session(State(app): State<App>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> impl IntoResponse {
    if !authorized(&headers, &app.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !app.busy.lock().expect("busy").claim(Job::Recording) {
        return StatusCode::CONFLICT.into_response();
    }
    upgrade.on_upgrade(move |socket| handle_session(socket, app)).into_response()
}

async fn handle_session(mut socket: WebSocket, app: App) {
    let _release = Release(app.busy.clone(), Job::Recording);
    let replies = app.busy.lock().expect("busy").reply_pids();
    for pid in replies {
        set_background(pid, true);
    }
    let mut started = false;
    loop {
        let incoming = if started {
            match tokio::time::timeout(std::time::Duration::from_secs(1), socket.recv()).await {
                Ok(message) => message,
                Err(_) => {
                    let pipeline = app.pipeline.clone();
                    let events = tokio::task::spawn_blocking(move || pipeline.lock().expect("pipeline").poll_clock())
                        .await
                        .unwrap_or_default();
                    for event in events {
                        send_json(&mut socket, &event).await;
                    }
                    continue;
                }
            }
        } else {
            socket.recv().await
        };
        let Some(message) = incoming else { break };
        let message = match message {
            Ok(message) => message,
            Err(_) => break,
        };
        match message {
            Message::Text(text) => {
                let value: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(error) => {
                        send_json(&mut socket, &OutEvent::Error { code: "bad_message".into(), message: error.to_string() }).await;
                        continue;
                    }
                };
                match value.get("type").and_then(|item| item.as_str()) {
                    Some("start") => {
                        let source = value.get("sourceLanguage").and_then(|item| item.as_str()).unwrap_or("zh");
                        let target = value.get("targetLanguage").and_then(|item| item.as_str()).unwrap_or("en");
                        let (event, ready) = {
                            let mut pipeline = app.pipeline.lock().expect("pipeline");
                            pipeline.configure(source, target);
                            // The meeting title and course terms, so the speech model hears course words right.
                            pipeline.set_topic(value.get("context").and_then(|item| item.as_str()).unwrap_or(""));
                            let ready = pipeline.asr_label() == "ready";
                            let event = if ready {
                                state_event(&pipeline, "listening")
                            } else {
                                OutEvent::Error {
                                    code: "asr_missing".into(),
                                    message: "识别模型没有加载".into(),
                                }
                            };
                            (event, ready)
                        };
                        send_json(&mut socket, &event).await;
                        started = ready;
                        if !ready {
                            break;
                        }
                    }
                    // Terms from the meeting's slides, sent once the app has read them.
                    Some("topic") => {
                        let topic = value.get("context").and_then(|item| item.as_str()).unwrap_or("").to_string();
                        app.pipeline.lock().expect("pipeline").set_topic(&topic);
                    }
                    Some("stop") => {
                        send_json(&mut socket, &{
                            let pipeline = app.pipeline.lock().expect("pipeline");
                            state_event(&pipeline, "stopping")
                        })
                        .await;
                        let pipeline = app.pipeline.clone();
                        let events = tokio::task::spawn_blocking(move || pipeline.lock().expect("pipeline").finish())
                            .await
                            .unwrap_or_default();
                        for event in events {
                            send_json(&mut socket, &event).await;
                        }
                        let idle = {
                            let pipeline = app.pipeline.lock().expect("pipeline");
                            state_event(&pipeline, "idle")
                        };
                        send_json(&mut socket, &idle).await;
                        break;
                    }
                    _ => {}
                }
            }
            Message::Binary(bytes) if started => {
                let samples = voice_core::pcm_from_bytes(&bytes);
                let pipeline = app.pipeline.clone();
                let events = tokio::task::spawn_blocking(move || pipeline.lock().expect("pipeline").push_audio(&samples))
                    .await
                    .unwrap_or_default();
                for event in events {
                    send_json(&mut socket, &event).await;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    // Read the pid into a local first. As the function's last expression, a guard taken in the
    // `if let` would outlive `_release`, whose drop locks `busy` again: a self-deadlock that froze
    // every later request, so the next recording hung on "Preparing".
    let replies = app.busy.lock().expect("busy").reply_pids();
    for pid in replies {
        set_background(pid, false);
    }
}

async fn send_json(socket: &mut WebSocket, event: &OutEvent) {
    if let Ok(text) = serde_json::to_string(event) {
        let _ = socket.send(Message::Text(text)).await;
    }
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {token}"))
}

fn model_path(explicit: Option<String>, folder: &str) -> PathBuf {
    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".OminiX/models").join(folder)
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|arg| arg == name).and_then(|index| args.get(index + 1)).cloned().or_else(|| {
        args.iter().find_map(|arg| arg.strip_prefix(&format!("{name}=")).map(str::to_string))
    })
}

fn flag_from_env(name: &str) -> Option<String> {
    flag(&std::env::args().skip(1).collect::<Vec<_>>(), name)
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = file.read_exact(&mut bytes);
    } else {
        // No /dev/urandom (Windows): RandomState is seeded from the system's random source.
        use std::hash::{BuildHasher, Hasher};
        for half in bytes.chunks_mut(8) {
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
            half.copy_from_slice(&hasher.finish().to_le_bytes());
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::{Busy, Job, MAX_REPLIES};

    #[test]
    fn chat_replies_and_a_recording_run_together() {
        let mut busy = Busy::default();
        assert!(busy.claim(Job::Recording));
        for _ in 0..MAX_REPLIES {
            assert!(busy.claim(Job::Assistant), "separate chats answer side by side");
        }
        assert!(!busy.claim(Job::Assistant), "replies are capped");
        assert!(!busy.claim(Job::Recording), "only one recording at a time");
        assert!(!busy.claim(Job::Model), "models stay put while anything runs");
        busy.release(Job::Recording);
        for _ in 0..MAX_REPLIES - 1 {
            busy.release(Job::Assistant);
        }
        assert!(!busy.claim(Job::Model), "one reply still running");
        busy.release(Job::Assistant);
        assert!(busy.claim(Job::Model));
        assert!(!busy.claim(Job::Recording), "a model change blocks a new recording");
        assert!(!busy.claim(Job::Assistant), "a model change blocks a new reply");
    }
}
