use crate::error::{CoreError, CoreResult};
use crate::spellcaster::{NormalizedPrompt, normalize_prompt};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::process::Command;
use uuid::Uuid;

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
            if let Some(ref model) = self.model_path {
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
        assert_eq!(sanitize_audio_extension(&"a".repeat(16)), "aaaaaaaaaaaaaaaa");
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
}
