use anyhow::{anyhow, Result};
use serde::Serialize;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};
use voice_core::{
    pcm_to_bytes, read_frame, write_frame, Committer, Vad, VadConfig, WorkerEvent, WorkerRequest,
};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutEvent {
    State { value: String, asr: String, translator: String },
    Tail { text: String, start: f64, revision: u64 },
    Commit { id: u64, source: String, translation: String, start: f64, end: f64, tail: String },
    Level { rms: f32 },
    Error { code: String, message: String },
}

#[derive(Clone)]
pub struct ModelStatus {
    pub path: PathBuf,
    pub files_ready: bool,
    pub loaded: bool,
    pub error: Option<String>,
}

pub struct Pipeline {
    asr: Option<Worker>,
    llm: Option<Worker>,
    assistant: Option<Worker>,
    asr_status: ModelStatus,
    llm_status: ModelStatus,
    assistant_status: ModelStatus,
    vad: Vad,
    committer: Committer,
    source_language: String,
    target_language: String,
    translate: bool,
    clock: f64,
    last_level: f64,
    revision: u64,
    next_request: u64,
    translation_retry_at: Option<Instant>,
    translation_error_reported: bool,
    commit_error_reported: bool,
    language_lock: LanguageLock,
    /// From the app: the meeting title and terms from its slides, so course words are heard right.
    topic: String,
    /// The end of what was said so far. Each phrase is recognised with the sentence before it.
    recent: String,
    repeated_finals: RepeatedFinals,
    /// When interim passes run. Each one re-reads the growing phrase, so on a slow PC they are
    /// most of the speech model's work (Phase 0 findings).
    interim: Interim,
    /// Wall time at which this session's audio would have started if every chunk since the engine
    /// last waited for audio arrived live. Behind = now - this - audio heard. It is set again
    /// whenever the engine had to wait for the next chunk, so a pause doesn't count as being behind.
    session_started: Option<Instant>,
    /// When the previous chunk finished processing.
    last_returned: Option<Instant>,
}

/// `NOMI_INTERIM`: `skip-busy` (the default: skip an interim pass while the engine is more than a
/// second behind live audio), `all` (run every one, even when that leaves the text further and
/// further behind) or `off` (finished phrases only).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Interim {
    All,
    SkipBusy,
    Off,
}

impl Interim {
    pub fn from_env() -> Self {
        Self::parse(&std::env::var("NOMI_INTERIM").unwrap_or_default())
    }

    fn parse(value: &str) -> Self {
        match value.trim() {
            "all" => Self::All,
            "off" => Self::Off,
            _ => Self::SkipBusy,
        }
    }
}

/// Seconds behind live audio after which `skip-busy` stops interim passes.
const BEHIND_LIMIT: f64 = 1.0;
/// A wait this long before the next chunk means none were queued: the engine is caught up.
/// Queued chunks follow each other within a millisecond or two.
const CAUGHT_UP_GAP: Duration = Duration::from_millis(30);

/// The same short line coming back phrase after phrase. Up to `ALLOWED` in a row are kept.
#[derive(Default)]
struct RepeatedFinals {
    last: String,
    count: usize,
}

impl RepeatedFinals {
    const ALLOWED: usize = 3;
    /// Lines longer than this are real sentences even when said twice.
    const SHORT_CHARS: usize = 24;

    /// Records a finished phrase; true when it is one repeat too many and should be dropped.
    fn observe(&mut self, text: &str) -> bool {
        let key: String = text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
        if key.is_empty() {
            return false;
        }
        if key == self.last && key.chars().count() <= Self::SHORT_CHARS {
            self.count += 1;
        } else {
            self.last = key;
            self.count = 1;
        }
        self.count > Self::ALLOWED
    }
}

/// Characters of earlier text given to the speech model with each phrase.
const RECENT_CHARS: usize = 200;

/// With Auto, the language a class is in, once enough longer phrases agree. A 1-2 s phrase from an
/// accented speaker is too little to tell the language, and the model then invents text in another
/// one (Malay in an English class). After the lock, phrases may still switch between Chinese and
/// English, so short asides in either survive, and a phrase in any other language is transcribed
/// again in the class language. Forcing short phrases into the class language instead turned real
/// Chinese asides into invented English.
#[derive(Default)]
struct LanguageLock {
    votes: Vec<String>,
    locked: Option<String>,
}

impl LanguageLock {
    /// Phrases at least this long say which language the class is in.
    const VOTING_SECONDS: f64 = 2.0;
    /// Chinese and English mix freely in class, whatever the locked language.
    const MIXED: [&'static str; 2] = ["Chinese", "English"];

    fn vote(&mut self, language: &str) {
        if self.locked.is_some() || language.is_empty() {
            return;
        }
        self.votes.push(language.to_string());
        if self.votes.len() > 6 {
            self.votes.remove(0);
        }
        let agreeing = self.votes.iter().filter(|vote| *vote == language).count();
        if agreeing >= 3 && agreeing * 10 >= self.votes.len() * 6 {
            self.locked = Some(language.to_string());
        }
    }

    /// Whether a detected language is kept, or the phrase is transcribed again in the class language.
    fn accepts(&self, named: Option<&str>) -> bool {
        match (&self.locked, named) {
            (Some(locked), Some(named)) => named == locked || Self::MIXED.contains(&named),
            _ => true,
        }
    }
}

impl Pipeline {
    pub fn start(asr_path: PathBuf, llm_path: PathBuf, source_language: &str, target_language: &str) -> Result<Self> {
        let asr_status = inspect(&asr_path, &["config.json", "model.safetensors", "tokenizer.json"]);
        let llm_status = inspect(&llm_path, &["config.json", "model.safetensors", "tokenizer.json"]);
        let assistant_status = llm_status.clone();
        let mut pipeline = Self {
            asr: None,
            llm: None,
            assistant: None,
            asr_status,
            llm_status,
            assistant_status,
            vad: Vad::new(VadConfig::default()),
            committer: Committer::new(source_language),
            source_language: source_language.to_string(),
            target_language: target_language.to_string(),
            translate: wants_translation(target_language),
            clock: 0.0,
            last_level: 0.0,
            revision: 0,
            next_request: 1,
            translation_retry_at: None,
            translation_error_reported: false,
            commit_error_reported: false,
            language_lock: LanguageLock::default(),
            topic: String::new(),
            recent: String::new(),
            repeated_finals: RepeatedFinals::default(),
            interim: Interim::from_env(),
            session_started: None,
            last_returned: None,
        };
        if pipeline.asr_status.files_ready {
            if let Err(error) = pipeline.load_asr() {
                pipeline.asr_status.error = Some(error.to_string());
            }
        }
        if pipeline.translate && pipeline.llm_status.files_ready {
            if let Err(error) = pipeline.load_llm() {
                pipeline.llm_status.error = Some(error.to_string());
            }
        }
        Ok(pipeline)
    }

    pub fn configure(&mut self, source_language: &str, target_language: &str) {
        self.source_language = source_language.to_string();
        self.target_language = target_language.to_string();
        self.translate = wants_translation(target_language);
        self.vad = Vad::new(VadConfig::default());
        self.committer = Committer::new(source_language);
        self.clock = 0.0;
        self.session_started = None;
        self.last_returned = None;
        self.last_level = 0.0;
        self.revision = 0;
        self.translation_retry_at = None;
        self.translation_error_reported = false;
        self.commit_error_reported = false;
        self.language_lock = LanguageLock::default();
        self.recent.clear();
        self.repeated_finals = RepeatedFinals::default();
    }

    /// The meeting title and course terms for this recording; cleared by passing "".
    pub fn set_topic(&mut self, topic: &str) {
        self.topic = topic.trim().chars().take(400).collect();
    }

    fn context(&self) -> String {
        let mut parts = Vec::new();
        if !self.topic.is_empty() {
            parts.push(self.topic.clone());
        }
        if !self.recent.is_empty() {
            parts.push(self.recent.clone());
        }
        parts.join("\n")
    }

    fn remember(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        // Auto has no fixed spacing rule; words in Latin script get a space, Chinese does not.
        let latin = |c: Option<char>| c.is_some_and(|c| c.is_ascii());
        if latin(self.recent.chars().last()) && latin(text.chars().next()) {
            self.recent.push(' ');
        }
        self.recent.push_str(text);
        let extra = self.recent.chars().count().saturating_sub(RECENT_CHARS);
        if extra > 0 {
            self.recent = self.recent.chars().skip(extra).collect();
        }
    }

    pub fn load_asr(&mut self) -> Result<()> {
        if self.asr.is_some() {
            return Ok(());
        }
        if !self.asr_status.files_ready {
            return Err(anyhow!("识别模型文件不完整：{}", self.asr_status.path.display()));
        }
        self.asr = Some(Worker::spawn("asr-worker", &self.asr_status.path)?);
        self.asr_status.loaded = true;
        self.asr_status.error = None;
        Ok(())
    }

    pub fn unload_asr(&mut self) {
        self.asr = None;
        self.asr_status.loaded = false;
    }

    pub fn load_llm(&mut self) -> Result<()> {
        if self.llm.is_some() {
            return Ok(());
        }
        if !self.llm_status.files_ready {
            return Err(anyhow!("翻译模型文件不完整：{}", self.llm_status.path.display()));
        }
        self.llm = Some(Worker::spawn("llm-worker", &self.llm_status.path)?);
        self.llm_status.loaded = true;
        self.llm_status.error = None;
        Ok(())
    }

    pub fn unload_llm(&mut self) {
        self.llm = None;
        self.llm_status.loaded = false;
    }

    pub fn select_model(&mut self, role: &str, path: PathBuf) -> Result<()> {
        let status = inspect(&path, &["config.json", "model.safetensors", "tokenizer.json"]);
        if !status.files_ready {
            return Err(anyhow!("模型文件不完整：{}", path.display()));
        }
        let config: serde_json::Value = if is_gguf(&path) {
            serde_json::json!({ "model_type": "gguf" })
        } else {
            serde_json::from_slice(&std::fs::read(path.join("config.json"))?)?
        };
        if role == "assistant" {
            if !matches!(config["model_type"].as_str(), Some("qwen3" | "qwen3_5" | "gguf")) {
                return Err(anyhow!("当前大模型架构不受支持"));
            }
            let previous = self.assistant_status();
            self.assistant = None;
            self.assistant_status = status;
            if let Err(error) = self.load_assistant() {
                let was_loaded = previous.loaded;
                self.assistant_status = ModelStatus { loaded: false, ..previous };
                if was_loaded {
                    if let Err(rollback) = self.load_assistant() {
                        self.assistant_status.error = Some(rollback.to_string());
                    }
                }
                return Err(error);
            }
            return Ok(());
        }
        let expected = match role {
            "asr" => "qwen3_asr",
            "translator" => "qwen3_5",
            _ => return Err(anyhow!("未知的模型类型")),
        };
        // A GGUF file names its architecture inside; the worker checks it when loading.
        let named = config.get("model_type").and_then(|value| value.as_str());
        if named != Some(expected) && named != Some("gguf") {
            return Err(anyhow!("当前引擎不支持这个模型架构"));
        }
        let previous = if role == "asr" {
            let previous = self.asr_status.clone();
            self.unload_asr();
            self.asr_status = status;
            previous
        } else {
            let previous = self.llm_status.clone();
            if path == self.assistant_status.path {
                self.assistant = None;
                self.assistant_status.loaded = false;
            }
            self.unload_llm();
            self.llm_status = status;
            previous
        };
        let result = if role == "asr" { self.load_asr() } else { self.load_llm() };
        if let Err(error) = result {
            let was_loaded = previous.loaded;
            if role == "asr" {
                self.asr_status = ModelStatus { loaded: false, ..previous };
                if was_loaded {
                    if let Err(rollback) = self.load_asr() {
                        self.asr_status.error = Some(rollback.to_string());
                    }
                }
            } else {
                self.llm_status = ModelStatus { loaded: false, ..previous };
                if was_loaded {
                    if let Err(rollback) = self.load_llm() {
                        self.llm_status.error = Some(rollback.to_string());
                    }
                }
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn configure_assistant(&mut self, path: PathBuf) {
        self.assistant = None;
        self.assistant_status = inspect(&path, &["config.json", "model.safetensors", "tokenizer.json"]);
    }

    fn assistant_status(&self) -> ModelStatus {
        ModelStatus { loaded: self.assistant.is_some() || self.assistant_status.loaded, ..self.assistant_status.clone() }
    }

    /// Starts the chat model's own worker. Selecting a model runs this so a model
    /// that fails to load is rejected right away.
    fn load_assistant(&mut self) -> Result<()> {
        if self.assistant.is_none() {
            self.assistant = Some(Worker::spawn_assistant(&self.assistant_status.path)?);
        }
        self.assistant_status.loaded = true;
        self.assistant_status.error = None;
        Ok(())
    }

    /// Hands the chat worker to the caller, who generates without holding the
    /// pipeline lock so live audio keeps flowing. Chat always has its own worker,
    /// even for the translation model, because translation must never wait on it.
    /// `Ok(None)` means none is running yet and the caller spawns one outside the lock.
    pub fn checkout_assistant(&mut self) -> Result<(Option<Worker>, PathBuf, u64)> {
        if !self.assistant_status.files_ready {
            return Err(anyhow!("聊天模型文件不完整：{}", self.assistant_status.path.display()));
        }
        let id = self.next_request;
        self.next_request += 1;
        Ok((self.assistant.take(), self.assistant_status.path.clone(), id))
    }

    /// Takes the worker back after a reply. One idle worker is kept; an extra one (from replies
    /// that ran side by side) or one for a model switched meanwhile is handed back to be shut
    /// down once the pipeline lock is released, so live transcription does not wait on it.
    #[must_use]
    pub fn checkin_assistant(&mut self, worker: Worker, path: &Path) -> Option<Worker> {
        if self.assistant.is_none() && self.assistant_status.path == path && self.assistant_status.files_ready {
            self.assistant = Some(worker);
            self.assistant_status.loaded = true;
            self.assistant_status.error = None;
            return None;
        }
        Some(worker)
    }

    pub fn unload_path(&mut self, path: &Path) {
        if self.asr_status.path == path {
            self.unload_asr();
            self.asr_status.files_ready = false;
            self.asr_status.error = None;
        }
        if self.llm_status.path == path {
            self.unload_llm();
            self.llm_status.files_ready = false;
            self.llm_status.error = None;
        }
        if self.assistant_status.path == path {
            self.assistant = None;
            self.assistant_status.loaded = false;
            self.assistant_status.files_ready = false;
            self.assistant_status.error = None;
        }
    }

    pub fn asr_label(&self) -> &'static str {
        if self.asr_status.loaded {
            "ready"
        } else if self.asr_status.files_ready {
            "error"
        } else {
            "missing"
        }
    }

    pub fn translator_label(&self) -> &'static str {
        if !self.translate {
            "off"
        } else if self.llm_status.loaded {
            "ready"
        } else if self.llm_status.files_ready {
            "error"
        } else {
            "missing"
        }
    }

    pub fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "asr": model_json(&self.asr_status),
            "translator": model_json(&self.llm_status),
            "assistant": model_json(&self.assistant_status()),
        })
    }

    pub fn push_audio(&mut self, samples: &[f32]) -> Vec<OutEvent> {
        let mut events = Vec::new();
        let now = Instant::now();
        // Chunks that queued up while the engine was busy arrive back to back. A gap means the
        // engine waited for this one, so it is caught up: this chunk was spoken just now.
        let waited = self.last_returned.map_or(true, |at| now.duration_since(at) >= CAUGHT_UP_GAP);
        if waited {
            let heard = Duration::from_secs_f64(self.clock + samples.len() as f64 / 16_000.0);
            self.session_started = Some(now.checked_sub(heard).unwrap_or(now));
        }
        let before = self.clock;
        self.clock += samples.len() as f64 / 16_000.0;
        if (self.clock / 30.0).floor() > (before / 30.0).floor() {
            // One line per 30 s of audio, so a quiet room or a stalled gate shows up in engine.log.
            let db = |value: f32| 20.0 * value.max(1e-6).log10();
            let (start, _) = self.vad.thresholds();
            eprintln!(
                "audio {:.0}s: background {:.0} dB, speech gate {:.0} dB, phrases sent {}",
                self.clock, db(self.vad.noise_floor()), db(start), self.next_request
            );
        }
        if self.clock - self.last_level >= 0.05 {
            self.last_level = self.clock;
            events.push(OutEvent::Level { rms: rms(samples) });
        }
        let segments = self.vad.push(samples);
        events.extend(self.consume(segments));
        self.last_returned = Some(Instant::now());
        events
    }

    pub fn finish(&mut self) -> Vec<OutEvent> {
        let mut segments = Vec::new();
        if let Some(segment) = self.vad.finish() {
            segments.push(segment);
        }
        let mut events = self.consume(segments);
        self.committer.request_flush();
        self.translation_retry_at = None;
        events.extend(self.drain_commits());
        events
    }

    pub fn poll_clock(&mut self) -> Vec<OutEvent> {
        self.drain_commits()
    }

    fn consume(&mut self, segments: Vec<voice_core::VadOutput>) -> Vec<OutEvent> {
        let mut events = Vec::new();
        if segments.is_empty() {
            return self.drain_commits();
        }
        for segment in segments {
            if self.asr.is_none() {
                events.push(OutEvent::Error {
                    code: "asr_missing".into(),
                    message: format!("找不到识别模型：{}", self.asr_status.path.display()),
                });
                continue;
            }
            if !segment.is_final && self.skips_interim() {
                continue;
            }
            let response = self.transcribe(&segment);
            let text = match response {
                // A noise burst that opened the gate comes back empty or as stock filler; drop it.
                // A model stuck in a loop writes one word hundreds of times; keep it once.
                Ok(WorkerEvent::Transcript { text, .. }) => {
                    let text = voice_core::collapse_repeats(&text);
                    let seconds = segment.samples.len() as f64 / 16_000.0;
                    if is_noise_transcript(&text) || more_than_spoken(&text, seconds) { String::new() } else { text }
                }
                Ok(WorkerEvent::Failed { message, .. }) => {
                    events.push(OutEvent::Error { code: "asr_failed".into(), message });
                    continue;
                }
                Ok(other) => {
                    events.push(OutEvent::Error { code: "asr_failed".into(), message: format!("{other:?}") });
                    continue;
                }
                Err(error) => {
                    events.push(OutEvent::Error { code: "asr_failed".into(), message: error.to_string() });
                    continue;
                }
            };
            // Idle is decided from the previous chunk's clock. Refreshing it first
            // would hide a fragment that has already been sitting for 9 seconds.
            events.extend(self.drain_commits());
            if segment.is_final {
                // Noise between sentences can come back as the same short line phrase after phrase
                // ("Okay." "Okay." "Okay."); after a few in a row the rest are dropped.
                let text = if self.repeated_finals.observe(&text) { String::new() } else { text };
                self.remember(&text);
                self.committer.observe(segment.burst_id, &text, segment.start, segment.end, segment.is_final, segment.hit_limit);
            } else {
                self.committer.observe(segment.burst_id, &text, segment.start, segment.end, segment.is_final, segment.hit_limit);
            }
            self.revision += 1;
            events.push(OutEvent::Tail {
                text: self.committer.tail(),
                start: segment.start,
                revision: self.revision,
            });
            events.extend(self.drain_commits());
        }
        events
    }

    /// True when this interim pass should not run: interim text is off, or the engine is behind
    /// live audio. A finished phrase always runs, so no text is lost; the grey line updates less.
    fn skips_interim(&self) -> bool {
        match self.interim {
            Interim::All => false,
            Interim::Off => true,
            Interim::SkipBusy => self.behind_seconds() > BEHIND_LIMIT,
        }
    }

    /// How far processing lags the audio. Negative when audio arrives faster than live (replay).
    fn behind_seconds(&self) -> f64 {
        self.session_started.map_or(0.0, |started| started.elapsed().as_secs_f64() - self.clock)
    }

    /// One phrase to text. With Auto, the language lock picks what to ask for and catches a phrase
    /// the model put in an unrelated language.
    fn transcribe(&mut self, segment: &voice_core::VadOutput) -> Result<WorkerEvent> {
        let audio = pcm_to_bytes(&boost(&segment.samples));
        let seconds = segment.samples.len() as f64 / 16_000.0;
        let fixed = voice_core::asr_language(&self.source_language);
        let auto = fixed == "auto";
        let mut response = self.request_transcript(&fixed, &audio)?;
        if auto {
            if let WorkerEvent::Transcript { language: named, .. } = &response {
                let named = named.clone();
                if !self.language_lock.accepts(named.as_deref()) {
                    let locked = self.language_lock.locked.clone().unwrap_or_default();
                    response = self.request_transcript(&locked, &audio)?;
                } else if segment.is_final && seconds >= LanguageLock::VOTING_SECONDS {
                    self.language_lock.vote(named.as_deref().unwrap_or_default());
                }
            }
        }
        Ok(response)
    }

    fn request_transcript(&mut self, language: &str, audio: &[u8]) -> Result<WorkerEvent> {
        let id = self.next_request;
        self.next_request += 1;
        let request = WorkerRequest::Transcribe { id, language: language.to_string(), context: self.context() };
        self.asr.as_mut().ok_or_else(|| anyhow!("识别模型没有加载"))?.request(request, audio)
    }

    fn drain_commits(&mut self) -> Vec<OutEvent> {
        let mut events = Vec::new();
        loop {
            if self.committer.pending_draft().is_some()
                && self.translation_retry_at.is_some_and(|at| Instant::now() < at)
            {
                break;
            }
            let Some(mut draft) = self.committer.pending_draft().or_else(|| self.committer.poll(Instant::now())) else {
                break;
            };
            // A loop can also build up across phrases inside one line.
            draft.source = voice_core::collapse_repeats(&draft.source);
            let translation = if self.translate {
                match self.translate_draft(&draft.source) {
                    Ok(text) => {
                        self.translation_retry_at = None;
                        self.translation_error_reported = false;
                        text
                    }
                    Err(message) => {
                        // One attempt per drain. The draft stays pending and is tried again
                        // a second later, instead of committing the source with an empty translation.
                        self.translation_retry_at = Some(Instant::now() + Duration::from_secs(1));
                        if !self.translation_error_reported {
                            self.translation_error_reported = true;
                            events.push(OutEvent::Error { code: "translator_failed".into(), message });
                        }
                        break;
                    }
                }
            } else {
                String::new()
            };
            match self.committer.finish_pending(draft.id) {
                Ok(tail) => {
                    self.commit_error_reported = false;
                    events.push(OutEvent::Commit {
                        id: draft.id,
                        source: draft.source,
                        translation,
                        start: draft.start,
                        end: draft.end,
                        tail,
                    })
                }
                Err(message) => {
                    if !self.commit_error_reported {
                        self.commit_error_reported = true;
                        events.push(OutEvent::Error { code: "commit_failed".into(), message });
                    }
                    break;
                }
            }
        }
        events
    }

    fn translate_draft(&mut self, source: &str) -> Result<String, String> {
        let Some(llm) = self.llm.as_mut() else {
            return Err("翻译模型没有加载".into());
        };
        let id = self.next_request;
        self.next_request += 1;
        match llm.request(
            WorkerRequest::Translate {
                id,
                text: source.to_string(),
                target_language: self.target_language.clone(),
            },
            &[],
        ) {
            Ok(WorkerEvent::Result { text, .. }) => Ok(text),
            Ok(WorkerEvent::Failed { message, .. }) => Err(message),
            Err(error) => Err(error.to_string()),
            Ok(other) => Err(format!("{other:?}")),
        }
    }
}

fn wants_translation(target_language: &str) -> bool {
    !matches!(target_language, "none" | "off" | "")
}

fn model_json(status: &ModelStatus) -> serde_json::Value {
    serde_json::json!({
        "path": status.path,
        "files": if status.files_ready { "complete" } else { "missing" },
        "loaded": status.loaded,
        "memoryBytes": null,
        "error": status.error,
    })
}

fn inspect(path: &Path, required: &[&str]) -> ModelStatus {
    // The Windows workers read one GGUF file instead of an MLX folder.
    if is_gguf(path) {
        return ModelStatus { path: path.to_path_buf(), files_ready: nonempty_file(path), loaded: false, error: None };
    }
    ModelStatus {
        path: path.to_path_buf(),
        files_ready: required.iter().filter(|name| **name != "model.safetensors" && **name != "tokenizer.json")
            .all(|name| nonempty_file(&path.join(name))) && tokenizer_ready(path) && weights_ready(path),
        loaded: false,
        error: None,
    }
}

fn is_gguf(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
}

fn nonempty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn tokenizer_ready(path: &Path) -> bool {
    if nonempty_file(&path.join("tokenizer.json")) {
        return true;
    }
    let config = std::fs::read(path.join("config.json")).ok()
        .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok());
    config.as_ref().and_then(|value| value.get("model_type")).and_then(|value| value.as_str()) == Some("qwen3_asr")
        && nonempty_file(&path.join("vocab.json")) && nonempty_file(&path.join("merges.txt"))
}

fn weights_ready(path: &Path) -> bool {
    let index = path.join("model.safetensors.index.json");
    if index.is_file() {
        let files = std::fs::read(index).ok()
            .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok());
        return files.as_ref().and_then(|value| value.get("weight_map"))
            .and_then(|value| value.as_object()).is_some_and(|weights| {
                !weights.is_empty() && weights.values().all(|value| {
                    value.as_str().is_some_and(|name| {
                        !name.contains('/') && !name.contains('\\') && nonempty_file(&path.join(name))
                    })
                })
            });
    }
    nonempty_file(&path.join("model.safetensors"))
}

/// More words than anyone can say in this much audio. On a short scrap of noise the model can copy
/// the previous sentence out of its context ("…fifty-two percent is visible" again, from 0.5 s).
/// Allows 3 words plus 6 a second, with a Chinese or Japanese character counting as two thirds of
/// a word, which fast speakers stay under.
fn more_than_spoken(text: &str, seconds: f64) -> bool {
    let mut words = 0.0;
    let mut in_word = false;
    for c in text.chars() {
        let cjk = matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff);
        if cjk {
            words += 2.0 / 3.0;
            in_word = false;
        } else if c.is_alphanumeric() {
            if !in_word {
                words += 1.0;
            }
            in_word = true;
        } else if c != '\'' && c != '-' {
            in_word = false;
        }
    }
    words > 3.0 + 6.0 * seconds
}

/// What speech models write for a burst of room noise: nothing readable, or stock video filler.
/// Real short replies ("Yes.", "对。") are kept.
fn is_noise_transcript(text: &str) -> bool {
    let folded: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    let words = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() {
        return true;
    }
    const FILLER: &[&str] = &[
        "thank you", "thanks", "thank you for watching", "thanks for watching", "thank you very much",
        "please subscribe", "subscribe", "you", "bye", "bye bye",
        "谢谢", "谢谢观看", "谢谢大家", "感谢观看", "请不吝点赞 订阅 转发 打赏支持明镜与点点栏目",
        "字幕由amaraorg社区提供", "中文字幕", "ご視聴ありがとうございました", "시청해 주셔서 감사합니다",
    ];
    FILLER.contains(&words.as_str()) || words.starts_with("字幕") || words.contains("amaraorg")
}

#[cfg(test)]
mod interim_tests {
    use super::Interim;

    #[test]
    fn interim_mode_reads_the_setting() {
        assert_eq!(Interim::parse(""), Interim::SkipBusy);
        assert_eq!(Interim::parse("all"), Interim::All);
        assert_eq!(Interim::parse("skip-busy"), Interim::SkipBusy);
        assert_eq!(Interim::parse("off"), Interim::Off);
    }
}

#[cfg(test)]
mod noise_transcript_tests {
    use super::is_noise_transcript;

    #[test]
    fn filler_and_empty_results_are_dropped() {
        for text in ["", "  ", "...", "。", "Thank you.", "Thanks for watching!", "谢谢观看。", "字幕由Amara.org社区提供"] {
            assert!(is_noise_transcript(text), "{text:?} should be dropped");
        }
    }

    #[test]
    fn the_same_short_line_phrase_after_phrase_is_dropped_after_three() {
        let mut finals = super::RepeatedFinals::default();
        let dropped: Vec<bool> = ["Okay.", "okay", "Okay.", "Okay.", "Okay!", "So today we start."]
            .iter()
            .map(|text| finals.observe(text))
            .collect();
        assert_eq!(dropped, [false, false, false, true, true, false]);
        let long = "Can you tell me what the summary was about?";
        assert!((0..6).all(|_| !finals.observe(long)), "a full sentence said again is kept");
    }

    #[test]
    fn a_sentence_from_half_a_second_is_the_model_copying_its_context() {
        use super::more_than_spoken;
        assert!(more_than_spoken("now this time only fifty-two percent is visible", 0.47));
        assert!(!more_than_spoken("Okay, so.", 0.47));
        assert!(!more_than_spoken("If I apply the filter, look at the top here. Then you can see that you still have ninety-eight vertices.", 4.5));
        assert!(!more_than_spoken("我们今天讲注意力机制，它决定了模型在生成每一个词的时候看哪里。", 4.0), "fast Chinese, 7.5 characters a second");
        assert!(more_than_spoken("我们今天讲注意力机制，它决定了模型在生成每一个词的时候看哪里。", 1.0));
    }

    #[test]
    fn real_short_speech_is_kept() {
        for text in ["Yes.", "对。", "Okay, let's start.", "Thank you for the question, that's a good one."] {
            assert!(!is_noise_transcript(text), "{text:?} should be kept");
        }
    }
}

/// Raises a quiet phrase toward a normal speaking level before recognition, at most +18 dB
/// and never past the clipping point. Loud phrases pass through unchanged. Only the copy sent
/// to the speech model is changed; the recording on disk keeps the original level.
fn boost(samples: &[f32]) -> Vec<f32> {
    const TARGET_RMS: f32 = 0.08;
    const MAX_GAIN: f32 = 8.0;
    let level = rms(samples);
    let peak = samples.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    if level <= 0.0 || peak <= 0.0 {
        return samples.to_vec();
    }
    let gain = (TARGET_RMS / level).clamp(1.0, MAX_GAIN).min(0.95 / peak).max(1.0);
    if gain <= 1.01 {
        return samples.to_vec();
    }
    samples.iter().map(|sample| sample * gain).collect()
}

#[cfg(test)]
mod language_lock_tests {
    use super::LanguageLock;

    #[test]
    fn three_agreeing_phrases_lock_the_class_language() {
        let mut lock = LanguageLock::default();
        lock.vote("English");
        lock.vote("Chinese");
        lock.vote("English");
        assert_eq!(lock.locked, None);
        lock.vote("English");
        assert_eq!(lock.locked.as_deref(), Some("English"));
    }

    #[test]
    fn after_the_lock_chinese_and_english_mix_but_other_languages_are_redone() {
        let mut lock = LanguageLock::default();
        assert!(lock.accepts(Some("Malay")), "nothing is locked yet");
        for _ in 0..3 {
            lock.vote("English");
        }
        assert!(lock.accepts(Some("English")));
        assert!(lock.accepts(Some("Chinese")), "a Chinese aside in an English class is kept");
        assert!(!lock.accepts(Some("Malay")));
        assert!(lock.accepts(None));
    }
}

#[cfg(test)]
mod boost_tests {
    use super::{boost, rms};

    #[test]
    fn quiet_speech_is_raised_and_loud_speech_is_not() {
        let quiet: Vec<f32> = (0..1600).map(|i| 0.01 * (i as f32 * 0.1).sin()).collect();
        let raised = boost(&quiet);
        assert!(rms(&raised) > rms(&quiet) * 7.0);
        let loud: Vec<f32> = (0..1600).map(|i| 0.3 * (i as f32 * 0.1).sin()).collect();
        assert_eq!(boost(&loud), loud);
    }

    #[test]
    fn a_boost_never_clips() {
        let mut quiet: Vec<f32> = vec![0.005; 1600];
        quiet[10] = 0.5;
        assert!(boost(&quiet).iter().all(|sample| sample.abs() <= 0.95 + 1e-6));
    }
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

pub struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl Worker {
    fn spawn(name: &str, model: &Path) -> Result<Self> {
        let binary = worker_binary(name)?;
        let mut child = Command::new(binary)
            .arg("--model")
            .arg(model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("{name} 没有标准输入"))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("{name} 没有标准输出"))?);
        let mut worker = Self { child, stdin, stdout };
        match read_frame(&mut worker.stdout) {
            Ok((header, _)) => match serde_json::from_slice::<WorkerEvent>(&header)? {
                WorkerEvent::Ready => Ok(worker),
                WorkerEvent::LoadError { message } => Err(anyhow!(message)),
                other => Err(anyhow!("{name} 的第一帧不是就绪：{other:?}")),
            },
            Err(error) => Err(anyhow!("{name} 在就绪前退出：{error}")),
        }
    }

    pub fn spawn_assistant(model: &Path) -> Result<Self> {
        Self::spawn("llm-worker", model)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Streams one chat reply from this worker.
    pub fn generate(&mut self, id: u64, system: String, prompt: String, max_tokens: usize, on_text: &mut dyn FnMut(&str)) -> Result<String> {
        write_frame(
            &mut self.stdin,
            &WorkerRequest::Generate { id, system, prompt, max_tokens: max_tokens.clamp(1, 4096) },
            &[],
        )?;
        loop {
            let (header, _) = read_frame(&mut self.stdout)?;
            match serde_json::from_slice::<WorkerEvent>(&header)? {
                WorkerEvent::Token { text, .. } => on_text(&text),
                WorkerEvent::Result { text, .. } => {
                    on_text(&text);
                    return Ok(text);
                }
                WorkerEvent::Failed { message, .. } => return Err(anyhow!(message)),
                other => return Err(anyhow!("大模型返回了无效结果：{other:?}")),
            }
        }
    }

    fn request(&mut self, request: WorkerRequest, payload: &[u8]) -> Result<WorkerEvent> {
        write_frame(&mut self.stdin, &request, payload)?;
        let (header, _) = read_frame(&mut self.stdout)?;
        Ok(serde_json::from_slice(&header)?)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = write_frame(&mut self.stdin, &WorkerRequest::Shutdown, &[]);
        let _ = self.child.wait();
    }
}

fn worker_binary(name: &str) -> Result<PathBuf> {
    if let Ok(path) = std::env::var(format!("{}_BIN", name.replace('-', "_").to_uppercase())) {
        return Ok(PathBuf::from(path));
    }
    let sibling = std::env::current_exe()?.parent().unwrap_or(Path::new(".")).join(name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(anyhow!("找不到 {name}，它应该和 moxin-engine 放在同一个目录"))
}

pub fn read_wav(path: &Path) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<std::result::Result<Vec<_>, _>>()?,
        hound::SampleFormat::Int => reader
            .samples::<i32>()
            .map(|sample| sample.map(|sample| sample as f32 / 2f32.powi(spec.bits_per_sample.min(31) as i32 - 1)))
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };
    let mono = if spec.channels <= 1 {
        samples
    } else {
        samples.chunks(spec.channels as usize).map(|frame| frame.iter().sum::<f32>() / frame.len() as f32).collect()
    };
    Ok(resample(mono, spec.sample_rate, 16_000))
}

fn resample(samples: Vec<f32>, from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.is_empty() {
        return samples;
    }
    let ratio = from as f64 / to as f64;
    let output_len = (samples.len() as f64 / ratio) as usize;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * ratio;
            let left = position.floor() as usize;
            let right = (left + 1).min(samples.len() - 1);
            let mix = (position - left as f64) as f32;
            samples[left] * (1.0 - mix) + samples[right] * mix
        })
        .collect()
}
