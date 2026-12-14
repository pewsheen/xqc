use crate::error::{CoreError, CoreResult};
use crate::spellcaster::{NormalizedPrompt, normalize_prompt};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use uuid::Uuid;
use xqcode_proto::VoiceCaptureStatus;

#[async_trait]
pub trait SttProvider: Send + Sync {
    fn name(&self) -> &str;
    async fn is_available(&self) -> bool;
    async fn transcribe_file(&self, audio_path: &Path) -> CoreResult<String>;
}

#[derive(Debug, Clone, Default)]
pub struct WhisperCliStt {
    binary_override: Option<PathBuf>,
    model_path: Option<PathBuf>,
    language: Option<String>,
}

impl WhisperCliStt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary_override = Some(binary.into());
        self
    }

    pub fn with_model(mut self, model_path: impl Into<PathBuf>) -> Self {
        self.model_path = Some(model_path.into());
        self
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    pub fn resolve_binary(&self) -> Option<PathBuf> {
        if let Some(ref bin) = self.binary_override {
            return is_executable_file(bin).then(|| bin.clone());
        }
        find_in_path("whisper-cli").or_else(|| find_in_path("whisper"))
    }

    /// Resolves the GGML model file for `whisper-cli`, checking:
    /// 1. Explicit `model_path` configured via `with_model(...)`
    /// 2. `WHISPER_MODEL_PATH` environment variable (file or directory)
    /// 3. `~/.cache/whisper`, `/opt/homebrew/share/whisper-cpp`, `~/Library/Application Support/whisper`
    pub fn resolve_model(&self) -> Option<PathBuf> {
        if let Some(ref model) = self.model_path {
            return model.is_file().then(|| model.clone());
        }
        if let Some(env_val) = std::env::var_os("WHISPER_MODEL_PATH") {
            let env_path = PathBuf::from(env_val);
            if env_path.is_file() {
                return Some(env_path);
            }
            if env_path.is_dir()
                && let Some(found) = discover_ggml_model_in_dir(&env_path)
            {
                return Some(found);
            }
        }
        let mut search_dirs = Vec::new();
        if let Some(home) = dirs::home_dir() {
            search_dirs.push(home.join(".cache").join("whisper"));
            search_dirs.push(
                home.join("Library")
                    .join("Application Support")
                    .join("whisper"),
            );
        }
        search_dirs.push(PathBuf::from("/opt/homebrew/share/whisper-cpp"));
        resolve_model_in_dirs(&search_dirs)
    }
}

fn resolve_model_in_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        if let Some(found) = discover_ggml_model_in_dir(dir) {
            return Some(found);
        }
    }
    None
}

fn discover_ggml_model_in_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    const PREFERRED: &[&str] = &[
        "ggml-base.en.bin",
        "ggml-base.bin",
        "ggml-small.en.bin",
        "ggml-small.bin",
        "ggml-tiny.en.bin",
        "ggml-tiny.bin",
        "ggml-medium.en.bin",
        "ggml-medium.bin",
        "ggml-large-v3-turbo.bin",
        "ggml-large-v3.bin",
    ];
    for name in PREFERRED {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let entries = std::fs::read_dir(dir).ok()?;
    let mut ggml_bins = Vec::new();
    let mut other_bins = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with("ggml-") && name.ends_with(".bin") {
            ggml_bins.push(path);
        } else if name.ends_with(".bin") {
            other_bins.push(path);
        }
    }
    ggml_bins.sort();
    if let Some(first) = ggml_bins.into_iter().next() {
        return Some(first);
    }
    other_bins.sort();
    other_bins.into_iter().next()
}

#[async_trait]
impl SttProvider for WhisperCliStt {
    fn name(&self) -> &str {
        "whisper-cli"
    }

    async fn is_available(&self) -> bool {
        self.resolve_binary().is_some()
    }

    async fn transcribe_file(&self, audio_path: &Path) -> CoreResult<String> {
        let canonical_audio = tokio::fs::canonicalize(audio_path).await.map_err(|_| {
            CoreError::NotFound(format!("audio file not found: {}", audio_path.display()))
        })?;
        if !canonical_audio.is_file() {
            return Err(CoreError::NotFound(format!(
                "audio file not found: {}",
                audio_path.display()
            )));
        }

        let Some(binary) = self.resolve_binary() else {
            return Err(CoreError::SttUnavailable(
                "neither `whisper-cli` nor `whisper` was found on PATH".to_string(),
            ));
        };

        let bin_name = binary
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if bin_name.contains("whisper-cli") {
            let mut cmd = Command::new(&binary);
            cmd.arg("-f").arg(&canonical_audio).arg("--no-timestamps");
            if let Some(model) = self.resolve_model() {
                cmd.arg("-m").arg(model);
            }
            if let Some(ref lang) = self.language {
                cmd.arg("-l").arg(lang);
            }
            let out = cmd.output().await?;
            if !out.status.success() {
                return Err(CoreError::SttFailed(
                    String::from_utf8_lossy(&out.stderr).trim().to_string(),
                ));
            }
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }

        // OpenAI `whisper` Python CLI writes `<stem>.txt` into `--output_dir`.
        let tmp_dir = create_private_temp_dir("xqcode-whisper").await?;

        let mut cmd = Command::new(&binary);
        cmd.arg(&canonical_audio)
            .arg("--output_format")
            .arg("txt")
            .arg("--output_dir")
            .arg(&tmp_dir);
        if let Some(ref lang) = self.language {
            cmd.arg("--language").arg(lang);
        }
        let out = cmd.output().await;

        let transcript = match out {
            Ok(out) if out.status.success() => {
                let stem = canonical_audio
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("audio");
                let txt_path = tmp_dir.join(format!("{stem}.txt"));
                let result = match tokio::fs::read_to_string(&txt_path).await {
                    Ok(txt) => txt.trim().to_string(),
                    Err(_) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
                };
                Ok(result)
            }
            Ok(out) => Err(CoreError::SttFailed(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            )),
            Err(e) => Err(CoreError::Io(e)),
        };

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        transcript
    }
}

#[derive(Debug, Clone)]
pub struct MockSttProvider {
    transcript: String,
    available: bool,
}

impl MockSttProvider {
    pub fn new(transcript: impl Into<String>) -> Self {
        Self {
            transcript: transcript.into(),
            available: true,
        }
    }

    pub fn unavailable() -> Self {
        Self {
            transcript: String::new(),
            available: false,
        }
    }
}

#[async_trait]
impl SttProvider for MockSttProvider {
    fn name(&self) -> &str {
        "mock-stt"
    }

    async fn is_available(&self) -> bool {
        self.available
    }

    async fn transcribe_file(&self, _audio_path: &Path) -> CoreResult<String> {
        if !self.available {
            return Err(CoreError::SttUnavailable(
                "mock STT provider marked unavailable".to_string(),
            ));
        }
        Ok(self.transcript.clone())
    }
}

pub struct VoicePipeline {
    provider: Arc<dyn SttProvider>,
}

impl VoicePipeline {
    pub fn new(provider: Arc<dyn SttProvider>) -> Self {
        Self { provider }
    }

    pub fn with_default_whisper() -> Self {
        Self {
            provider: Arc::new(WhisperCliStt::new()),
        }
    }

    pub fn provider(&self) -> &dyn SttProvider {
        self.provider.as_ref()
    }

    pub async fn transcribe_and_normalize(
        &self,
        audio_path: impl AsRef<Path>,
    ) -> CoreResult<NormalizedPrompt> {
        let raw = self.provider.transcribe_file(audio_path.as_ref()).await?;
        Ok(normalize_prompt(&raw))
    }

    pub async fn transcribe_bytes_and_normalize(
        &self,
        audio_bytes: &[u8],
        extension: &str,
    ) -> CoreResult<NormalizedPrompt> {
        let safe_ext = sanitize_audio_extension(extension);
        let tmp_dir = create_private_temp_dir("xqcode-audio").await?;
        let tmp_file = tmp_dir.join(format!("clip.{safe_ext}"));
        tokio::fs::write(&tmp_file, audio_bytes).await?;

        let result = self.transcribe_and_normalize(&tmp_file).await;
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        result
    }

    /// Stops an active recording, transcribes + normalizes it, and deletes the temporary WAV file.
    pub async fn stop_and_transcribe(
        &self,
        recorder: &dyn AudioRecorder,
    ) -> CoreResult<NormalizedPrompt> {
        let wav_path = recorder.stop_recording().await?;
        let result = self.transcribe_and_normalize(&wav_path).await;
        cleanup_recording_path(&wav_path);
        result
    }
}

// ---------------------------------------------------------------------------
// On-Device Live Audio Capture (`AudioRecorder`)
// ---------------------------------------------------------------------------

const VOICE_REC_TEMP_PREFIX: &str = "xqcode-voice-rec";

#[async_trait]
pub trait AudioRecorder: Send + Sync {
    fn backend_name(&self) -> &str;
    fn is_available(&self) -> bool;
    fn is_recording(&self) -> bool;
    fn duration_ms(&self) -> u64;

    fn status(&self, stt_provider: &str, stt_available: bool) -> VoiceCaptureStatus {
        VoiceCaptureStatus {
            recording: self.is_recording(),
            backend: self.backend_name().to_string(),
            stt_provider: stt_provider.to_string(),
            stt_available,
            duration_ms: self.duration_ms(),
        }
    }

    async fn start_recording(&self) -> CoreResult<()>;
    async fn stop_recording(&self) -> CoreResult<PathBuf>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecorderBackend {
    Rec(PathBuf),
    Sox(PathBuf),
    Ffmpeg(PathBuf),
    #[cfg(target_os = "linux")]
    Arecord(PathBuf),
}

impl RecorderBackend {
    fn name(&self) -> &'static str {
        match self {
            Self::Rec(_) => "sox/rec",
            Self::Sox(_) => "sox",
            Self::Ffmpeg(_) => "ffmpeg",
            #[cfg(target_os = "linux")]
            Self::Arecord(_) => "arecord",
        }
    }

    fn detect_in_path_env(path_var: &std::ffi::OsStr) -> Option<Self> {
        if let Some(p) = find_in_path_env("rec", path_var) {
            return Some(Self::Rec(p));
        }
        if let Some(p) = find_in_path_env("sox", path_var) {
            return Some(Self::Sox(p));
        }
        if let Some(p) = find_in_path_env("ffmpeg", path_var) {
            return Some(Self::Ffmpeg(p));
        }
        #[cfg(target_os = "linux")]
        if let Some(p) = find_in_path_env("arecord", path_var) {
            return Some(Self::Arecord(p));
        }
        None
    }

    fn detect() -> Option<Self> {
        let path_var = std::env::var_os("PATH")?;
        Self::detect_in_path_env(&path_var)
    }

    fn build_command(&self, wav_path: &Path) -> Command {
        match self {
            Self::Rec(bin) => {
                let mut cmd = Command::new(bin);
                cmd.args(["-q", "-r", "16000", "-c", "1", "-b", "16", "-t", "wav"])
                    .arg(wav_path);
                cmd
            }
            Self::Sox(bin) => {
                let mut cmd = Command::new(bin);
                cmd.args([
                    "-q", "-d", "-r", "16000", "-c", "1", "-b", "16", "-t", "wav",
                ])
                .arg(wav_path);
                cmd
            }
            Self::Ffmpeg(bin) => {
                let mut cmd = Command::new(bin);
                cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
                #[cfg(target_os = "macos")]
                {
                    cmd.args(["-f", "avfoundation", "-i", ":0"]);
                }
                #[cfg(target_os = "linux")]
                {
                    cmd.args(["-f", "pulse", "-i", "default"]);
                }
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                {
                    cmd.args(["-f", "dshow", "-i", "audio=default"]);
                }
                cmd.args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
                    .arg(wav_path);
                cmd
            }
            #[cfg(target_os = "linux")]
            Self::Arecord(bin) => {
                let mut cmd = Command::new(bin);
                cmd.args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "wav"])
                    .arg(wav_path);
                cmd
            }
        }
    }
}

struct ActiveRecording {
    child: Child,
    wav_path: PathBuf,
}

/// System microphone audio recorder backed by `rec`/`sox`, `ffmpeg`, or `arecord`.
pub struct SystemAudioRecorder {
    backend: Option<RecorderBackend>,
    active: tokio::sync::Mutex<Option<ActiveRecording>>,
    started_at: parking_lot::Mutex<Option<Instant>>,
}

impl Default for SystemAudioRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemAudioRecorder {
    pub fn new() -> Self {
        Self {
            backend: RecorderBackend::detect(),
            active: tokio::sync::Mutex::new(None),
            started_at: parking_lot::Mutex::new(None),
        }
    }

    /// Creates a `SystemAudioRecorder` resolving capture binaries strictly from `path_env`.
    pub fn from_path_env(path_env: &std::ffi::OsStr) -> Self {
        Self {
            backend: RecorderBackend::detect_in_path_env(path_env),
            active: tokio::sync::Mutex::new(None),
            started_at: parking_lot::Mutex::new(None),
        }
    }
}

#[async_trait]
impl AudioRecorder for SystemAudioRecorder {
    fn backend_name(&self) -> &str {
        self.backend.as_ref().map_or("none", RecorderBackend::name)
    }

    fn is_available(&self) -> bool {
        self.backend.is_some()
    }

    fn is_recording(&self) -> bool {
        self.started_at.lock().is_some()
    }

    fn duration_ms(&self) -> u64 {
        self.started_at
            .lock()
            .map_or(0, |t| t.elapsed().as_millis() as u64)
    }

    async fn start_recording(&self) -> CoreResult<()> {
        let Some(ref backend) = self.backend else {
            return Err(CoreError::SttUnavailable(
                "No audio capture backend found (install `sox` or `ffmpeg`)".to_string(),
            ));
        };

        let mut active = self.active.lock().await;
        if active.is_some() {
            return Err(CoreError::InvalidInput(
                "voice capture is already in progress".to_string(),
            ));
        }

        let tmp_dir = create_private_temp_dir(VOICE_REC_TEMP_PREFIX).await?;
        let wav_path = tmp_dir.join("capture.wav");

        let mut cmd = backend.build_command(&wav_path);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
                return Err(CoreError::Io(err));
            }
        };

        *self.started_at.lock() = Some(Instant::now());
        *active = Some(ActiveRecording { child, wav_path });
        Ok(())
    }

    async fn stop_recording(&self) -> CoreResult<PathBuf> {
        let mut recording = {
            let mut active = self.active.lock().await;
            *self.started_at.lock() = None;
            active.take()
        }
        .ok_or_else(|| CoreError::InvalidInput("no active voice capture to stop".to_string()))?;

        // Send SIGINT first so sox/rec/ffmpeg/arecord flush and finalize the WAV RIFF header.
        if let Some(pid) = recording.child.id() {
            send_unix_signal(pid, "-INT").await;
        }

        let exited_gracefully =
            tokio::time::timeout(Duration::from_secs(3), recording.child.wait())
                .await
                .is_ok();

        if !exited_gracefully {
            if let Some(pid) = recording.child.id() {
                send_unix_signal(pid, "-TERM").await;
            }
            let exited_term = tokio::time::timeout(Duration::from_secs(1), recording.child.wait())
                .await
                .is_ok();
            if !exited_term {
                let _ = recording.child.kill().await;
                let _ = recording.child.wait().await;
            }
        }

        let meta = tokio::fs::metadata(&recording.wav_path).await;
        match meta {
            Ok(m) if m.is_file() && m.len() > 0 => Ok(recording.wav_path),
            _ => {
                cleanup_recording_path(&recording.wav_path);
                Err(CoreError::SttFailed(
                    "voice capture produced no audio output".to_string(),
                ))
            }
        }
    }
}

async fn send_unix_signal(pid: u32, signal: &str) {
    #[cfg(unix)]
    {
        let kill_bin = if Path::new("/bin/kill").is_file() {
            "/bin/kill"
        } else {
            "kill"
        };
        let _ = Command::new(kill_bin)
            .arg(signal)
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
}

/// Immediately deletes a temporary recorded audio file (and its private `xqcode-voice-rec-*`
/// temp directory if located inside the system temp directory).
pub fn cleanup_recording_path(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent()
        && let Some(name) = parent.file_name().and_then(|s| s.to_str())
        && name.starts_with(VOICE_REC_TEMP_PREFIX)
        && parent.starts_with(std::env::temp_dir())
    {
        let _ = std::fs::remove_dir_all(parent);
    }
}

/// Deterministic mock audio recorder for unit and integration tests.
pub struct MockAudioRecorder {
    wav_bytes: Vec<u8>,
    available: bool,
    started_at: parking_lot::Mutex<Option<Instant>>,
}

impl Default for MockAudioRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl MockAudioRecorder {
    pub fn new() -> Self {
        Self::with_wav_bytes(minimal_silent_wav_16k_mono())
    }

    pub fn with_wav_bytes(wav_bytes: Vec<u8>) -> Self {
        Self {
            wav_bytes,
            available: true,
            started_at: parking_lot::Mutex::new(None),
        }
    }

    pub fn unavailable() -> Self {
        Self {
            wav_bytes: Vec::new(),
            available: false,
            started_at: parking_lot::Mutex::new(None),
        }
    }
}

#[async_trait]
impl AudioRecorder for MockAudioRecorder {
    fn backend_name(&self) -> &str {
        if self.available { "mock-audio" } else { "none" }
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn is_recording(&self) -> bool {
        self.started_at.lock().is_some()
    }

    fn duration_ms(&self) -> u64 {
        self.started_at
            .lock()
            .map_or(0, |t| t.elapsed().as_millis() as u64)
    }

    async fn start_recording(&self) -> CoreResult<()> {
        if !self.available {
            return Err(CoreError::SttUnavailable(
                "No audio capture backend found (install `sox` or `ffmpeg`)".to_string(),
            ));
        }
        let mut started = self.started_at.lock();
        if started.is_some() {
            return Err(CoreError::InvalidInput(
                "voice capture is already in progress".to_string(),
            ));
        }
        *started = Some(Instant::now());
        Ok(())
    }

    async fn stop_recording(&self) -> CoreResult<PathBuf> {
        {
            let mut started = self.started_at.lock();
            if started.take().is_none() {
                return Err(CoreError::InvalidInput(
                    "no active voice capture to stop".to_string(),
                ));
            }
        }
        let tmp_dir = create_private_temp_dir(VOICE_REC_TEMP_PREFIX).await?;
        let wav_path = tmp_dir.join("capture.wav");
        tokio::fs::write(&wav_path, &self.wav_bytes).await?;
        Ok(wav_path)
    }
}

/// Minimal valid 16kHz 16-bit mono PCM WAV header with 4 zeroed samples.
fn minimal_silent_wav_16k_mono() -> Vec<u8> {
    let data_len: u32 = 8;
    let riff_len: u32 = 36 + data_len;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&16000u32.to_le_bytes()); // sample rate
    wav.extend_from_slice(&32000u32.to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&[0u8; 8]);
    wav
}

fn sanitize_audio_extension(extension: &str) -> &str {
    let ext = extension.strip_prefix('.').unwrap_or(extension);
    if (1..=16).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        ext
    } else {
        "wav"
    }
}

async fn create_private_temp_dir(prefix: &str) -> CoreResult<PathBuf> {
    let tmp_dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::now_v7()));
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        builder.mode(0o700);
    }
    builder.create(&tmp_dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(tmp_dir)
}

fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    find_in_path_env(bin_name, &path_var)
}

fn find_in_path_env(bin_name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(bin_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{bin_name}.exe"));
            if is_executable_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use xqcode_proto::SpellcasterDirective;

    #[tokio::test]
    async fn voice_pipeline_transcribes_and_normalizes_slop_prompt() {
        let provider = Arc::new(MockSttProvider::new(
            "Astrid, fire cloud code and recruit aggy, swarm it harder, effort max",
        ));
        let pipeline = VoicePipeline::new(provider);
        assert!(pipeline.provider().is_available().await);

        let tmp = TempDir::new().unwrap();
        let clip = tmp.path().join("voice.wav");
        tokio::fs::write(&clip, b"RIFF").await.unwrap();

        let normalized = pipeline.transcribe_and_normalize(&clip).await.unwrap();
        assert_eq!(
            normalized.normalized,
            "Astra'd, fire Claude Code and recruit agy, swarm it harder, effort max"
        );
        assert_eq!(normalized.target_model.as_deref(), Some("astra"));
        assert!(
            normalized
                .directives
                .contains(&SpellcasterDirective::SwarmHarder)
        );
        assert!(
            normalized
                .directives
                .contains(&SpellcasterDirective::EffortMax)
        );
    }

    #[tokio::test]
    async fn unavailable_mock_returns_stt_unavailable_error() {
        let pipeline = VoicePipeline::new(Arc::new(MockSttProvider::unavailable()));
        assert!(!pipeline.provider().is_available().await);
        let err = pipeline
            .transcribe_bytes_and_normalize(b"audio", "wav")
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::SttUnavailable(_)));
    }

    #[test]
    fn sanitizes_audio_extension_strictly() {
        assert_eq!(sanitize_audio_extension("wav"), "wav");
        assert_eq!(sanitize_audio_extension(".mp3"), "mp3");
        assert_eq!(sanitize_audio_extension("m4a"), "m4a");
        assert_eq!(sanitize_audio_extension(""), "wav");
        assert_eq!(sanitize_audio_extension("."), "wav");
        assert_eq!(sanitize_audio_extension("../pwn"), "wav");
        assert_eq!(sanitize_audio_extension("wav/../../evil"), "wav");
        assert_eq!(sanitize_audio_extension("..mp3"), "wav");
        assert_eq!(sanitize_audio_extension("a-b"), "wav");
        assert_eq!(sanitize_audio_extension("mp3\0txt"), "wav");
        assert_eq!(sanitize_audio_extension(&"a".repeat(17)), "wav");
        assert_eq!(
            sanitize_audio_extension(&"a".repeat(16)),
            "aaaaaaaaaaaaaaaa"
        );
    }

    #[tokio::test]
    async fn transcribe_bytes_blocks_extension_traversal_and_sets_0700_dir() {
        struct InspectStt {
            seen: parking_lot::Mutex<Option<(PathBuf, Option<u32>)>>,
        }

        #[async_trait]
        impl SttProvider for InspectStt {
            fn name(&self) -> &str {
                "inspect"
            }

            async fn is_available(&self) -> bool {
                true
            }

            async fn transcribe_file(&self, audio_path: &Path) -> CoreResult<String> {
                #[cfg(unix)]
                let dir_mode = {
                    use std::os::unix::fs::PermissionsExt;
                    audio_path
                        .parent()
                        .and_then(|p| std::fs::metadata(p).ok())
                        .map(|m| m.permissions().mode() & 0o777)
                };
                #[cfg(not(unix))]
                let dir_mode = None;
                *self.seen.lock() = Some((audio_path.to_path_buf(), dir_mode));
                Ok("ok".to_string())
            }
        }

        let stt = Arc::new(InspectStt {
            seen: parking_lot::Mutex::new(None),
        });
        let pipeline = VoicePipeline::new(stt.clone());
        pipeline
            .transcribe_bytes_and_normalize(b"RIFF", "../../../etc/evil")
            .await
            .unwrap();

        let (path, dir_mode) = stt.seen.lock().clone().unwrap();
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("clip.wav"));
        #[cfg(unix)]
        assert_eq!(dir_mode, Some(0o700));
    }

    #[cfg(unix)]
    #[test]
    fn find_in_path_ignores_empty_and_relative_entries() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let abs_dir = tmp.path().join("abs_bin");
        std::fs::create_dir_all(&abs_dir).unwrap();
        let fake_bin = abs_dir.join("my-test-whisper");
        std::fs::write(&fake_bin, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Empty and relative PATH segments must be ignored.
        let rel_only = std::ffi::OsStr::new(":.:relative_bin:../other");
        assert_eq!(find_in_path_env("my-test-whisper", rel_only), None);

        // Absolute PATH segment resolves cleanly.
        let combined = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("relative_bin"),
            abs_dir.as_path(),
        ])
        .unwrap();
        assert_eq!(
            find_in_path_env("my-test-whisper", &combined),
            Some(fake_bin)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn whisper_cli_canonicalizes_leading_dash_audio_path() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_cli = tmp.path().join("whisper-cli");
        // Echo the argument passed after `-f`.
        std::fs::write(&fake_cli, "#!/bin/sh\nprintf '%s' \"$2\"\n").unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let audio = tmp.path().join("-leading-dash.wav");
        std::fs::write(&audio, b"RIFF").unwrap();

        let stt = WhisperCliStt::new().with_binary(&fake_cli);
        let out = stt.transcribe_file(&audio).await.unwrap();
        assert!(out.starts_with('/'), "expected absolute path, got: {out}");
        assert!(out.ends_with("/-leading-dash.wav"));
    }

    #[test]
    fn whisper_model_auto_discovery_prefers_standard_ggml_models() {
        let tmp = TempDir::new().unwrap();
        let d1 = tmp.path().join("empty");
        let d2 = tmp.path().join("models");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();

        let custom = d2.join("custom.bin");
        std::fs::write(&custom, b"bin").unwrap();
        assert_eq!(
            resolve_model_in_dirs(&[d1.clone(), d2.clone()]),
            Some(custom.clone())
        );

        let tiny = d2.join("ggml-tiny.en.bin");
        std::fs::write(&tiny, b"ggml").unwrap();
        assert_eq!(
            resolve_model_in_dirs(&[d1.clone(), d2.clone()]),
            Some(tiny.clone())
        );

        let base = d2.join("ggml-base.en.bin");
        std::fs::write(&base, b"ggml").unwrap();
        assert_eq!(resolve_model_in_dirs(&[d1, d2]), Some(base));

        // Explicit with_model overrides discovery
        let stt = WhisperCliStt::new().with_model(&custom);
        assert_eq!(stt.resolve_model(), Some(custom));
    }

    #[tokio::test]
    async fn system_audio_recorder_reports_clear_error_when_no_backend_exists() {
        let recorder = SystemAudioRecorder::from_path_env(std::ffi::OsStr::new(""));
        assert!(!recorder.is_available());
        assert_eq!(recorder.backend_name(), "none");
        let status = recorder.status("whisper-cli", false);
        assert!(!status.recording);
        assert_eq!(status.backend, "none");

        let err = recorder.start_recording().await.unwrap_err();
        assert!(matches!(err, CoreError::SttUnavailable(ref msg) if msg.contains("sox")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn system_audio_recorder_spawns_stops_gracefully_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let ready_file = tmp.path().join("ready");
        let fake_rec = tmp.path().join("rec");
        // Last argument is the output WAV path. Register SIGINT/SIGTERM trap, signal ready,
        // wait asynchronously so SIGINT interrupts immediately, finalize WAV, and exit 0.
        let script = format!(
            "#!/bin/sh\nfor last; do :; done\ntrap 'printf \"RIFF____WAVE\" > \"$last\"; exit 0' INT TERM\nprintf 'ok' > '{}'\nsleep 10 &\nwait $!\n",
            ready_file.display()
        );
        std::fs::write(&fake_rec, script).unwrap();
        std::fs::set_permissions(&fake_rec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let recorder = SystemAudioRecorder::from_path_env(tmp.path().as_os_str());
        assert!(recorder.is_available());
        assert_eq!(recorder.backend_name(), "sox/rec");

        recorder.start_recording().await.unwrap();
        assert!(recorder.is_recording());

        // Wait until the child shell has installed its SIGINT trap.
        for _ in 0..100 {
            if ready_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready_file.exists(), "fake rec script never became ready");

        let wav_path = recorder.stop_recording().await.unwrap();
        assert!(!recorder.is_recording());
        assert!(wav_path.is_file());
        assert_eq!(std::fs::read(&wav_path).unwrap(), b"RIFF____WAVE");
        let parent = wav_path.parent().unwrap().to_path_buf();
        let mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        cleanup_recording_path(&wav_path);
        assert!(!wav_path.exists());
        assert!(!parent.exists());
    }

    #[tokio::test]
    async fn mock_recorder_and_voice_pipeline_end_to_end_with_cleanup() {
        let recorder = MockAudioRecorder::new();
        let provider = Arc::new(MockSttProvider::new(
            "Astrid, swarm it harder, effort max, boot it",
        ));
        let pipeline = VoicePipeline::new(provider);

        let before_status = recorder.status(
            pipeline.provider().name(),
            pipeline.provider().is_available().await,
        );
        assert!(!before_status.recording);
        assert_eq!(before_status.backend, "mock-audio");
        assert!(before_status.stt_available);

        recorder.start_recording().await.unwrap();
        assert!(recorder.is_recording());

        // Starting twice while already recording is rejected
        assert!(recorder.start_recording().await.is_err());

        // Capture WAV, verify it exists, transcribe + normalize, and clean up immediately
        let wav_path = recorder.stop_recording().await.unwrap();
        assert!(!recorder.is_recording());
        assert!(wav_path.is_file());
        let parent_dir = wav_path.parent().unwrap().to_path_buf();

        let normalized = pipeline.transcribe_and_normalize(&wav_path).await.unwrap();
        cleanup_recording_path(&wav_path);

        assert!(!wav_path.exists());
        assert!(!parent_dir.exists());
        assert_eq!(
            normalized.normalized,
            "Astra'd, swarm it harder, effort max, boot it"
        );
        assert_eq!(normalized.target_model.as_deref(), Some("astra"));
        assert!(
            normalized
                .directives
                .contains(&SpellcasterDirective::SwarmHarder)
        );
        assert!(
            normalized
                .directives
                .contains(&SpellcasterDirective::EffortMax)
        );
        assert!(
            normalized
                .directives
                .contains(&SpellcasterDirective::BootIt)
        );

        // Also test the one-shot stop_and_transcribe helper
        recorder.start_recording().await.unwrap();
        let normalized2 = pipeline.stop_and_transcribe(&recorder).await.unwrap();
        assert_eq!(normalized2.normalized, normalized.normalized);
    }
}
