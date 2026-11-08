use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_PI_MODEL: &str = "qwen3.6-35b-a3b";
/// OpenCode v2 is required so every autonomous launch can use `run --standalone`
/// and keep tool execution inside Fluent's Seatbelt boundary instead of the
/// operator's shared background server.
pub(crate) const MINIMUM_OPENCODE_MAJOR_VERSION: u32 = 2;
/// A resumed OpenCode session already carries the Fluent system prompt, so the
/// continuation names the remaining work instead of repeating it.
const OPENCODE_CONTINUATION_PROMPT: &str = "Continue the current Fluent Task from the existing session state. Do not repeat completed tool actions. Finish the requested work and report completion evidence.";
pub(crate) const PROVIDER_STDERR_FILENAME: &str = "provider-stderr.log";
pub(crate) const PROVIDER_TIMING_FILENAME: &str = "provider-timing.json";
const PROVIDER_ARGUMENT_DIAGNOSTIC_LIMIT: usize = 512;

/// A provider process rejected Fluent's configured command-line arguments
/// before it could produce role output. This preserves process-level origin so
/// task settlement never infers recoverability from arbitrary error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderArgumentError {
    pub provider: CoderKind,
    pub exit_status: i32,
    pub diagnostic: String,
    pub invocation: String,
}

impl std::fmt::Display for ProviderArgumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} rejected provider arguments (exit {}): {}",
            self.provider.as_str(),
            self.exit_status,
            self.diagnostic
        )
    }
}

impl std::error::Error for ProviderArgumentError {}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ProviderRetryTiming {
    pub schema_version: u32,
    #[serde(default)]
    pub retry_count: u64,
    #[serde(default)]
    pub wait_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absorbed_through_phase: Option<u32>,
}

/// Keep provider diagnostics inside the same task-owned artifact boundary as
/// the canonical transcript. Besides preserving evidence, this prevents a
/// sandboxed provider from inheriting a scheduler log descriptor that its own
/// runtime cannot inspect.
pub(crate) fn provider_stderr_path(transcript_path: &Path) -> PathBuf {
    transcript_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(PROVIDER_STDERR_FILENAME)
}

pub(crate) fn provider_timing_path(transcript_path: &Path) -> PathBuf {
    transcript_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(PROVIDER_TIMING_FILENAME)
}

pub(crate) fn read_provider_retry_timing(path: &Path) -> Option<ProviderRetryTiming> {
    let mut timing: ProviderRetryTiming =
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if timing.schema_version != 1 {
        return None;
    }
    timing.settle(provider_timing_now_ms(), false);
    Some(timing)
}

impl ProviderRetryTiming {
    fn settle(&mut self, now: u64, clear: bool) {
        if let (Some(started), Some(resume)) = (self.waiting_since_ms, self.resume_at_ms) {
            self.wait_ms = self
                .wait_ms
                .saturating_add(now.min(resume).saturating_sub(started));
            self.waiting_since_ms = Some(now.min(resume));
        }
        if clear || self.resume_at_ms.is_some_and(|resume| resume <= now) {
            self.waiting_since_ms = None;
            self.resume_at_ms = None;
        }
    }
}

fn provider_timing_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn write_provider_retry_wait(transcript_path: &Path, wait: Duration) -> Result<()> {
    let path = provider_timing_path(transcript_path);
    let now = provider_timing_now_ms();
    let mut timing = read_provider_retry_timing(&path).unwrap_or(ProviderRetryTiming {
        schema_version: 1,
        ..ProviderRetryTiming::default()
    });
    timing.retry_count = timing.retry_count.saturating_add(1);
    timing.waiting_since_ms = Some(now);
    timing.resume_at_ms = Some(now.saturating_add(wait.as_millis() as u64));
    crate::atomic_write::atomic_write(&path, &serde_json::to_vec_pretty(&timing)?)?;
    Ok(())
}

fn finish_provider_retry_wait(transcript_path: &Path) -> Result<()> {
    let path = provider_timing_path(transcript_path);
    let Some(mut timing) = read_provider_retry_timing(&path) else {
        return Ok(());
    };
    timing.settle(provider_timing_now_ms(), true);
    crate::atomic_write::atomic_write(&path, &serde_json::to_vec_pretty(&timing)?)?;
    Ok(())
}

fn absorb_pump_provider_timing(transcript_path: &Path, phase: u32) -> Result<()> {
    let status_path = crate::transcript_pump::status_path_for(transcript_path);
    let Some(status) = std::fs::read(&status_path).ok().and_then(|bytes| {
        serde_json::from_slice::<crate::transcript_pump::PumpStatus>(&bytes).ok()
    }) else {
        return Ok(());
    };
    let path = provider_timing_path(transcript_path);
    let mut timing = read_provider_retry_timing(&path).unwrap_or(ProviderRetryTiming {
        schema_version: 1,
        ..ProviderRetryTiming::default()
    });
    if timing
        .absorbed_through_phase
        .is_some_and(|absorbed| absorbed >= phase)
    {
        return Ok(());
    }
    timing.retry_count = timing
        .retry_count
        .saturating_add(status.provider_timing.retry_count);
    timing.wait_ms = timing
        .wait_ms
        .saturating_add(status.provider_timing.wait_ms);
    timing.absorbed_through_phase = Some(phase);
    crate::atomic_write::atomic_write(&path, &serde_json::to_vec_pretty(&timing)?)?;
    Ok(())
}

fn prepare_transcript_retry_phase(
    transcript_file: Option<&Path>,
    phase: &mut u32,
) -> std::result::Result<(), crate::transcript_pump::TranscriptPumpError> {
    if let Some(path) = transcript_file
        && let Err(error) = absorb_pump_provider_timing(path, *phase)
    {
        eprintln!("warning: could not preserve provider retry timing: {error:#}");
    }
    preserve_transcript_phase(transcript_file, phase)
}

fn trusted_sandbox_executable() -> &'static str {
    "/usr/bin/sandbox-exec"
}

fn claude_model() -> Option<String> {
    std::env::var("FLUENT_CLAUDE_MODEL")
        .or_else(|_| std::env::var("FLUENT_MODEL"))
        .ok()
}

fn codex_model() -> Option<String> {
    std::env::var("FLUENT_CODEX_MODEL").ok()
}

fn pi_model() -> String {
    std::env::var("FLUENT_PI_MODEL")
        .or_else(|_| std::env::var("FLUENT_MODEL"))
        .unwrap_or_else(|_| DEFAULT_PI_MODEL.to_string())
}

/// OpenCode expects a provider-qualified model (`provider/model`). An explicit
/// `FLUENT_OPENCODE_MODEL` is passed as written; the shared `FLUENT_MODEL`
/// fallback only applies when it already names a provider, because the other
/// coders accept unqualified model names.
fn opencode_model() -> Option<String> {
    let explicit = std::env::var("FLUENT_OPENCODE_MODEL").ok();
    let global = std::env::var("FLUENT_MODEL").ok();
    let resolved = resolve_opencode_model(explicit.as_deref(), global.as_deref());
    if resolved.is_none() && opencode_model_warning_is_due(explicit.as_deref(), global.as_deref()) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!(
                "warning: FLUENT_MODEL not applied to OpenCode: provider-qualified 'provider/model' required (set FLUENT_OPENCODE_MODEL)"
            );
        });
    }
    resolved
}

/// Whether a shared, unqualified `FLUENT_MODEL` was ignored for OpenCode and
/// the operator has not supplied an explicit OpenCode model.
fn opencode_model_warning_is_due(explicit: Option<&str>, global: Option<&str>) -> bool {
    explicit.map(str::trim).is_none_or(str::is_empty)
        && global
            .map(str::trim)
            .is_some_and(|model| !model.is_empty() && !model.contains('/'))
}

fn resolve_opencode_model(explicit: Option<&str>, global: Option<&str>) -> Option<String> {
    if let Some(model) = explicit.map(str::trim).filter(|model| !model.is_empty()) {
        return Some(model.to_string());
    }
    global
        .map(str::trim)
        .filter(|model| !model.is_empty() && model.contains('/'))
        .map(str::to_string)
}

/// Provider credentials an OpenCode launch may read from its environment.
pub(crate) const OPENCODE_PROVIDER_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "OPENROUTER_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "MISTRAL_API_KEY",
    "OLLAMA_API_KEY",
];

/// Apply Fluent's env defaults plus caller-provided extras to a Coder command.
/// `GIT_EDITOR` and `GIT_SEQUENCE_EDITOR` default to `false` so interactive editor
/// prompts (commit messages, `rebase -i` reword, broken commit messages during
/// `rebase --continue`) fail cleanly instead of hanging the non-interactive Coder.
/// Callers can override either by including it in `extra_env`.
fn apply_coder_env(cmd: &mut Command, extra_env: &[(String, String)]) {
    cmd.env("GIT_EDITOR", "false");
    cmd.env("GIT_SEQUENCE_EDITOR", "false");
    if let Some(working_dir) = cmd.get_current_dir().map(Path::to_path_buf) {
        cmd.env("PWD", working_dir);
    }
    cmd.env_remove("OLDPWD");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
}

fn restrict_trusted_coder_env(cmd: &mut Command) {
    const ALLOWED: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LC_ALL",
        "TERM",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
    ];
    let retained = ALLOWED
        .iter()
        .filter_map(|key| std::env::var_os(key).map(|value| (*key, value)))
        .collect::<Vec<_>>();
    cmd.env_clear();
    cmd.envs(retained);
}

pub(crate) fn codex_ca_bundle() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("FLUENT_CODEX_CA_BUNDLE") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    [
        "/opt/homebrew/etc/ca-certificates/cert.pem",
        "/opt/homebrew/etc/openssl@3/cert.pem",
        "/usr/local/etc/ca-certificates/cert.pem",
        "/usr/local/etc/openssl@3/cert.pem",
        "/etc/ssl/cert.pem",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

/// Which coding agent the fluent should launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoderKind {
    Claude,
    Codex,
    Opencode,
    Pi,
}

/// Sandbox mode requested for the coder launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoderSandbox {
    None,
    SeatbeltProfile(String),
    TrustedSeatbeltProfile(String),
    SeatbeltRoots { writable_roots: Vec<PathBuf> },
}

impl CoderKind {
    /// Validate the resolved values shared by native admission and launch.
    pub(crate) fn validate_native_mapping(
        self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let provider = match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Pi => "Pi",
            Self::Opencode => anyhow::bail!("OpenCode does not support native execution"),
        };
        anyhow::ensure!(
            model.is_some_and(|value| !value.is_empty()),
            "native {provider} model is unresolved"
        );
        match self {
            Self::Claude => anyhow::ensure!(
                effort.is_some_and(|value| !value.is_empty()),
                "native Claude effort is unresolved"
            ),
            Self::Pi => anyhow::ensure!(
                matches!(
                    effort,
                    Some("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
                ),
                "native Pi effort (thinking level) is unresolved or unsupported"
            ),
            Self::Codex => {}
            Self::Opencode => anyhow::bail!("OpenCode does not support native execution"),
        }
        Ok(())
    }

    pub fn resolve(value: Option<&str>) -> Result<Self> {
        let value = value
            .map(str::to_string)
            .or_else(|| std::env::var("FLUENT_CODER").ok())
            .unwrap_or_else(|| "claude".to_string());

        match value.trim().to_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::Opencode),
            "pi" => Ok(Self::Pi),
            other => bail!("Unknown coder '{other}'. Available: claude, codex, opencode, pi."),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
        }
    }

    pub fn default_model(&self) -> String {
        match self {
            Self::Claude => claude_model().unwrap_or_default(),
            Self::Codex => codex_model().unwrap_or_default(),
            Self::Opencode => opencode_model().unwrap_or_default(),
            Self::Pi => pi_model(),
        }
    }

    pub fn boxed(&self, sandbox: CoderSandbox) -> Box<dyn Coder> {
        self.boxed_with_model(sandbox, None, None)
    }

    pub fn boxed_with_model(
        &self,
        sandbox: CoderSandbox,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Box<dyn Coder> {
        self.boxed_with_model_and_executable(sandbox, model, effort, None)
    }

    pub(crate) fn boxed_with_model_and_executable(
        &self,
        sandbox: CoderSandbox,
        model: Option<&str>,
        effort: Option<&str>,
        executable: Option<&Path>,
    ) -> Box<dyn Coder> {
        match self {
            Self::Claude => match sandbox {
                CoderSandbox::SeatbeltProfile(profile) => Box::new(SandboxedClaudeCode {
                    sandbox_profile: Some(profile),
                    trusted_sandbox: false,
                    model_override: model.map(str::to_string),
                    effort: effort.map(str::to_string),
                }),
                CoderSandbox::TrustedSeatbeltProfile(profile) => Box::new(SandboxedClaudeCode {
                    sandbox_profile: Some(profile),
                    trusted_sandbox: true,
                    model_override: model.map(str::to_string),
                    effort: effort.map(str::to_string),
                }),
                _ => Box::new(BareClaudeCode {
                    model_override: model.map(str::to_string),
                    effort: effort.map(str::to_string),
                }),
            },
            Self::Codex => Box::new(CodexCode {
                sandbox_profile: match &sandbox {
                    CoderSandbox::SeatbeltProfile(profile)
                    | CoderSandbox::TrustedSeatbeltProfile(profile) => Some(profile.clone()),
                    _ => None,
                },
                trusted_sandbox: matches!(sandbox, CoderSandbox::TrustedSeatbeltProfile(_)),
                model_override: model.map(str::to_string),
                effort: effort.map(str::to_string),
                executable: executable
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("codex")),
            }),
            Self::Pi => Box::new(PiCode {
                sandbox_profile: match &sandbox {
                    CoderSandbox::SeatbeltProfile(profile)
                    | CoderSandbox::TrustedSeatbeltProfile(profile) => Some(profile.clone()),
                    _ => None,
                },
                trusted_sandbox: matches!(sandbox, CoderSandbox::TrustedSeatbeltProfile(_)),
                model_override: model.map(str::to_string),
            }),
            Self::Opencode => Box::new(OpencodeCode {
                sandbox_profile: match &sandbox {
                    CoderSandbox::SeatbeltProfile(profile)
                    | CoderSandbox::TrustedSeatbeltProfile(profile) => Some(profile.clone()),
                    _ => None,
                },
                trusted_sandbox: matches!(sandbox, CoderSandbox::TrustedSeatbeltProfile(_)),
                model_override: model.map(str::to_string),
            }),
        }
    }
}

/// Trait abstracting the coding agent.
/// A resolved, immutable per-launch transcript capture: where to persist the
/// canonical byte stream and the immutable launch settings to use for it.
///
/// The config travels WITH the launch rather than through mutable process-global
/// state, so a concurrent launch (for example a parallel reviewer) can never
/// overwrite another capture's resolved settings between resolution and pump
/// spawn. The one value is retained across a launch's auth/rate-limit phases.
pub struct TranscriptCapture<'a> {
    pub(crate) path: &'a Path,
    pub(crate) config: crate::transcript_pump::TranscriptPumpConfig,
    allow_claude_retries: bool,
}

impl<'a> TranscriptCapture<'a> {
    /// Construct a capture boundary for a launch: persist the canonical transcript
    /// at `transcript_path`, resolving this project's layered pump thresholds from
    /// `project_root`. This is the intentional public constructor for external
    /// [`Coder`] implementations — it never requires the caller to name the private
    /// pump configuration. Internal callers that have already resolved the config
    /// once (to retain it across retry phases) use the crate-private `with_config`.
    pub fn new(transcript_path: &'a Path, project_root: &Path) -> Self {
        Self {
            path: transcript_path,
            config: crate::transcript_pump::resolve_config(project_root),
            allow_claude_retries: true,
        }
    }

    /// The transcript path this capture persists to, for external `Coder`
    /// implementations that pipe stdout themselves.
    pub fn path(&self) -> &Path {
        self.path
    }

    /// Construct from an already-resolved configuration. Crate-private: the resolved
    /// config is threaded through a launch's retry phases so a concurrent launch can
    /// never overwrite it, and the config type is not part of the public API.
    pub(crate) fn with_config(
        path: &'a Path,
        config: crate::transcript_pump::TranscriptPumpConfig,
    ) -> Self {
        Self {
            path,
            config,
            allow_claude_retries: true,
        }
    }

    pub(crate) fn single_claude_launch(&self) -> Self {
        Self {
            path: self.path,
            config: self.config.clone(),
            allow_claude_retries: false,
        }
    }
}

pub trait Coder: Send + Sync {
    /// Launch the coder with a prompt, system prompt, and working directory.
    /// When `transcript_file` is provided, add `--verbose --output-format
    /// stream-json` and pipe stdout to the file (like `tee`).
    /// Returns the exit code.
    fn run(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        transcript_file: Option<&Path>,
    ) -> Result<i32>;

    /// Launch the coder draining stdout into a byte pump configured by an
    /// immutable per-launch [`TranscriptCapture`].
    ///
    /// This is the production entry point: it threads the resolved config into
    /// the pump at spawn, so capture never depends on a mutable process-global
    /// value a concurrent launch could replace. The default implementation is for
    /// coders without a byte pump (mocks, interactive shims): it drops the config
    /// and runs the legacy transcript path.
    fn run_captured(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> Result<i32> {
        self.run(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture.map(|c| c.path),
        )
    }

    /// Like [`run_captured`], but also surfaces the per-launch supervision report so a
    /// role artifact boundary can persist a group-sweep diagnostic instead of dropping
    /// it with the `ManagedChild`. The default wraps the legacy `run_captured` with an
    /// empty report — enough for external coders and mocks that run no byte pump;
    /// built-in coders override it to carry the real report out of the supervisor.
    ///
    /// [`run_captured`]: Coder::run_captured
    fn run_captured_reported(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> CoderRunCompletion {
        CoderRunCompletion::terminal_only(self.run_captured(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        ))
    }

    /// Launch a Writer with explicit provider-session semantics. External coders
    /// that do not support session continuation safely fall back to a fresh launch.
    fn run_captured_reported_session(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
        _session: CoderSession<'_>,
    ) -> CoderRunCompletion {
        self.run_captured_reported(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        )
    }

    /// Launch an interactive session (no -p flag).
    fn run_interactive(
        &self,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<i32>;
}

/// Select how an autonomous provider launch treats its conversation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoderSession<'a> {
    /// Preserve the pre-existing stateless behavior for non-Writer roles.
    Ephemeral,
    /// Start a Writer session that the provider can continue later.
    FreshPersistent,
    /// Continue the exact provider session recorded by an earlier Writer.
    Resume(&'a str),
}

/// A missing-conversation fallback gets one supervised process launch. It
/// cannot restart a fresh conversation through the auth or rate-limit loops.
fn run_claude_with_retry_policy(
    build: impl Fn() -> Command,
    capture: Option<&TranscriptCapture<'_>>,
) -> CoderRunCompletion {
    let transcript = capture.map(|capture| capture.path);
    let config = capture
        .map(|capture| capture.config.clone())
        .unwrap_or_default();
    if capture.is_some_and(|capture| !capture.allow_claude_retries) {
        run_with_transcript_reported(
            build(),
            transcript,
            &config,
            Some(SupervisionDeadline::ClaudeNoProgress(
                config.claude_no_progress_timeout,
            )),
        )
    } else {
        run_with_transcript_retrying_reported(
            build,
            transcript,
            &config,
            &crate::notify::notify,
            &real_credential_refresh,
            true,
            None,
        )
    }
}

/// Claude Code invoked via sandbox-exec.
pub struct SandboxedClaudeCode {
    pub sandbox_profile: Option<String>,
    pub trusted_sandbox: bool,
    pub model_override: Option<String>,
    pub effort: Option<String>,
}

impl Coder for SandboxedClaudeCode {
    fn run(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        transcript_file: Option<&Path>,
    ) -> Result<i32> {
        let capture =
            transcript_file.map(|path| TranscriptCapture::with_config(path, Default::default()));
        self.run_captured(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture.as_ref(),
        )
    }

    fn run_captured(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> Result<i32> {
        self.run_captured_reported(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        )
        .into_result()
    }

    fn run_captured_reported(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> CoderRunCompletion {
        self.run_captured_reported_session(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
            CoderSession::Ephemeral,
        )
    }

    fn run_captured_reported_session(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
        session: CoderSession<'_>,
    ) -> CoderRunCompletion {
        if let Err(err) = ensure_not_expired_with_refresh() {
            return CoderRunCompletion::terminal_only(Err(err.into()));
        }
        let want_transcript = capture.is_some();
        classify_claude_provider_argument_failure(
            run_claude_with_retry_policy(
                || {
                    let mut cmd = self.build_writer_command(working_dir, session);
                    apply_coder_env(&mut cmd, extra_env);
                    if want_transcript {
                        cmd.args(["--verbose", "--output-format", "stream-json"]);
                    } else {
                        // Optional autonomous probes (for example project-model
                        // seeding) have no artifact boundary. Give Claude stable
                        // device streams instead of inheriting scheduler logs that
                        // may live outside the Seatbelt profile.
                        cmd.stdout(Stdio::null()).stderr(Stdio::null());
                    }
                    cmd.args(["--append-system-prompt", system_prompt]);
                    cmd.args(["-p", prompt]);
                    cmd.args(extra_args);
                    cmd
                },
                capture,
            ),
            capture,
            extra_args,
        )
    }

    fn run_interactive(
        &self,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<i32> {
        let mut cmd = self.build_command(working_dir, false);
        apply_coder_env(&mut cmd, extra_env);
        cmd.args(["--append-system-prompt", system_prompt]);
        cmd.args(extra_args);

        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

impl SandboxedClaudeCode {
    /// Build an interactive Claude command inside the assigned Task boundary.
    /// The owned settings file supplies lifecycle hooks without loading user,
    /// project, or local settings from the operator's environment.
    pub fn native_task_command(
        &self,
        working_dir: &Path,
        private_home: &Path,
        owned_settings: &Path,
        session: CoderSession<'_>,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Command> {
        if self.sandbox_profile.is_none() {
            bail!("native Claude Task requires a worker sandbox profile");
        }
        self.validate_native_task(private_home, owned_settings)?;
        let command = self.build_command(working_dir, false);
        self.finish_native_task_command(
            command,
            private_home,
            owned_settings,
            session,
            system_prompt,
            prompt,
        )
    }

    /// Build the CLI inside a terminal that already owns the worker sandbox.
    pub fn native_task_command_in_terminal(
        &self,
        working_dir: &Path,
        private_home: &Path,
        owned_settings: &Path,
        session: CoderSession<'_>,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Command> {
        self.validate_native_task(private_home, owned_settings)?;
        let mut command = Command::new("claude");
        command.current_dir(working_dir);
        command.arg("--dangerously-skip-permissions");
        command.args(["--model", self.model_override.as_deref().unwrap()]);
        command.args(["--effort", self.effort.as_deref().unwrap()]);
        self.finish_native_task_command(
            command,
            private_home,
            owned_settings,
            session,
            system_prompt,
            prompt,
        )
    }

    fn validate_native_task(&self, private_home: &Path, owned_settings: &Path) -> Result<()> {
        CoderKind::Claude
            .validate_native_mapping(self.model_override.as_deref(), self.effort.as_deref())?;
        if !private_home.is_absolute() || !private_home.is_dir() {
            bail!("native Claude Task requires an existing private home");
        }
        if !owned_settings.is_file()
            || !owned_settings
                .canonicalize()?
                .starts_with(private_home.canonicalize()?)
        {
            bail!("native Claude Task requires settings inside its private home");
        }
        Ok(())
    }

    fn finish_native_task_command(
        &self,
        mut command: Command,
        private_home: &Path,
        owned_settings: &Path,
        session: CoderSession<'_>,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Command> {
        command.env("HOME", private_home);
        command.env("CLAUDE_CONFIG_DIR", private_home);
        command.args(["--setting-sources", ""]);
        command.arg("--settings").arg(owned_settings);
        command.arg("--strict-mcp-config");
        if let CoderSession::Resume(session_id) = session {
            if session_id.is_empty() {
                bail!("native Claude Task cannot resume without a session identity");
            }
            command.args(["--resume", session_id]);
        }
        command.args(["--append-system-prompt", system_prompt]);
        command.arg(prompt);
        Ok(command)
    }

    fn effective_model(&self) -> Option<String> {
        self.model_override.clone().or_else(claude_model)
    }

    fn build_command(&self, working_dir: &Path, autonomous: bool) -> Command {
        let model = self.effective_model();
        if let Some(ref profile) = self.sandbox_profile {
            let mut cmd = Command::new(if self.trusted_sandbox {
                trusted_sandbox_executable()
            } else {
                "sandbox-exec"
            });
            if self.trusted_sandbox {
                restrict_trusted_coder_env(&mut cmd);
            }
            cmd.args(["-f", profile]);
            cmd.arg("claude");
            cmd.arg("--dangerously-skip-permissions");
            if autonomous {
                cmd.arg("--safe-mode");
            }
            if let Some(ref m) = model {
                cmd.args(["--model", m]);
            }
            if let Some(ref e) = self.effort {
                cmd.args(["--effort", e]);
            }
            cmd.current_dir(working_dir);
            cmd
        } else {
            let mut cmd = Command::new("claude");
            if autonomous {
                cmd.arg("--safe-mode");
            }
            cmd.current_dir(working_dir);
            cmd
        }
    }

    fn build_writer_command(&self, working_dir: &Path, session: CoderSession<'_>) -> Command {
        let mut cmd = self.build_command(working_dir, true);
        if let CoderSession::Resume(session_id) = session {
            cmd.args(["--resume", session_id]);
        }
        cmd
    }
}

/// Bare Claude Code (no sandbox, for Fargate/Linux/--no-sandbox).
pub struct BareClaudeCode {
    pub model_override: Option<String>,
    pub effort: Option<String>,
}

impl BareClaudeCode {
    fn effective_model(&self) -> Option<String> {
        self.model_override.clone().or_else(claude_model)
    }

    fn build_command(&self, working_dir: &Path, autonomous: bool) -> Command {
        let mut cmd = Command::new("claude");
        cmd.current_dir(working_dir);
        if autonomous {
            cmd.arg("--safe-mode");
        }
        cmd
    }

    fn build_writer_command(&self, working_dir: &Path, session: CoderSession<'_>) -> Command {
        let mut cmd = self.build_command(working_dir, true);
        if let CoderSession::Resume(session_id) = session {
            cmd.args(["--resume", session_id]);
        }
        cmd
    }
}

impl Coder for BareClaudeCode {
    fn run(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        transcript_file: Option<&Path>,
    ) -> Result<i32> {
        let capture =
            transcript_file.map(|path| TranscriptCapture::with_config(path, Default::default()));
        self.run_captured(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture.as_ref(),
        )
    }

    fn run_captured(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> Result<i32> {
        self.run_captured_reported(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        )
        .into_result()
    }

    fn run_captured_reported(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> CoderRunCompletion {
        self.run_captured_reported_session(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
            CoderSession::Ephemeral,
        )
    }

    fn run_captured_reported_session(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
        session: CoderSession<'_>,
    ) -> CoderRunCompletion {
        if let Err(err) = ensure_not_expired_with_refresh() {
            return CoderRunCompletion::terminal_only(Err(err.into()));
        }
        let want_transcript = capture.is_some();
        let model = self.effective_model();
        let effort = self.effort.clone();
        classify_claude_provider_argument_failure(
            run_claude_with_retry_policy(
                || {
                    let mut cmd = self.build_writer_command(working_dir, session);
                    apply_coder_env(&mut cmd, extra_env);
                    cmd.args(["--dangerously-skip-permissions"]);
                    if let Some(ref m) = model {
                        cmd.args(["--model", m]);
                    }
                    if let Some(ref e) = effort {
                        cmd.args(["--effort", e]);
                    }
                    if want_transcript {
                        cmd.args(["--verbose", "--output-format", "stream-json"]);
                    } else {
                        cmd.stdout(Stdio::null()).stderr(Stdio::null());
                    }
                    cmd.args(["--append-system-prompt", system_prompt]);
                    cmd.args(["-p", prompt]);
                    cmd.args(extra_args);
                    cmd
                },
                capture,
            ),
            capture,
            extra_args,
        )
    }

    fn run_interactive(
        &self,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<i32> {
        let mut cmd = self.build_command(working_dir, false);
        apply_coder_env(&mut cmd, extra_env);
        cmd.args(["--dangerously-skip-permissions"]);
        cmd.args(["--append-system-prompt", system_prompt]);
        cmd.args(extra_args);

        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

/// OpenAI Codex CLI.
pub struct CodexCode {
    pub sandbox_profile: Option<String>,
    pub trusted_sandbox: bool,
    pub model_override: Option<String>,
    pub effort: Option<String>,
    pub executable: PathBuf,
}

impl Coder for CodexCode {
    fn run(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        transcript_file: Option<&Path>,
    ) -> Result<i32> {
        let capture =
            transcript_file.map(|path| TranscriptCapture::with_config(path, Default::default()));
        self.run_captured(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture.as_ref(),
        )
    }

    fn run_captured(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> Result<i32> {
        self.run_captured_reported(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        )
        .into_result()
    }

    fn run_captured_reported(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> CoderRunCompletion {
        self.run_captured_reported_session(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
            CoderSession::Ephemeral,
        )
    }

    fn run_captured_reported_session(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
        session: CoderSession<'_>,
    ) -> CoderRunCompletion {
        let want_transcript = capture.is_some();
        let transcript_file = capture.map(|c| c.path);
        let config = capture.map(|c| c.config.clone()).unwrap_or_default();
        let combined_prompt = format!("{system_prompt}\n\n---\n\n{prompt}");
        let initial_session = if capture.is_some()
            && config.codex_response_continuations > 0
            && session == CoderSession::Ephemeral
        {
            CoderSession::FreshPersistent
        } else {
            session
        };
        classify_codex_provider_argument_failure(
            run_codex_response_recovery_reported(
                |continuation_session| {
                    let active_session = continuation_session
                        .map(CoderSession::Resume)
                        .unwrap_or(initial_session);
                    let mut cmd = self.build_writer_command(working_dir, active_session);
                    apply_coder_env(&mut cmd, extra_env);
                    if want_transcript {
                        cmd.arg("--json");
                    }
                    if continuation_session.is_some() {
                        cmd.arg("Continue the current Fluent Task from the existing session state. Do not repeat completed tool actions. Finish the requested work and report completion evidence.");
                    } else {
                        cmd.arg(&combined_prompt);
                    }
                    cmd.args(extra_args);
                    cmd
                },
                transcript_file,
                &config,
                &crate::notify::notify,
                &real_credential_refresh,
            ),
            capture,
            extra_args,
        )
    }

    fn run_interactive(
        &self,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<i32> {
        let mut cmd = self.build_command(working_dir, false);
        apply_coder_env(&mut cmd, extra_env);
        cmd.arg(system_prompt);
        cmd.args(extra_args);

        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

fn run_codex_response_recovery_reported<F>(
    build_cmd: F,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
    notify_fn: &dyn Fn(&str, &str),
    refresh_fn: &dyn Fn() -> Result<(), crate::claude_auth::AuthError>,
) -> CoderRunCompletion
where
    F: Fn(Option<&str>) -> Command,
{
    let deadline = (transcript_file.is_some() && config.codex_response_continuations > 0)
        .then_some(SupervisionDeadline::CodexResponse(
            config.codex_response_timeout,
        ));
    let mut continuations = 0u32;
    let mut session_id: Option<String> = None;
    let mut aggregate = CoderSupervisionReport::default();
    let mut phase = next_transcript_phase(transcript_file);

    loop {
        let completion = run_with_transcript_retrying_reported(
            || build_cmd(session_id.as_deref()),
            transcript_file,
            config,
            notify_fn,
            refresh_fn,
            false,
            deadline,
        );
        aggregate.extend_ordered(completion.report);
        let Err(error) = completion.terminal else {
            return CoderRunCompletion {
                terminal: completion.terminal,
                report: aggregate,
            };
        };
        let Some(timeout) = error.downcast_ref::<CodexResponseTimeoutError>() else {
            return CoderRunCompletion {
                terminal: Err(error),
                report: aggregate,
            };
        };
        if continuations >= config.codex_response_continuations || timeout.session_id().is_empty() {
            return CoderRunCompletion {
                terminal: Err(anyhow::Error::new(CodexResponseLivenessExhaustedError {
                    continuations,
                })),
                report: aggregate,
            };
        }
        session_id = Some(timeout.session_id().to_string());
        if let Err(error) = prepare_transcript_retry_phase(transcript_file, &mut phase) {
            return CoderRunCompletion {
                terminal: Err(anyhow::Error::new(error)),
                report: aggregate,
            };
        }
        continuations = continuations.saturating_add(1);
        eprintln!(
            "  Codex model response exceeded the liveness deadline; continuing the same Task and session ({}/{}).",
            continuations, config.codex_response_continuations
        );
    }
}

impl CodexCode {
    /// Build the interactive Codex command for an assigned native Task. The
    /// caller keeps the private worker home and sandbox profile alive through
    /// the invocation; non-Writer homes must be discarded after settlement.
    pub fn native_task_command(
        &self,
        working_dir: &Path,
        private_home: &Path,
        session: CoderSession<'_>,
        prompt: &str,
    ) -> Result<Command> {
        self.native_task_command_with_remote(working_dir, private_home, session, prompt, None)
    }

    pub fn native_task_command_with_remote(
        &self,
        working_dir: &Path,
        private_home: &Path,
        session: CoderSession<'_>,
        prompt: &str,
        remote_socket: Option<&Path>,
    ) -> Result<Command> {
        if !private_home.is_absolute() || !private_home.is_dir() {
            bail!("native Codex Task requires an existing private home");
        }
        CoderKind::Codex
            .validate_native_mapping(self.model_override.as_deref(), self.effort.as_deref())?;
        // The remote client inherits permissions from its assigned app-server
        // thread. Codex rejects client permission overrides on remote resume.
        let mut command = self.build_command_with_session(
            working_dir,
            false,
            CoderSession::Ephemeral,
            remote_socket.is_none(),
        );
        command.env("CODEX_HOME", private_home);
        command.args(["--disable", "hooks"]);
        if let Some(socket) = remote_socket {
            if !socket.is_absolute() {
                bail!("native Codex relay socket must be absolute");
            }
            command.args(["--remote", &format!("unix://{}", socket.display())]);
        }
        if let CoderSession::Resume(session_id) = session {
            if session_id.is_empty() {
                bail!("native Codex Task cannot resume without a session identity");
            }
            command.args(["resume", session_id]);
        }
        if !prompt.is_empty() {
            command.arg(prompt);
        }
        Ok(command)
    }

    fn effective_model(&self) -> Option<String> {
        self.model_override.clone().or_else(codex_model)
    }

    fn build_command(&self, working_dir: &Path, exec_mode: bool) -> Command {
        self.build_command_with_session(working_dir, exec_mode, CoderSession::Ephemeral, true)
    }

    fn build_writer_command(&self, working_dir: &Path, session: CoderSession<'_>) -> Command {
        self.build_command_with_session(working_dir, true, session, true)
    }

    fn build_command_with_session(
        &self,
        working_dir: &Path,
        exec_mode: bool,
        session: CoderSession<'_>,
        client_permission_override: bool,
    ) -> Command {
        let mut cmd = if let Some(profile) = &self.sandbox_profile {
            let mut cmd = Command::new(if self.trusted_sandbox {
                trusted_sandbox_executable()
            } else {
                "sandbox-exec"
            });
            if self.trusted_sandbox {
                restrict_trusted_coder_env(&mut cmd);
            }
            cmd.args(["-f", profile]);
            cmd.arg(&self.executable);
            if let Some(ca_bundle) = codex_ca_bundle() {
                cmd.env("SSL_CERT_FILE", ca_bundle);
            }
            cmd
        } else {
            Command::new(&self.executable)
        };

        // --ask-for-approval is a top-level option, not an exec subcommand
        // option, so it must appear before the `exec` subcommand.
        if self.sandbox_profile.is_some() && exec_mode {
            cmd.args(["--ask-for-approval", "never"]);
        }
        if exec_mode {
            cmd.arg("exec");
            if matches!(session, CoderSession::Resume(_)) {
                cmd.arg("resume");
            }
            // Autonomous workers must not inherit user configuration, hooks, or
            // session continuity from an interactive Codex home.
            cmd.args(["--disable", "hooks"]);
            cmd.arg("--ignore-user-config");
            if session == CoderSession::Ephemeral {
                cmd.arg("--ephemeral");
            }
        }
        // `--cd` belongs to `codex exec`, but `codex exec resume` does not
        // accept it. Command::current_dir below supplies the same working root
        // for resumed sessions without crossing the subcommand grammar.
        if !matches!(session, CoderSession::Resume(_)) {
            cmd.args(["--cd", &working_dir.to_string_lossy()]);
        }
        if client_permission_override {
            cmd.arg("--dangerously-bypass-approvals-and-sandbox");
        }
        if let Some(model) = self.effective_model() {
            cmd.args(["--model", &model]);
        }
        if let Some(ref effort) = self.effort {
            cmd.args(["-c", &format!("model_reasoning_effort={effort}")]);
        }
        if let CoderSession::Resume(session_id) = session {
            cmd.arg(session_id);
        }
        cmd.current_dir(working_dir);
        cmd
    }
}

fn classify_codex_provider_argument_failure(
    completion: CoderRunCompletion,
    capture: Option<&TranscriptCapture<'_>>,
    extra_args: &[String],
) -> CoderRunCompletion {
    classify_provider_argument_failure(completion, capture, extra_args, CoderKind::Codex)
}

fn classify_claude_provider_argument_failure(
    completion: CoderRunCompletion,
    capture: Option<&TranscriptCapture<'_>>,
    extra_args: &[String],
) -> CoderRunCompletion {
    classify_provider_argument_failure(completion, capture, extra_args, CoderKind::Claude)
}

fn classify_pi_provider_argument_failure(
    completion: CoderRunCompletion,
    capture: Option<&TranscriptCapture<'_>>,
    extra_args: &[String],
) -> CoderRunCompletion {
    classify_provider_argument_failure(completion, capture, extra_args, CoderKind::Pi)
}

fn classify_provider_argument_failure(
    mut completion: CoderRunCompletion,
    capture: Option<&TranscriptCapture<'_>>,
    extra_args: &[String],
    provider: CoderKind,
) -> CoderRunCompletion {
    let Ok(exit_status) = completion.terminal else {
        return completion;
    };
    if exit_status == 0 {
        return completion;
    }
    let Some(path) = capture.map(|capture| provider_stderr_path(capture.path)) else {
        return completion;
    };
    let Ok(stderr) = std::fs::read_to_string(path) else {
        return completion;
    };
    let normalized = stderr.to_ascii_lowercase();
    if !normalized.contains(&format!("usage: {}", provider.as_str()))
        || ![
            "unknown option",
            "unknown argument",
            "unexpected argument",
            "invalid argument",
        ]
        .iter()
        .any(|marker| normalized.contains(marker))
        || !extra_args
            .iter()
            .any(|argument| argument.starts_with('-') && contains_cli_argument(&stderr, argument))
    {
        return completion;
    }
    completion.terminal = Err(anyhow::Error::new(ProviderArgumentError {
        provider,
        exit_status,
        diagnostic: stderr
            .chars()
            .take(PROVIDER_ARGUMENT_DIAGNOSTIC_LIMIT)
            .collect(),
        invocation: extra_args
            .join(" ")
            .chars()
            .take(PROVIDER_ARGUMENT_DIAGNOSTIC_LIMIT)
            .collect(),
    }));
    completion
}

/// Match a command-line token without accepting it as a prefix of another
/// option. Provider parser diagnostics use both quoted and unquoted options.
fn contains_cli_argument(diagnostic: &str, argument: &str) -> bool {
    diagnostic.match_indices(argument).any(|(offset, _)| {
        let before = diagnostic[..offset].chars().next_back();
        let after = diagnostic[offset + argument.len()..].chars().next();
        !before.is_some_and(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        }) && !after.is_some_and(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
    })
}

#[cfg(test)]
mod provider_argument_tests {
    use super::*;

    #[test]
    fn codex_parser_failure_becomes_typed_provider_argument_error() {
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("transcript.jsonl");
        let capture = TranscriptCapture::with_config(&transcript, Default::default());
        std::fs::write(
            provider_stderr_path(&transcript),
            format!(
                "error: unexpected argument '--bad' found\n{}\n\nUsage: codex exec [OPTIONS] [PROMPT]",
                "x".repeat(PROVIDER_ARGUMENT_DIAGNOSTIC_LIMIT * 2)
            ),
        )
        .unwrap();

        let completion = classify_codex_provider_argument_failure(
            CoderRunCompletion::terminal_only(Ok(2)),
            Some(&capture),
            &["--bad".to_string()],
        );
        let error = completion.terminal.expect_err("parser failure is typed");
        let typed = error.downcast_ref::<ProviderArgumentError>().unwrap();
        assert_eq!(typed.provider, CoderKind::Codex);
        assert_eq!(typed.exit_status, 2);
        assert_eq!(typed.invocation, "--bad");
        assert!(typed.diagnostic.len() <= PROVIDER_ARGUMENT_DIAGNOSTIC_LIMIT);
    }

    #[test]
    fn codex_non_parser_failure_keeps_exit_status() {
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("transcript.jsonl");
        let capture = TranscriptCapture::with_config(&transcript, Default::default());
        std::fs::write(provider_stderr_path(&transcript), "provider unavailable\n").unwrap();

        let completion = classify_codex_provider_argument_failure(
            CoderRunCompletion::terminal_only(Ok(2)),
            Some(&capture),
            &["--bad".to_string()],
        );
        assert_eq!(completion.terminal.unwrap(), 2);
    }

    #[test]
    fn codex_parser_failure_for_unconfigured_argument_keeps_exit_status() {
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("transcript.jsonl");
        let capture = TranscriptCapture::with_config(&transcript, Default::default());
        std::fs::write(
            provider_stderr_path(&transcript),
            "error: unexpected argument '--provider-internal' found\n\nUsage: codex exec [OPTIONS] [PROMPT]",
        )
        .unwrap();

        let completion = classify_codex_provider_argument_failure(
            CoderRunCompletion::terminal_only(Ok(2)),
            Some(&capture),
            &["--configured-pass-through".to_string()],
        );

        assert_eq!(completion.terminal.unwrap(), 2);
    }

    #[test]
    fn claude_and_pi_parser_failures_become_typed_provider_argument_errors() {
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("transcript.jsonl");
        let capture = TranscriptCapture::with_config(&transcript, Default::default());

        for (provider, classify, stderr) in [
            (
                CoderKind::Claude,
                classify_claude_provider_argument_failure
                    as fn(
                        CoderRunCompletion,
                        Option<&TranscriptCapture<'_>>,
                        &[String],
                    ) -> CoderRunCompletion,
                "error: unknown option '--bad'\nUsage: claude [options]",
            ),
            (
                CoderKind::Pi,
                classify_pi_provider_argument_failure
                    as fn(
                        CoderRunCompletion,
                        Option<&TranscriptCapture<'_>>,
                        &[String],
                    ) -> CoderRunCompletion,
                "Unknown option: --bad\nUsage: pi [options]",
            ),
        ] {
            std::fs::write(provider_stderr_path(&transcript), stderr).unwrap();
            let completion = classify(
                CoderRunCompletion::terminal_only(Ok(2)),
                Some(&capture),
                &["--bad".to_string()],
            );
            let error = completion.terminal.expect_err("parser failure is typed");
            let typed = error.downcast_ref::<ProviderArgumentError>().unwrap();
            assert_eq!(typed.provider, provider);
            assert_eq!(typed.exit_status, 2);
            assert_eq!(typed.invocation, "--bad");
            assert!(typed.diagnostic.len() <= PROVIDER_ARGUMENT_DIAGNOSTIC_LIMIT);

            std::fs::write(provider_stderr_path(&transcript), "provider unavailable\n").unwrap();
            let generic = classify(
                CoderRunCompletion::terminal_only(Ok(2)),
                Some(&capture),
                &["--bad".to_string()],
            );
            assert_eq!(generic.terminal.unwrap(), 2);
        }
    }
}

/// Pi (pi.dev) coding agent backed by a local vllm-mlx model.
pub struct PiCode {
    pub sandbox_profile: Option<String>,
    pub trusted_sandbox: bool,
    pub model_override: Option<String>,
}

impl PiCode {
    /// Build Pi's foreground interface inside an already confined Task terminal.
    /// Explicit extension and session paths keep the input and evidence bridge
    /// bound to this invocation.
    pub fn native_task_command_in_terminal(
        &self,
        working_dir: &Path,
        private_home: &Path,
        extension: &Path,
        session_file: &Path,
        thinking: &str,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Command> {
        if !private_home.is_absolute() || !private_home.is_dir() {
            bail!("native Pi Task requires an existing private home");
        }
        CoderKind::Pi.validate_native_mapping(self.model_override.as_deref(), Some(thinking))?;
        if !extension.is_file()
            || !extension
                .canonicalize()?
                .starts_with(private_home.canonicalize()?)
        {
            bail!("native Pi Task requires its owned extension inside the private home");
        }
        if !session_file.is_absolute() || !session_file.starts_with(private_home) {
            bail!("native Pi Task requires a session in its private home");
        }
        let mut command = Command::new("pi");
        command.current_dir(working_dir);
        command.env("HOME", private_home);
        command.env("PI_CODING_AGENT_DIR", private_home);
        command.args(["--provider", "local-openai"]);
        command.args(["--model", self.model_override.as_deref().unwrap()]);
        command.args(["--thinking", thinking]);
        command.arg("--no-extensions");
        command.arg("--extension").arg(extension);
        command.arg("--session").arg(session_file);
        command.arg("--approve");
        command.args(["--append-system-prompt", system_prompt]);
        command.arg(prompt);
        Ok(command)
    }

    fn effective_model(&self) -> String {
        self.model_override.clone().unwrap_or_else(pi_model)
    }

    fn build_command(&self, working_dir: &Path) -> Command {
        let model = self.effective_model();
        if let Some(ref profile) = self.sandbox_profile {
            let mut cmd = Command::new(if self.trusted_sandbox {
                trusted_sandbox_executable()
            } else {
                "sandbox-exec"
            });
            if self.trusted_sandbox {
                restrict_trusted_coder_env(&mut cmd);
            }
            cmd.args(["-f", profile]);
            cmd.arg("pi");
            cmd.args(["--provider", "local-openai"]);
            cmd.args(["--model", &model]);
            cmd.current_dir(working_dir);
            cmd
        } else {
            let mut cmd = Command::new("pi");
            cmd.args(["--provider", "local-openai"]);
            cmd.args(["--model", &model]);
            cmd.current_dir(working_dir);
            cmd
        }
    }
}

impl Coder for PiCode {
    fn run(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        transcript_file: Option<&Path>,
    ) -> Result<i32> {
        let capture =
            transcript_file.map(|path| TranscriptCapture::with_config(path, Default::default()));
        self.run_captured(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture.as_ref(),
        )
    }

    fn run_captured(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> Result<i32> {
        self.run_captured_reported(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        )
        .into_result()
    }

    fn run_captured_reported(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> CoderRunCompletion {
        let want_transcript = capture.is_some();
        let transcript_file = capture.map(|c| c.path);
        let config = capture.map(|c| c.config.clone()).unwrap_or_default();
        classify_pi_provider_argument_failure(
            run_with_transcript_retrying_reported(
                || {
                    let mut cmd = self.build_command(working_dir);
                    apply_coder_env(&mut cmd, extra_env);
                    if want_transcript {
                        cmd.args(["--mode", "json"]);
                    }
                    cmd.args(["--thinking", "off"]);
                    cmd.args(["--append-system-prompt", system_prompt]);
                    cmd.args(["-p", prompt]);
                    cmd.args(extra_args);
                    cmd
                },
                transcript_file,
                &config,
                &crate::notify::notify,
                &real_credential_refresh,
                false,
                None,
            ),
            capture,
            extra_args,
        )
    }

    fn run_interactive(
        &self,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<i32> {
        let mut cmd = self.build_command(working_dir);
        apply_coder_env(&mut cmd, extra_env);
        cmd.args(["--thinking", "off"]);
        cmd.args(["--append-system-prompt", system_prompt]);
        cmd.args(extra_args);

        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

/// OpenCode v2 invoked through its non-interactive `run` command.
///
/// Autonomous launches always request `--standalone`. Without it, OpenCode
/// attaches to the operator's shared background server and tool execution
/// happens outside Fluent's Seatbelt boundary.
pub struct OpencodeCode {
    pub sandbox_profile: Option<String>,
    pub trusted_sandbox: bool,
    pub model_override: Option<String>,
}

impl OpencodeCode {
    fn effective_model(&self) -> Option<String> {
        self.model_override
            .clone()
            .filter(|model| !model.trim().is_empty())
            .or_else(opencode_model)
    }

    fn build_command(&self, working_dir: &Path) -> Command {
        if let Some(profile) = &self.sandbox_profile {
            let mut cmd = Command::new(if self.trusted_sandbox {
                trusted_sandbox_executable()
            } else {
                "sandbox-exec"
            });
            cmd.args(["-f", profile]);
            cmd.arg("opencode");
            cmd.current_dir(working_dir);
            cmd
        } else {
            let mut cmd = Command::new("opencode");
            cmd.current_dir(working_dir);
            cmd
        }
    }

    fn build_run_command(
        &self,
        working_dir: &Path,
        session: CoderSession<'_>,
        system_prompt: &str,
        prompt: &str,
        capture_transcript: bool,
    ) -> Command {
        let mut cmd = self.build_command(working_dir);
        restrict_trusted_coder_env(&mut cmd);
        cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
        cmd.env_remove("CODEX_API_KEY");
        for key in OPENCODE_PROVIDER_ENV_KEYS {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.arg("run");
        cmd.arg("--standalone");
        cmd.args(["--auto", "--agent", "build"]);
        // Autonomous work must not attempt self-updates or download language
        // servers from inside the role sandbox.
        cmd.env("OPENCODE_DISABLE_AUTOUPDATE", "1");
        cmd.env("OPENCODE_DISABLE_LSP_DOWNLOAD", "1");
        if capture_transcript {
            cmd.args(["--format", "json"]);
        }
        if let Some(model) = self.effective_model() {
            cmd.args(["--model", &model]);
        }
        let resume = matches!(session, CoderSession::Resume(_));
        if let CoderSession::Resume(session_id) = session {
            cmd.args(["--session", session_id]);
        }
        if resume {
            cmd.arg(format!("{OPENCODE_CONTINUATION_PROMPT}\n\n{prompt}"));
        } else {
            cmd.arg(format!("{system_prompt}\n\n---\n\n{prompt}"));
        }
        cmd
    }

    fn build_interactive_command(&self, working_dir: &Path, prompt: &str) -> Command {
        let mut cmd = self.build_command(working_dir);
        cmd.arg("--standalone");
        if let Some(model) = self.effective_model() {
            cmd.args(["--model", &model]);
        }
        if !prompt.trim().is_empty() {
            cmd.args(["--prompt", prompt]);
        }
        cmd
    }
}

impl Coder for OpencodeCode {
    fn run(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        transcript_file: Option<&Path>,
    ) -> Result<i32> {
        let capture =
            transcript_file.map(|path| TranscriptCapture::with_config(path, Default::default()));
        self.run_captured(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture.as_ref(),
        )
    }

    fn run_captured(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> Result<i32> {
        self.run_captured_reported(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
        )
        .into_result()
    }

    fn run_captured_reported(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
    ) -> CoderRunCompletion {
        self.run_captured_reported_session(
            prompt,
            system_prompt,
            working_dir,
            extra_args,
            extra_env,
            capture,
            CoderSession::Ephemeral,
        )
    }

    fn run_captured_reported_session(
        &self,
        prompt: &str,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
        capture: Option<&TranscriptCapture<'_>>,
        session: CoderSession<'_>,
    ) -> CoderRunCompletion {
        if !extra_args.is_empty() {
            return CoderRunCompletion::terminal_only(Err(anyhow::anyhow!(
                "OpenCode does not accept provider pass-through arguments"
            )));
        }
        let want_transcript = capture.is_some();
        let transcript_file = capture.map(|c| c.path);
        let config = capture.map(|c| c.config.clone()).unwrap_or_default();
        run_with_transcript_retrying_reported(
            || {
                let mut cmd = self.build_run_command(
                    working_dir,
                    session,
                    system_prompt,
                    prompt,
                    want_transcript,
                );
                apply_coder_env(&mut cmd, extra_env);
                cmd
            },
            transcript_file,
            &config,
            &crate::notify::notify,
            &real_credential_refresh,
            false,
            None,
        )
    }

    fn run_interactive(
        &self,
        system_prompt: &str,
        working_dir: &Path,
        extra_args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<i32> {
        anyhow::ensure!(
            extra_args.is_empty(),
            "OpenCode does not accept provider pass-through arguments"
        );
        let mut cmd = self.build_interactive_command(working_dir, system_prompt);
        apply_coder_env(&mut cmd, extra_env);

        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

/// How often the supervisor polls the child and pump for a terminal outcome.
/// It is a correctness poll for capture failure, not a stale-session timer.
const SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// A serializable projection of a [`ProcessOpError`] for the durable supervision
/// sidecar: the failed operation, its OS `ErrorKind`, errno, and original message, so
/// the diagnostic persisted at a role artifact boundary is lossless.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessOpDiagnostic {
    pub operation: String,
    pub kind: Option<String>,
    pub errno: Option<i32>,
    pub message: Option<String>,
}

impl ProcessOpDiagnostic {
    fn from_process_op_error(err: &ProcessOpError) -> Self {
        Self {
            operation: err.op.to_string(),
            kind: err.kind.map(|k| format!("{k:?}")),
            errno: err.errno,
            message: err.message.clone(),
        }
    }
}

/// A truthful per-launch group-sweep disposition. It distinguishes the states an
/// `Option<ProcessOpDiagnostic>` would collapse: a delivered SIGKILL, an already-gone
/// group, a sweep that was never attempted, an identity-lost leader (`ECHILD` — the
/// group is NOT proven gone), and an unconfirmed sweep retaining its OS error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GroupSweepDisposition {
    /// SIGKILL was delivered to the group: its descendants are gone.
    Delivered,
    /// The group was already gone (`ESRCH`): nothing remained to sweep.
    AlreadyGone,
    /// No sweep was attempted on this launch (no cleanup ran).
    NotAttempted,
    /// The leader's identity was already lost (`ECHILD`): it was NEITHER signaled nor
    /// reaped to avoid a recycled PID, and the group is NOT proven gone.
    IdentityLost,
    /// The group signal failed for another reason; the group is not verifiably swept.
    Unconfirmed(ProcessOpDiagnostic),
}

impl GroupSweepDisposition {
    /// Whether this disposition proves the group and its descendants are gone, so there
    /// is nothing worth persisting. `IdentityLost` and `Unconfirmed` are NOT clean.
    pub fn is_clean(&self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::AlreadyGone | Self::NotAttempted
        )
    }

    /// Whether cleanup positively established that the process group and every
    /// descendant are gone. Unlike a normal coder finalization, a refresh probe
    /// cannot proceed with an unconfirmed group because it has no durable
    /// supervision report to preserve that uncertainty.
    pub fn is_verified_swept(&self) -> bool {
        matches!(self, Self::Delivered | Self::AlreadyGone)
    }
}

/// One launch's supervision outcome: its reaped exit code (when reaped) and its
/// truthful group-sweep disposition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoderLaunchSupervision {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub exit_code: Option<i32>,
    pub group_sweep: GroupSweepDisposition,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub provider_liveness: Option<ProviderLivenessIntervention>,
}

/// One automatic provider-liveness intervention, persisted with the launch's
/// cleanup result in `coder-supervision.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderLivenessIntervention {
    pub provider: String,
    pub timeout_ms: u64,
    pub idle_ms: u64,
    pub session_id: String,
    pub phase: String,
    pub last_event: String,
    pub last_progress_at_ms: u64,
}

impl CoderLaunchSupervision {
    fn is_clean(&self) -> bool {
        self.group_sweep.is_clean() && self.provider_liveness.is_none()
    }
}

/// The ORDERED per-launch coder supervision report surfaced from the supervisor so a
/// group-sweep diagnostic reaches the role artifact boundary rather than being dropped
/// with the `ManagedChild`. It retains EVERY auth/rate-limit phase's launch in order,
/// so an earlier phase's unconfirmed sweep is never dropped by a later clean retry.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoderSupervisionReport {
    pub launches: Vec<CoderLaunchSupervision>,
}

impl CoderSupervisionReport {
    /// A single-launch report from the supervisor.
    fn of_launch(launch: CoderLaunchSupervision) -> Self {
        Self {
            launches: vec![launch],
        }
    }

    /// Append a later phase's launches after the earlier ones, preserving order.
    fn extend_ordered(&mut self, other: CoderSupervisionReport) {
        self.launches.extend(other.launches);
    }

    /// Whether every launch's sweep is clean, so there is nothing worth persisting.
    pub fn is_clean(&self) -> bool {
        self.launches.iter().all(CoderLaunchSupervision::is_clean)
    }
}

/// A coder run's terminal outcome paired with its ordered per-launch supervision report.
/// The legacy `run_captured -> Result<i32>` entry points delegate through `into_result`,
/// discarding the report; the reported entry points persist it at the role boundary.
pub struct CoderRunCompletion {
    pub terminal: Result<i32>,
    pub report: CoderSupervisionReport,
}

impl CoderRunCompletion {
    /// A completion carrying a terminal outcome and no supervision launch — used by
    /// external coders and the spawn-error paths that never supervised a child.
    fn terminal_only(terminal: Result<i32>) -> Self {
        Self {
            terminal,
            report: CoderSupervisionReport::default(),
        }
    }

    /// Discard the report and return the terminal outcome for the legacy callers.
    pub(crate) fn into_result(self) -> Result<i32> {
        self.terminal
    }
}

/// The durable per-launch supervision sidecar filename written beside a role's other
/// transcript artifacts.
pub(crate) const CODER_SUPERVISION_SIDECAR: &str = "coder-supervision.json";

/// A per-process sequence so concurrent sidecar writes into distinct artifact dirs (or
/// a retried write into the same one) never collide on a fixed temp name.
static SIDECAR_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A failure to persist the coder supervision sidecar at a role artifact boundary. It
/// is a NON-retryable infrastructure fault: the coder already ran, so relaunching it
/// through the generic retry budget would repeat its side effects. It stays a
/// downcastable typed error, and exposes the underlying cause through `Error::source`,
/// so a role boundary composes it without masking the primary or truncating its chain.
#[derive(Debug)]
pub struct SupervisionSidecarError(anyhow::Error);

impl std::fmt::Display for SupervisionSidecarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to persist coder supervision sidecar: {:#}",
            self.0
        )
    }
}

impl std::error::Error for SupervisionSidecarError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Choose whether to retain clean reports as evidence alongside diagnostics.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SupervisionReportRetention {
    NonClean,
    All,
}

/// Persist a supervision report as `coder-supervision.json` in the role artifact
/// directory, written atomically via a unique temp file and rename. Return a typed
/// non-retryable error when storage obstructs the write.
fn persist_coder_supervision(
    report: &CoderSupervisionReport,
    artifact_dir: &Path,
) -> Result<(), SupervisionSidecarError> {
    let write = || -> Result<()> {
        std::fs::create_dir_all(artifact_dir)
            .with_context(|| format!("create artifact dir {}", artifact_dir.display()))?;
        let json = serde_json::to_vec_pretty(report)?;
        let seq = SIDECAR_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = artifact_dir.join(format!(
            ".{CODER_SUPERVISION_SIDECAR}.{}.{seq}.tmp",
            std::process::id()
        ));
        std::fs::write(&tmp, &json).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, artifact_dir.join(CODER_SUPERVISION_SIDECAR))
            .with_context(|| "rename supervision sidecar into place".to_string())?;
        Ok(())
    };
    write().map_err(SupervisionSidecarError)
}

/// Persist the coder's non-clean supervision report at the role artifact boundary,
/// then return its terminal outcome.
pub(crate) fn finish_supervised_coder_run(
    completion: CoderRunCompletion,
    artifact_dir: &Path,
) -> Result<i32> {
    finish_supervised_coder_run_with_retention(
        completion,
        artifact_dir,
        SupervisionReportRetention::NonClean,
    )
}

/// Persist the requested supervision evidence, then return the terminal outcome.
/// Claude Writers retain clean reports to prove settlement during session recovery.
/// A sidecar obstruction is composed as a typed non-retryable
/// secondary — onto the run error if the run also failed, or returned as the error if
/// the run succeeded — so the group-sweep diagnostic is never silently dropped and the
/// already-run coder is never relaunched.
pub(crate) fn finish_supervised_coder_run_with_retention(
    completion: CoderRunCompletion,
    artifact_dir: &Path,
    retention: SupervisionReportRetention,
) -> Result<i32> {
    let sidecar = if retention == SupervisionReportRetention::All || !completion.report.is_clean() {
        persist_coder_supervision(&completion.report, artifact_dir)
    } else {
        Ok(())
    };
    match (completion.terminal, sidecar) {
        (Ok(code), Ok(())) => Ok(code),
        (Ok(_), Err(sidecar_err)) => Err(anyhow::Error::new(sidecar_err)),
        (Err(run_err), Ok(())) => Err(run_err),
        // Keep the typed primary as the base of the context chain (still downcastable)
        // and attach the typed sidecar error as a downcastable secondary.
        (Err(run_err), Err(sidecar_err)) => Err(run_err.context(sidecar_err)),
    }
}

/// A test-only `Result<i32>` wrapper over [`run_with_transcript_reported`], discarding
/// the supervision report for tests that only assert the terminal outcome.
#[cfg(test)]
fn run_with_transcript(
    cmd: Command,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
) -> Result<i32> {
    run_with_transcript_reported(cmd, transcript_file, config, None).into_result()
}

/// Run a command, optionally draining stdout into a transcript file through the
/// byte-oriented pump configured by `config`. When `transcript_file` is `None`, stdout
/// inherits from the parent process. Returns both the terminal outcome AND the
/// per-launch supervision report, so the group-sweep diagnostic reaches the role
/// artifact boundary instead of being dropped with the `ManagedChild`.
///
/// The child is owned by a [`CoderSupervisor`] guard from the instant it is spawned —
/// before stdout is taken and before the pump thread is spawned — so any failure or
/// panic in that window still terminates and reaps the coder process group rather than
/// leaking a live child. The supervision launch is read AFTER the outcome settles (on
/// every exit path, including setup-error), so a retained diagnostic always surfaces.
fn run_with_transcript_reported(
    mut cmd: Command,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
    deadline: Option<SupervisionDeadline>,
) -> CoderRunCompletion {
    restrict_test_provider_credentials(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    match transcript_file {
        Some(path) => {
            let stderr_path = provider_stderr_path(path);
            let stderr = match File::create(&stderr_path) {
                Ok(file) => file,
                Err(error) => {
                    return CoderRunCompletion::terminal_only(Err(anyhow::Error::new(
                        crate::transcript_pump::TranscriptPumpError::new(format!(
                            "preparing provider stderr artifact {}: {error}",
                            stderr_path.display()
                        )),
                    )));
                }
            };
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::from(stderr));
            let child = match crate::execution::spawn(&mut cmd, path) {
                Ok(child) => child,
                Err(err) => return CoderRunCompletion::terminal_only(Err(err.into())),
            };
            let child_id = child.id();
            // Own the child immediately: from here every exit path — a missing
            // stdout, a failed pump-thread spawn, or a `?` return — terminates and
            // reaps the coder group through the guard's cleanup.
            let mut supervisor = CoderSupervisor::new(child, child_id);
            if let Err(error) = supervisor.track_execution(path) {
                let terminal = Err(supervisor.finalize_setup_error(error));
                let terminal = supervisor.settle_execution(terminal);
                return CoderRunCompletion {
                    report: CoderSupervisionReport::of_launch(supervisor.launch_supervision()),
                    terminal,
                };
            }

            // Finalize any stdout/pump SETUP failure explicitly through the managed
            // child — composing the setup error with any cleanup failure — rather
            // than escaping via `?` and leaving the sweep/reap (and its outcome) to
            // Drop. The supervision report is read AFTER the outcome settles, so even a
            // setup-error path surfaces any retained group-sweep diagnostic.
            let stdout = match supervisor.take_stdout() {
                Some(stdout) => stdout,
                None => {
                    let terminal = Err(supervisor
                        .finalize_setup_error(anyhow::anyhow!("coder stdout was not piped")));
                    let terminal = supervisor.settle_execution(terminal);
                    return CoderRunCompletion {
                        report: CoderSupervisionReport::of_launch(supervisor.launch_supervision()),
                        terminal,
                    };
                }
            };
            let status_path = crate::transcript_pump::status_path_for(path);
            let pump = match crate::transcript_pump::spawn_pump(
                stdout,
                path.to_path_buf(),
                Some(status_path),
                crate::transcript_pump::console_preview_sink(),
                config.clone(),
            ) {
                Ok(pump) => pump,
                Err(err) => {
                    let terminal = Err(supervisor.finalize_setup_error(anyhow::Error::new(err)));
                    let terminal = supervisor.settle_execution(terminal);
                    return CoderRunCompletion {
                        report: CoderSupervisionReport::of_launch(supervisor.launch_supervision()),
                        terminal,
                    };
                }
            };
            supervisor.attach_pump(pump);
            let supervised = supervisor.supervise(deadline);
            let terminal = supervisor.settle_execution(supervised);
            CoderRunCompletion {
                report: CoderSupervisionReport::of_launch(supervisor.launch_supervision()),
                terminal,
            }
        }
        None => {
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => return CoderRunCompletion::terminal_only(Err(err.into())),
            };
            let child_id = child.id();
            let mut supervisor = CoderSupervisor::new(child, child_id);
            let terminal = supervisor.wait_no_pump();
            CoderRunCompletion {
                report: CoderSupervisionReport::of_launch(supervisor.launch_supervision()),
                terminal,
            }
        }
    }
}

#[cfg(test)]
#[test]
fn captured_run_routes_provider_stderr_to_task_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "printf 'transcript record\\n'; printf 'provider diagnostic\\n' >&2",
    ]);

    let exit = run_with_transcript(
        command,
        Some(&transcript),
        &crate::transcript_pump::TranscriptPumpConfig::default(),
    )
    .unwrap();

    assert_eq!(exit, 0);
    assert_eq!(
        std::fs::read_to_string(&transcript).unwrap(),
        "transcript record\n"
    );
    assert_eq!(
        std::fs::read_to_string(provider_stderr_path(&transcript)).unwrap(),
        "provider diagnostic\n"
    );
}

#[cfg(all(test, unix))]
#[test]
fn safe_claude_no_progress_launch_is_terminated_and_typed() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "printf '%s\n' '{\"type\":\"system\",\"subtype\":\"init\"}' '{\"type\":\"system\",\"subtype\":\"api_retry\",\"retry_delay_ms\":5000}'; sleep 5",
    ]);
    let started = Instant::now();

    let completion = run_with_transcript_reported(
        command,
        Some(&transcript),
        &crate::transcript_pump::TranscriptPumpConfig::default(),
        Some(SupervisionDeadline::ClaudeNoProgress(
            Duration::from_millis(100),
        )),
    );

    let error = completion.terminal.unwrap_err();
    assert!(error.is::<ClaudeNoProgressTimeoutError>());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the process group must be stopped promptly"
    );
    assert!(
        std::fs::read_to_string(&transcript)
            .unwrap()
            .contains("api_retry")
    );
}

#[cfg(all(test, unix))]
#[test]
fn claude_assistant_progress_disables_no_progress_termination() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "printf '%s\n' '{\"type\":\"assistant\",\"message\":{}}'; sleep 1; exit 0",
    ]);

    let completion = run_with_transcript_reported(
        command,
        Some(&transcript),
        &crate::transcript_pump::TranscriptPumpConfig::default(),
        Some(SupervisionDeadline::ClaudeNoProgress(
            Duration::from_millis(300),
        )),
    );

    assert_eq!(completion.terminal.unwrap(), 0);
}

#[cfg(all(test, unix))]
#[test]
fn partial_claude_record_at_deadline_disables_no_progress_termination() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "printf '%s' '{\"type\":\"assistant\"'; sleep 1; exit 0",
    ]);

    let completion = run_with_transcript_reported(
        command,
        Some(&transcript),
        &crate::transcript_pump::TranscriptPumpConfig::default(),
        Some(SupervisionDeadline::ClaudeNoProgress(
            Duration::from_millis(300),
        )),
    );

    assert_eq!(completion.terminal.unwrap(), 0);
}

#[cfg(test)]
#[test]
fn captured_run_refuses_to_launch_without_provider_stderr_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("missing/transcript.jsonl");
    let marker = dir.path().join("provider-started");
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "printf started > \"$1\"", "sh"])
        .arg(&marker);

    let error = run_with_transcript(
        command,
        Some(&transcript),
        &crate::transcript_pump::TranscriptPumpConfig::default(),
    )
    .expect_err("the provider must not launch without its stderr artifact");

    assert!(error.is::<crate::transcript_pump::TranscriptPumpError>());
    assert!(
        !marker.exists(),
        "the provider command must not have started"
    );
}

/// Keep release fixtures from passing operator credentials through a test-owned
/// coder process. The opt-in marker makes this seam inert in production builds
/// and in tests that intentionally exercise provider readiness wiring.
#[cfg(feature = "test-support")]
fn restrict_test_provider_credentials(cmd: &mut Command) {
    if std::env::var_os("FLUENT_TEST_HERMETIC_PROVIDERS").is_none() {
        return;
    }
    let permitted = std::env::var("FLUENT_TEST_FIXTURE_PROVIDER_CREDENTIAL")
        .ok()
        .filter(|name| {
            matches!(
                name.as_str(),
                "ANTHROPIC_API_KEY"
                    | "ANTHROPIC_AUTH_TOKEN"
                    | "CLAUDE_CODE_OAUTH_TOKEN"
                    | "OPENAI_API_KEY"
                    | "PI_API_KEY"
            )
        });
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "OPENAI_API_KEY",
        "PI_API_KEY",
    ] {
        if permitted.as_deref() != Some(name) {
            cmd.env_remove(name);
        }
    }
}

#[cfg(not(feature = "test-support"))]
fn restrict_test_provider_credentials(_: &mut Command) {}

/// A failed process operation, retaining WHICH syscall failed, the OS [`ErrorKind`],
/// the errno, and the ORIGINAL OS message, so a cleanup diagnostic is lossless — it
/// names the operation and its structured category and message rather than collapsing
/// every failure into a bare `false`/`None` or an opaque code. It OWNS the message, so
/// it is `Clone` but not `Copy`; the outcome enums that embed it (`GroupSweep`,
/// `CleanupError`) are `Clone` too. The kind/message are recoverable structurally from
/// the returned/durable diagnostic, not only from the rendered text.
///
/// [`ErrorKind`]: std::io::ErrorKind
#[derive(Debug, Clone)]
struct ProcessOpError {
    op: &'static str,
    errno: Option<i32>,
    kind: Option<std::io::ErrorKind>,
    message: Option<String>,
}

impl ProcessOpError {
    /// Retain the full structured payload of a failed syscall from its `io::Error`:
    /// the errno, the `ErrorKind`, and the original OS message.
    fn from_io(op: &'static str, err: &std::io::Error) -> Self {
        Self {
            op,
            errno: err.raw_os_error(),
            kind: Some(err.kind()),
            message: Some(err.to_string()),
        }
    }

    /// A structured outcome for a state with no underlying OS error: an id out of
    /// range, a signal not attempted, or a group that was never swept.
    fn without_os_error(op: &'static str) -> Self {
        Self {
            op,
            errno: None,
            kind: None,
            message: None,
        }
    }

    /// The structured OS `ErrorKind`, recoverable from the returned/durable diagnostic
    /// without parsing the rendered message.
    #[cfg(test)]
    fn kind(&self) -> Option<std::io::ErrorKind> {
        self.kind
    }

    /// The original OS message, recoverable from the returned/durable diagnostic.
    #[cfg(test)]
    fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

impl std::fmt::Display for ProcessOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.op)?;
        match &self.message {
            // Prefer the retained original OS message; it already includes the errno.
            Some(message) => write!(f, ": {message}")?,
            None => {
                if let Some(errno) = self.errno {
                    write!(f, " (os error {errno})")?;
                }
            }
        }
        // Append the structured error category when known, so the durable diagnostic
        // carries the OS `ErrorKind` itself, not only its rendered message.
        if let Some(kind) = self.kind {
            write!(f, " [{kind:?}]")?;
        }
        Ok(())
    }
}

/// The result of sweeping the leader's process group. Both success arms prove the
/// group has no live members left to signal; `Failed` retains the OS error, so a
/// group that was not verifiably swept is a lossless structured outcome rather than
/// a heuristic guess derived from the leader's observed exit.
#[derive(Debug, Clone)]
enum GroupSweep {
    /// SIGKILL was delivered to the group.
    Delivered,
    /// The group was already gone (`ESRCH`): nothing remained to sweep.
    AlreadyGone,
    /// The signal failed for another reason; the group is not verifiably swept.
    Failed(ProcessOpError),
}

impl GroupSweep {
    /// Whether the group is verifiably swept — the signal landed, or the group was
    /// already gone. This is authoritative, never inferred from the leader's exit.
    fn swept(&self) -> bool {
        matches!(self, GroupSweep::Delivered | GroupSweep::AlreadyGone)
    }
}

/// Kill the coder's process group. The child was launched as its own process-group
/// leader, so killing the group sweeps descendants that could otherwise race a
/// managed import. Returns a structured [`GroupSweep`] retaining the OS error on a
/// genuine failure.
#[cfg(unix)]
fn terminate_process_group(leader: u32) -> GroupSweep {
    let Ok(process_group) = i32::try_from(leader) else {
        return GroupSweep::Failed(ProcessOpError::without_os_error(
            "process group id out of range",
        ));
    };
    let rc = unsafe { libc::kill(-process_group, libc::SIGKILL) };
    if rc == 0 {
        return GroupSweep::Delivered;
    }
    let os_error = std::io::Error::last_os_error();
    if os_error.raw_os_error() == Some(libc::ESRCH) {
        GroupSweep::AlreadyGone
    } else {
        GroupSweep::Failed(ProcessOpError::from_io("kill process group", &os_error))
    }
}

/// Classify the one macOS result that means an exited, still-waitable group
/// leader has no signalable members. macOS returns `EPERM` rather than `ESRCH`
/// when `killpg` sees only that zombie leader. If any live same-user descendant
/// remains, the signal is deliverable and `killpg` returns success, so that path
/// stays a real delivered sweep. Every other error remains unconfirmed.
fn classify_group_sweep_after_observation(
    observation: ExitObservation,
    sweep: GroupSweep,
) -> GroupSweep {
    #[cfg(target_os = "macos")]
    if observation == ExitObservation::Exited
        && matches!(
            &sweep,
            GroupSweep::Failed(error) if error.errno == Some(libc::EPERM)
        )
    {
        return GroupSweep::AlreadyGone;
    }
    sweep
}

#[cfg(not(unix))]
fn terminate_process_group(_leader: u32) -> GroupSweep {
    GroupSweep::Delivered
}

/// Read the originating pid from a `siginfo_t` filled by `waitid`. The field is a
/// union accessor on Linux and a plain field on the BSD-derived platforms.
#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn siginfo_pid(info: &libc::siginfo_t) -> libc::pid_t {
    unsafe { info.si_pid() }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
unsafe fn siginfo_pid(info: &libc::siginfo_t) -> libc::pid_t {
    info.si_pid
}

/// Observe whether the leader has exited WITHOUT reaping it, so its PID keeps
/// pinning the process-group identity until the group has been swept. `block`
/// waits for the exit; otherwise it polls. `WNOWAIT` leaves the zombie waitable so
/// a later `Child::wait` still reaps it exactly once.
#[cfg(unix)]
fn observe_exit(pid: u32, block: bool) -> ExitObservation {
    let Ok(pid_t) = i32::try_from(pid) else {
        return ExitObservation::Unknown;
    };
    let mut flags = libc::WEXITED | libc::WNOWAIT;
    if !block {
        flags |= libc::WNOHANG;
    }
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::waitid(libc::P_PID, pid_t as libc::id_t, &mut info, flags) };
        if rc != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            // Retry an interrupted syscall rather than losing the observation.
            if errno == Some(libc::EINTR) {
                continue;
            }
            // ECHILD means the leader was already reaped: its PID/PGID identity is
            // gone, distinct from an unobservable or unsupported state.
            if errno == Some(libc::ECHILD) {
                return ExitObservation::IdentityLost;
            }
            return ExitObservation::Unknown;
        }
        // Under WNOHANG with no state change, `si_pid` stays zero.
        let si_pid = unsafe { siginfo_pid(&info) };
        return if si_pid == 0 {
            ExitObservation::Running
        } else {
            ExitObservation::Exited
        };
    }
}

#[cfg(not(unix))]
fn observe_exit(_pid: u32, _block: bool) -> ExitObservation {
    ExitObservation::Unknown
}

/// Whether the leader process has been observed to exit, without reaping it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExitObservation {
    /// The leader is still running.
    Running,
    /// The leader has exited and is waitable, but has not been reaped, so its PID
    /// still pins the process-group identity.
    Exited,
    /// The leader's identity was lost (`ECHILD`: already reaped), so it can no longer
    /// be observed or reaped — kept distinct from an unobservable/unsupported state.
    IdentityLost,
    /// The exit state could not be observed (no platform support, or a transient error).
    Unknown,
}

/// The process operations a [`ManagedChild`] performs, behind a narrow seam so
/// cleanup ordering and failure paths are deterministically testable without real
/// processes.
trait LeaderProcess: Send {
    fn id(&self) -> u32;
    fn take_stdout(&mut self) -> Option<std::process::ChildStdout>;
    /// Non-blocking: observe leader exit without reaping (identity stays pinned).
    fn poll_exit(&mut self) -> ExitObservation;
    /// Block until the leader exits, without reaping it.
    fn wait_exit(&mut self) -> ExitObservation;
    /// SIGKILL the leader's whole process group, returning a structured sweep result
    /// that retains the OS error on a genuine failure.
    fn signal_group(&mut self, observation: ExitObservation) -> GroupSweep;
    /// SIGKILL the direct leader — the fallback when a verified group signal fails.
    /// `Err` retains the operation and OS error.
    fn kill_leader(&mut self) -> Result<(), ProcessOpError>;
    /// Reap the leader exactly once, returning its exit code, or a structured error
    /// retaining the failed operation and OS error.
    fn reap(&mut self) -> Result<i32, ProcessOpError>;
}

/// The production leader: a real child process launched as its own group leader.
struct SystemLeader {
    child: Child,
    id: u32,
    /// A cached exit code from a non-Unix poll (which must reap to observe), so the
    /// later `reap` returns it without a double wait. Unused on Unix, where
    /// `observe_exit` never reaps.
    cached_code: Option<i32>,
}

impl SystemLeader {
    fn new(child: Child, id: u32) -> Self {
        Self {
            child,
            id,
            cached_code: None,
        }
    }
}

impl LeaderProcess for SystemLeader {
    fn id(&self) -> u32 {
        self.id
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    fn poll_exit(&mut self) -> ExitObservation {
        #[cfg(unix)]
        {
            observe_exit(self.id, false)
        }
        #[cfg(not(unix))]
        {
            // Without `waitid`, observation must reap; cache the code for `reap`.
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.cached_code = Some(status.code().unwrap_or(1));
                    ExitObservation::Exited
                }
                Ok(None) => ExitObservation::Running,
                Err(_) => ExitObservation::Unknown,
            }
        }
    }

    fn wait_exit(&mut self) -> ExitObservation {
        #[cfg(unix)]
        {
            observe_exit(self.id, true)
        }
        #[cfg(not(unix))]
        {
            match self.child.wait() {
                Ok(status) => {
                    self.cached_code = Some(status.code().unwrap_or(1));
                    ExitObservation::Exited
                }
                Err(_) => ExitObservation::Unknown,
            }
        }
    }

    fn signal_group(&mut self, observation: ExitObservation) -> GroupSweep {
        classify_group_sweep_after_observation(observation, terminate_process_group(self.id))
    }

    fn kill_leader(&mut self) -> Result<(), ProcessOpError> {
        self.child
            .kill()
            .map_err(|err| ProcessOpError::from_io("kill leader", &err))
    }

    fn reap(&mut self) -> Result<i32, ProcessOpError> {
        if let Some(code) = self.cached_code {
            return Ok(code);
        }
        self.child
            .wait()
            .map(|status| status.code().unwrap_or(1))
            .map_err(|err| ProcessOpError::from_io("reap leader", &err))
    }
}

/// A cleanup step that could not be completed. It is a diagnostic outcome the
/// caller composes with any primary pump failure rather than discards, so a coder
/// that could not be terminated or reaped is never silently reported as clean.
#[derive(Debug, Clone)]
enum CleanupError {
    /// Neither the verified group signal nor the direct-child kill settled the
    /// group, so the coder cannot be guaranteed terminated. Retains both OS errors.
    NotTerminated {
        id: u32,
        signal: ProcessOpError,
        kill: ProcessOpError,
    },
    /// The leader could not be reaped; retains the reap operation's OS error.
    NotReaped { id: u32, source: ProcessOpError },
    /// The leader's identity was already lost (`ECHILD`: reaped out from under the
    /// managed child). Its PID/PGID may now be recycled, so it was deliberately NOT
    /// signaled or reaped — doing so could hit an unrelated process.
    IdentityLost { id: u32 },
}

impl std::fmt::Display for CleanupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CleanupError::NotTerminated { id, signal, kill } => {
                write!(
                    f,
                    "coder process {id} could not be terminated (group signal {signal} and direct kill {kill} both failed)"
                )
            }
            CleanupError::NotReaped { id, source } => {
                write!(f, "coder process {id} could not be reaped ({source})")
            }
            CleanupError::IdentityLost { id } => {
                write!(
                    f,
                    "coder process {id} identity was already lost (ECHILD); not signaled or reaped to avoid a recycled PID"
                )
            }
        }
    }
}

impl std::error::Error for CleanupError {}

/// Records each cleanup outcome so the terminal path stays truthful: an unsuccessful
/// reap remains incomplete (and can be retried), while a successful one makes
/// repeated cleanup a no-op.
#[derive(Default)]
struct CleanupOutcome {
    /// The structured group-sweep result, once attempted. A swept sweep is the only
    /// state that proves the group and its descendants are gone; a `Failed` sweep
    /// retains its OS error.
    group_signal: Option<GroupSweep>,
    /// The direct-child kill result, once attempted as a fallback. It terminates the
    /// leader but never proves the group was swept; `Err` retains its OS error.
    direct_kill: Option<Result<(), ProcessOpError>>,
    /// The leader's cached exit code, once reaped. `Some` marks the leader reaped.
    exit_code: Option<i32>,
    /// The finalized cleanup result, computed exactly once. Once set, every repeated
    /// cleanup (explicit or `Drop`) returns it verbatim without any further
    /// signal/kill/reap — success AND failure are cached, so a stale or recycled PID
    /// is never signaled or reaped twice.
    finalized: Option<Result<i32, CleanupError>>,
}

impl CleanupOutcome {
    /// Whether the leader is terminated (the group was swept, or the direct kill
    /// succeeded). Only a swept group also guarantees descendants are gone.
    fn leader_terminated(&self) -> bool {
        matches!(&self.group_signal, Some(sweep) if sweep.swept())
            || matches!(&self.direct_kill, Some(Ok(())))
    }

    /// Whether the group and its descendants were verifiably swept.
    fn group_swept(&self) -> bool {
        matches!(&self.group_signal, Some(sweep) if sweep.swept())
    }

    /// The group-sweep OS error, when the group was not swept, for a cleanup error.
    fn group_sweep_error(&self) -> ProcessOpError {
        match &self.group_signal {
            Some(GroupSweep::Failed(err)) => err.clone(),
            _ => ProcessOpError::without_os_error("process group not swept"),
        }
    }

    /// The direct-kill OS error, when the fallback kill failed, for a cleanup error.
    fn direct_kill_error(&self) -> ProcessOpError {
        match &self.direct_kill {
            Some(Err(err)) => err.clone(),
            _ => ProcessOpError::without_os_error("direct child kill not attempted"),
        }
    }
}

/// The stateful owner of a coder leader, its process group, cleanup attempts, and
/// cached exit status. It preserves the leader's PID/PGID identity until the group
/// is swept, reaps the leader exactly once, and caches every outcome so repeated
/// explicit cleanup or a later `Drop` is idempotent — without falsely recording a
/// failed reap as complete or permanently latching a failed termination.
struct ManagedChild {
    leader: Box<dyn LeaderProcess>,
    outcome: CleanupOutcome,
}

impl ManagedChild {
    fn new(leader: Box<dyn LeaderProcess>) -> Self {
        Self {
            leader,
            outcome: CleanupOutcome::default(),
        }
    }

    fn id(&self) -> u32 {
        self.leader.id()
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.leader.take_stdout()
    }

    fn poll_exit(&mut self) -> ExitObservation {
        self.leader.poll_exit()
    }

    fn exit_code(&self) -> Option<i32> {
        self.outcome.exit_code
    }

    /// Whether the leader's process group is verifiably swept, so any pump writers
    /// are proven gone and a pump join cannot block on a surviving descendant.
    fn group_swept(&self) -> bool {
        self.outcome.group_swept()
    }

    /// The retained process-group sweep failure once a sweep was attempted but could
    /// not be confirmed (a reaped leader whose `killpg` returned `EPERM`, or another
    /// non-`ESRCH` error). `None` when the group was verifiably swept or no signal was
    /// attempted. This is a non-blocking, structured diagnostic so an unconfirmed
    /// sweep stays inspectable without writing to a possibly-saturated stderr during
    /// finalization. Production reads the richer [`group_sweep_disposition`]; this
    /// remains for the focused cleanup-outcome tests.
    ///
    /// [`group_sweep_disposition`]: ManagedChild::group_sweep_disposition
    #[cfg(test)]
    fn unconfirmed_group_sweep(&self) -> Option<ProcessOpError> {
        match &self.outcome.group_signal {
            Some(GroupSweep::Failed(err)) => Some(err.clone()),
            _ => None,
        }
    }

    /// The truthful per-launch group-sweep disposition for the supervision report,
    /// distinguishing a delivered SIGKILL, an already-gone group, a sweep never
    /// attempted, an identity-lost leader (`ECHILD`), and an unconfirmed sweep — states
    /// an `Option<ProcessOpError>` alone would collapse.
    fn group_sweep_disposition(&self) -> GroupSweepDisposition {
        match &self.outcome.group_signal {
            Some(GroupSweep::Delivered) => GroupSweepDisposition::Delivered,
            Some(GroupSweep::AlreadyGone) => GroupSweepDisposition::AlreadyGone,
            Some(GroupSweep::Failed(err)) => {
                GroupSweepDisposition::Unconfirmed(ProcessOpDiagnostic::from_process_op_error(err))
            }
            // No signal recorded: either the leader's identity was lost (ECHILD, so it
            // was never signaled or reaped) or no cleanup ran on this launch at all.
            None => match &self.outcome.finalized {
                Some(Err(CleanupError::IdentityLost { .. })) => GroupSweepDisposition::IdentityLost,
                _ => GroupSweepDisposition::NotAttempted,
            },
        }
    }

    /// Sweep the leader's process group while its PID still pins the group identity,
    /// then reap the leader exactly once. Idempotent and truthful: once reaped, a
    /// repeat is a no-op; a termination that both group-signals and direct-kills
    /// fails returns without blocking on a reap that may never complete, and leaves
    /// the state unsettled so a retry can re-attempt; a failed reap likewise stays
    /// incomplete and retryable. Its diagnostics survive on the outcome.
    fn terminate_and_reap(&mut self) -> Result<i32, CleanupError> {
        // One-shot: the first call computes and caches the terminal outcome; every
        // later call (an explicit retry or Drop) returns it verbatim WITHOUT any
        // further signal/kill/reap. Caching failure too is what guarantees a stale or
        // recycled PID is never signaled or reaped twice.
        if let Some(finalized) = &self.outcome.finalized {
            return finalized.clone();
        }
        let result = self.finalize_cleanup();
        self.outcome.finalized = Some(result.clone());
        result
    }

    /// Compute the cleanup outcome exactly once. Sweeps the group while the leader
    /// still pins its PID/PGID identity, then reaps. A leader whose identity was
    /// already lost (`ECHILD`) is NEVER signaled or reaped — its PID may be recycled.
    fn finalize_cleanup(&mut self) -> Result<i32, CleanupError> {
        let id = self.leader.id();
        // Observe the leader's exit without reaping so the group is swept while the
        // leader still pins PID/PGID identity. Pump EOF or a leader exit never means
        // descendants are already gone. The observation is not used to infer the
        // sweep — only the structured signal result decides that.
        let observed = self.leader.poll_exit();
        if observed == ExitObservation::IdentityLost {
            // The leader was reaped out from under us; its PID/PGID may already be
            // recycled. Signaling or reaping it could hit an unrelated process, so do
            // NEITHER. Identity loss does NOT prove the process group or its
            // descendants are gone, so the group stays unswept (`group_signal`
            // remains None → `group_swept()` is false) and Drop will not join a pump
            // whose descendant may still hold stdout open.
            return Err(CleanupError::IdentityLost { id });
        }
        let sweep = self.leader.signal_group(observed);
        let swept = sweep.swept();
        self.outcome.group_signal = Some(sweep);
        if !swept {
            // The verified group signal failed; fall back to killing the direct
            // leader while it is still owned. This terminates the leader but does NOT
            // sweep the group or its descendants.
            self.outcome.direct_kill = Some(self.leader.kill_leader());
        }
        if !self.outcome.leader_terminated() {
            // Both the group signal and the direct kill failed; surface a cleanup
            // failure retaining both OS errors, without blocking on a reap.
            return Err(CleanupError::NotTerminated {
                id,
                signal: self.outcome.group_sweep_error(),
                kill: self.outcome.direct_kill_error(),
            });
        }
        // The leader is terminated. Reap it exactly once, retaining the reap's OS
        // error on failure.
        let code = match self.leader.reap() {
            Ok(code) => code,
            Err(source) => return Err(CleanupError::NotReaped { id, source }),
        };
        self.outcome.exit_code = Some(code);
        // The leader is terminated and reaped: a successful cleanup for the run.
        // Whether the process group was *verifiably* swept is a separate diagnostic
        // that `group_swept()` reports from the structured signal result. That gate
        // governs only whether Drop may join the pump — not the run's outcome. A
        // reaped leader whose group signal could not confirm the sweep (a normal path
        // once the leader has exited: the group is already gone and `killpg` returns
        // `EPERM`/`ESRCH`) is not a run fault, so it must not abort the task. Drop
        // stays conservative and detaches rather than joins the pump when the sweep
        // was not confirmed.
        // When the sweep was not confirmed, the structured `GroupSweep::Failed`
        // (with its OS error) stays retained on the outcome and is exposed by
        // `unconfirmed_group_sweep()` — a non-blocking, inspectable diagnostic. It is
        // deliberately NOT written to stderr here: this runs during coder
        // finalization, where a saturated fd 2 could block the write and reintroduce
        // the very deadlock class this pump design closes. The group is still never
        // recorded as swept (the failure stays distinct from an `ESRCH` `AlreadyGone`).
        Ok(code)
    }

    /// Block until the leader exits (without reaping), then sweep the group and reap.
    /// Used when the leader is expected to finish on its own — the no-transcript
    /// path and the EOF-first success path — so a healthy leader's natural exit code
    /// is preserved rather than the leader being killed merely because stdout closed.
    fn await_exit_then_cleanup(&mut self) -> Result<i32, CleanupError> {
        if self.outcome.exit_code.is_none() {
            let _ = self.leader.wait_exit();
        }
        self.terminate_and_reap()
    }
}

/// Owns a [`ManagedChild`] and (once spawned) its transcript pump for the duration
/// of supervision. Its `Drop` is the single structured-cleanup point: it sweeps and
/// reaps the coder through the managed child and settles the pump thread on every
/// exit path, so an error propagated by `?` — or a panic while wiring up the pump —
/// cannot leak a live coder, a surviving descendant, or a stuck pump thread.
struct CoderSupervisor {
    managed: ManagedChild,
    /// `None` until a pump is attached (the no-transcript branch never attaches
    /// one, and the transcript branch attaches it only after a successful spawn).
    pump: Option<crate::transcript_pump::PumpHandle>,
    execution: Option<crate::execution::ExecutionHeartbeat>,
    provider_liveness: Option<ProviderLivenessIntervention>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupervisionDeadline {
    ClaudeNoProgress(Duration),
    CodexResponse(Duration),
}

impl CoderSupervisor {
    fn new(child: Child, child_id: u32) -> Self {
        Self {
            managed: ManagedChild::new(Box::new(SystemLeader::new(child, child_id))),
            pump: None,
            execution: None,
            provider_liveness: None,
        }
    }

    #[cfg(test)]
    fn with_leader(leader: Box<dyn LeaderProcess>) -> Self {
        Self {
            managed: ManagedChild::new(leader),
            pump: None,
            execution: None,
            provider_liveness: None,
        }
    }

    fn track_execution(&mut self, transcript: &Path) -> Result<()> {
        self.execution = Some(crate::execution::ExecutionHeartbeat::start(
            transcript,
            self.managed.id(),
        )?);
        Ok(())
    }

    fn settle_execution(&mut self, terminal: Result<i32>) -> Result<i32> {
        let settlement = self
            .execution
            .as_mut()
            .map(crate::execution::ExecutionHeartbeat::settle)
            .transpose();
        match (terminal, settlement) {
            (Ok(code), Ok(_)) => Ok(code),
            (Err(error), Ok(_)) => Err(error),
            (Ok(_), Err(error)) => Err(error.context("settling local execution identity")),
            (Err(error), Err(settlement)) => {
                Err(error.context(settlement.context("settling local execution identity")))
            }
        }
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.managed.take_stdout()
    }

    /// This launch's supervision outcome, read from the managed child after its outcome
    /// settled: its reaped exit code and its truthful group-sweep disposition. The retry
    /// loop appends each launch so an earlier phase's diagnostic is never dropped.
    fn launch_supervision(&self) -> CoderLaunchSupervision {
        CoderLaunchSupervision {
            exit_code: self.managed.exit_code(),
            group_sweep: self.managed.group_sweep_disposition(),
            provider_liveness: self.provider_liveness.clone(),
        }
    }

    fn attach_pump(&mut self, pump: crate::transcript_pump::PumpHandle) {
        self.pump = Some(pump);
    }

    fn pump_mut(&mut self) -> &mut crate::transcript_pump::PumpHandle {
        self.pump
            .as_mut()
            .expect("supervise runs only after a pump is attached")
    }

    /// Poll the pump and leader together until one reaches a terminal outcome. A
    /// first fault or a pump failure while the coder is alive sweeps and reaps the
    /// coder at once; an EOF-first success waits for the healthy leader's own exit
    /// (EOF alone is never leader completion); a leader exit sweeps any surviving
    /// descendants before reaping. Every cleanup failure is composed with the pump
    /// outcome rather than discarded, and an unobservable leader is terminal rather
    /// than an infinite poll loop.
    fn supervise(&mut self, deadline: Option<SupervisionDeadline>) -> Result<i32> {
        let started = Instant::now();
        let mut deadline = deadline;
        loop {
            if let Some(execution) = self.execution.as_mut()
                && let Err(error) = execution.heartbeat()
            {
                let cleanup = self.managed.terminate_and_reap();
                let base = error.context("persisting local execution heartbeat");
                return Err(match cleanup {
                    Ok(_) => base,
                    Err(cleanup) => base.context(cleanup),
                });
            }
            // First-fault fast path: the pump published its immutable first fault
            // (capture, preview, phase-preservation, or status persistence) before
            // attempting terminal settlement. Sweep and reap the coder NOW — only
            // then wait for the pump's terminal outcome, which a blocked or slow
            // status store may still be delaying. This stops a delayed status write
            // from extending invisible coder work.
            if self
                .pump
                .as_ref()
                .expect("supervise runs only after a pump is attached")
                .first_fault_observed()
            {
                let cleanup = self.managed.terminate_and_reap();
                let outcome = self.pump_mut().wait_terminal();
                return compose_terminal(outcome, cleanup);
            }
            if matches!(deadline, Some(SupervisionDeadline::ClaudeNoProgress(_)))
                && self
                    .pump
                    .as_ref()
                    .expect("supervise runs only after a pump is attached")
                    .claude_progress_observed()
            {
                // Any complete malformed, unknown, model, or tool record makes
                // automatic relaunch unsafe for the rest of this launch.
                deadline = None;
            }
            if let Some(SupervisionDeadline::ClaudeNoProgress(duration)) = deadline
                && started.elapsed() >= duration
            {
                if !self
                    .pump
                    .as_ref()
                    .expect("supervise runs only after a pump is attached")
                    .claude_no_progress_retry_is_safe()
                {
                    // A partial record at the deadline may hide model or tool
                    // activity. Fail closed and let this launch finish naturally.
                    deadline = None;
                    continue;
                }
                let cleanup = self.managed.terminate_and_reap();
                let pump = self.pump_mut().wait_terminal();
                return match pump {
                    Err(pump_error) => Err(compose_pump_error(pump_error, cleanup)),
                    Ok(_) => match cleanup {
                        Ok(_) if self.managed.group_swept() => {
                            Err(anyhow::Error::new(ClaudeNoProgressTimeoutError {
                                deadline: duration,
                            }))
                        }
                        Ok(_) => Err(anyhow::Error::new(
                            ClaudeNoProgressCleanupUnconfirmedError::new(format!(
                                "{:?}",
                                self.managed.group_sweep_disposition()
                            )),
                        )),
                        Err(cleanup) => Err(anyhow::Error::new(
                            ClaudeNoProgressCleanupUnconfirmedError::new(cleanup.to_string()),
                        )),
                    },
                };
            }
            if let Some(SupervisionDeadline::CodexResponse(timeout)) = deadline
                && let Some(diagnostic) = self
                    .pump
                    .as_ref()
                    .expect("supervise runs only after a pump is attached")
                    .codex_response_idle(timeout)
            {
                let idle_since = diagnostic.response_idle_since_ms.unwrap_or_default();
                let intervention = ProviderLivenessIntervention {
                    provider: "codex".to_string(),
                    timeout_ms: timeout.as_millis() as u64,
                    idle_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as u64)
                        .unwrap_or_default()
                        .saturating_sub(idle_since),
                    session_id: diagnostic.session_id.unwrap_or_default(),
                    phase: diagnostic.phase.unwrap_or_else(|| "unknown".to_string()),
                    last_event: diagnostic
                        .last_event
                        .unwrap_or_else(|| "unknown".to_string()),
                    last_progress_at_ms: diagnostic.last_progress_at_ms.unwrap_or_default(),
                };
                self.provider_liveness = Some(intervention.clone());
                let cleanup = self.managed.terminate_and_reap();
                let pump = self.pump_mut().wait_terminal();
                return match pump {
                    Err(pump_error) => Err(compose_pump_error(pump_error, cleanup)),
                    Ok(_) => match cleanup {
                        Ok(_) if self.managed.group_swept() => {
                            Err(anyhow::Error::new(CodexResponseTimeoutError {
                                intervention,
                            }))
                        }
                        Ok(_) => Err(anyhow::Error::new(
                            CodexResponseCleanupUnconfirmedError::new(format!(
                                "{:?}",
                                self.managed.group_sweep_disposition()
                            )),
                        )),
                        Err(cleanup) => Err(anyhow::Error::new(
                            CodexResponseCleanupUnconfirmedError::new(cleanup.to_string()),
                        )),
                    },
                };
            }
            if let Some(terminal) = self.pump_mut().try_terminal() {
                return match terminal {
                    Ok(_summary) => {
                        // The pump drained to EOF. EOF is NOT leader completion: wait
                        // for the healthy leader's own exit — preserving its natural
                        // exit code — then sweep the group and reap it exactly once.
                        self.managed
                            .await_exit_then_cleanup()
                            .map_err(anyhow::Error::new)
                    }
                    Err(pump_err) => {
                        // Sweep and reap the still-live coder now; compose any cleanup
                        // failure with the primary pump error rather than masking it.
                        let cleanup = self.managed.terminate_and_reap();
                        Err(compose_pump_error(pump_err, cleanup))
                    }
                };
            }
            match self.managed.poll_exit() {
                // A leader that exited, or whose identity was already lost (ECHILD),
                // is done producing output: sweep any surviving descendants in the
                // group BEFORE reaping, while the leader's PID still pins the group
                // identity — a backgrounded descendant that inherited stdout would
                // otherwise hold the pipe's write end open and the pump would wait for
                // EOF forever. Then let the pump drain to EOF.
                ExitObservation::Exited | ExitObservation::IdentityLost => {
                    let cleanup = self.managed.terminate_and_reap();
                    let outcome = self.pump_mut().wait_terminal();
                    return compose_terminal(outcome, cleanup);
                }
                ExitObservation::Unknown => {
                    // The leader's exit state cannot be observed; do not spin forever.
                    // Sweep and reap, and surface a terminal error composing any
                    // cleanup failure as typed context rather than a flattened string.
                    let cleanup = self.managed.terminate_and_reap();
                    let base = anyhow::anyhow!(
                        "coder process {} exit state could not be observed",
                        self.managed.id()
                    );
                    return Err(match cleanup {
                        Ok(_) => base,
                        Err(c) => base.context(c),
                    });
                }
                ExitObservation::Running => {}
            }
            std::thread::sleep(SUPERVISOR_POLL_INTERVAL);
        }
    }

    /// Wait a coder launched without a transcript pump. Blocking for the leader's
    /// exit, sweeping any descendants that inherited stdio, and reaping all route
    /// through the managed child, so a reap error still runs cleanup rather than
    /// leaking the group.
    fn wait_no_pump(&mut self) -> Result<i32> {
        self.managed
            .await_exit_then_cleanup()
            .map_err(anyhow::Error::new)
    }

    /// Finalize a stdout/pump SETUP failure explicitly: sweep and reap the coder
    /// through the managed child NOW and compose the typed setup error with any
    /// structured cleanup failure. Setup failures thus never rely on `Drop` to clean
    /// up (which cannot surface a cleanup failure) and never discard the cleanup
    /// outcome. `Drop` remains a safe idempotent no-op afterward.
    fn finalize_setup_error(&mut self, setup: anyhow::Error) -> anyhow::Error {
        match self.managed.terminate_and_reap() {
            Ok(_) => setup,
            Err(cleanup) => setup.context(cleanup),
        }
    }
}

/// Terminate a separately spawned Claude process through the same identity-safe
/// process-group owner used by autonomous coder launches.  This is deliberately
/// crate-private: bounded host-side credential and readiness probes need the
/// cleanup boundary without a transcript pump.
pub(crate) fn terminate_owned_process_tree(child: Child) -> Result<GroupSweepDisposition, String> {
    let child_id = child.id();
    let mut managed = ManagedChild::new(Box::new(SystemLeader::new(child, child_id)));
    managed
        .terminate_and_reap()
        .map(|_| managed.group_sweep_disposition())
        .map_err(|error| error.to_string())
}

/// Wait for a separately spawned host command until its deadline, then sweep
/// every descendant before returning. The leader is polled without reaping so
/// its PID continues to pin process-group identity through cleanup.
pub(crate) fn wait_owned_process_tree(
    child: Child,
    deadline: Duration,
) -> Result<(i32, bool, GroupSweepDisposition), String> {
    let child_id = child.id();
    let mut managed = ManagedChild::new(Box::new(SystemLeader::new(child, child_id)));
    let started = Instant::now();
    loop {
        let timed_out = started.elapsed() >= deadline;
        match managed.poll_exit() {
            ExitObservation::Exited => {
                let code = managed
                    .terminate_and_reap()
                    .map_err(|error| error.to_string())?;
                return Ok((code, false, managed.group_sweep_disposition()));
            }
            ExitObservation::Running if timed_out => {
                let code = managed
                    .terminate_and_reap()
                    .map_err(|error| error.to_string())?;
                return Ok((code, true, managed.group_sweep_disposition()));
            }
            ExitObservation::Running => std::thread::sleep(Duration::from_millis(20)),
            ExitObservation::IdentityLost => {
                return Err(format!(
                    "host command process {child_id} identity was lost before cleanup"
                ));
            }
            ExitObservation::Unknown => {
                let cleanup = managed.terminate_and_reap();
                return Err(match cleanup {
                    Ok(_) => format!("host command process {child_id} exit state is unknown"),
                    Err(error) => format!(
                        "host command process {child_id} exit state is unknown; cleanup failed: {error}"
                    ),
                });
            }
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn bounded_host_command_preserves_exit_and_sweeps_descendants() {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "exit 7"]).process_group(0);
    let (code, timed_out, disposition) =
        wait_owned_process_tree(command.spawn().unwrap(), Duration::from_secs(2)).unwrap();
    assert_eq!(code, 7);
    assert!(!timed_out);
    assert!(disposition.is_verified_swept());
}

#[cfg(all(test, unix))]
#[test]
fn bounded_host_command_timeout_confirms_process_cleanup() {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "sleep 30"]).process_group(0);
    let (_code, timed_out, disposition) =
        wait_owned_process_tree(command.spawn().unwrap(), Duration::from_millis(30)).unwrap();
    assert!(timed_out);
    assert!(disposition.is_verified_swept());
}

/// Compose a pump terminal outcome with a cleanup outcome. A pump failure is the
/// primary cause; a cleanup failure that follows it is attached as context. When
/// the pump succeeded, a cleanup failure is itself the terminal error — a coder that
/// could not be terminated or reaped is never reported as clean success.
fn compose_terminal(
    pump: Result<crate::transcript_pump::PumpSummary, crate::transcript_pump::TranscriptPumpError>,
    cleanup: Result<i32, CleanupError>,
) -> Result<i32> {
    match pump {
        Ok(_summary) => cleanup.map_err(anyhow::Error::new),
        Err(pump_err) => Err(compose_pump_error(pump_err, cleanup)),
    }
}

/// Return the pump error as the primary cause, attaching a cleanup failure as
/// context so cleanup never masks the primary pump error.
fn compose_pump_error(
    pump_err: crate::transcript_pump::TranscriptPumpError,
    cleanup: Result<i32, CleanupError>,
) -> anyhow::Error {
    let err = anyhow::Error::new(pump_err);
    match cleanup {
        Ok(_) => err,
        // Attach the typed CleanupError as context (not a flattened string) so both
        // the primary pump fault and the structured cleanup failure stay downcastable.
        Err(c) => err.context(c),
    }
}

impl Drop for CoderSupervisor {
    fn drop(&mut self) {
        // Best-effort last-resort cleanup after a `?` early return or a panic; a
        // happy path already reaped, so this is then a no-op. There is no channel to
        // propagate a Drop-time failure, but supervise composes and surfaces cleanup
        // failures on every non-Drop path.
        let _ = self.managed.terminate_and_reap();
        // Join the pump ONLY when cleanup proved the group swept — writers are then
        // gone and the pump reaches EOF promptly. If the group could not be
        // verifiably swept, a surviving descendant may still hold the pipe's write
        // end open, so joining would block Drop forever; detach the pump thread
        // instead. The canonical transcript already holds every byte it persisted.
        if self.managed.group_swept() {
            if let Some(pump) = self.pump.as_mut() {
                pump.join();
            }
        }
        if let Some(execution) = self.execution.as_mut() {
            let _ = execution.settle();
        }
    }
}

// ---------------------------------------------------------------------------
// Rate-limit parsing, jitter, and state tracking
// ---------------------------------------------------------------------------

const DEFAULT_RATE_LIMIT_RETRY_AFTER_SECS: u64 = 1800;
pub(crate) const RATE_LIMIT_MAX_RETRIES: u32 = 2;
const DEFAULT_JITTER_MAX_SECS: u64 = 30;

/// A provider exhausted the coder-owned rate-limit retry budget. Task orchestration
/// must not retry this logical run again and multiply the same launch budget.
#[derive(Debug)]
pub(crate) struct RateLimitExhaustedError {
    exit_code: i32,
}

impl RateLimitExhaustedError {
    pub(crate) fn new(exit_code: i32) -> Self {
        Self { exit_code }
    }

    #[cfg(test)]
    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

impl std::fmt::Display for RateLimitExhaustedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "provider rate-limit retry budget exhausted with exit code {}",
            self.exit_code
        )
    }
}

impl std::error::Error for RateLimitExhaustedError {}

/// One autonomous Claude launch exceeded its deadline while the canonical
/// transcript still proved that no model or tool activity had occurred.
#[derive(Debug)]
pub(crate) struct ClaudeNoProgressTimeoutError {
    deadline: Duration,
}

impl std::fmt::Display for ClaudeNoProgressTimeoutError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Claude produced no model progress within {} seconds",
            self.deadline.as_secs()
        )
    }
}

impl std::error::Error for ClaudeNoProgressTimeoutError {}

/// A safe no-progress launch's leader exited, but Fluent could not prove that
/// every descendant in its process group stopped. Relaunching would be unsafe.
#[derive(Debug)]
pub(crate) struct ClaudeNoProgressCleanupUnconfirmedError {
    disposition: String,
}

impl ClaudeNoProgressCleanupUnconfirmedError {
    pub(crate) fn new(disposition: impl Into<String>) -> Self {
        Self {
            disposition: disposition.into(),
        }
    }
}

impl std::fmt::Display for ClaudeNoProgressCleanupUnconfirmedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Claude no-progress recovery stopped because process-group cleanup was not confirmed ({})",
            self.disposition
        )
    }
}

impl std::error::Error for ClaudeNoProgressCleanupUnconfirmedError {}

/// Claude exhausted its bounded safe no-progress relaunches. Task orchestration
/// pauses the same Task as provider-unavailable instead of multiplying retries.
#[derive(Debug)]
pub(crate) struct ClaudeNoProgressExhaustedError {
    launches: u32,
}

impl ClaudeNoProgressExhaustedError {
    pub(crate) fn new(launches: u32) -> Self {
        Self { launches }
    }
}

impl std::fmt::Display for ClaudeNoProgressExhaustedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Claude remained unavailable before model progress across {} bounded launches",
            self.launches
        )
    }
}

impl std::error::Error for ClaudeNoProgressExhaustedError {}

/// Codex stopped emitting records while its stream proved that it was waiting
/// for the model rather than running a tool.
#[derive(Debug)]
pub(crate) struct CodexResponseTimeoutError {
    intervention: ProviderLivenessIntervention,
}

impl CodexResponseTimeoutError {
    fn session_id(&self) -> &str {
        &self.intervention.session_id
    }
}

impl std::fmt::Display for CodexResponseTimeoutError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Codex produced no model response for {} seconds after {}",
            self.intervention.timeout_ms / 1000,
            self.intervention.last_event
        )
    }
}

impl std::error::Error for CodexResponseTimeoutError {}

#[derive(Debug)]
pub(crate) struct CodexResponseCleanupUnconfirmedError {
    disposition: String,
}

impl CodexResponseCleanupUnconfirmedError {
    fn new(disposition: impl Into<String>) -> Self {
        Self {
            disposition: disposition.into(),
        }
    }
}

impl std::fmt::Display for CodexResponseCleanupUnconfirmedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Codex response-liveness recovery stopped because process-group cleanup was not confirmed ({})",
            self.disposition
        )
    }
}

impl std::error::Error for CodexResponseCleanupUnconfirmedError {}

#[derive(Debug)]
pub(crate) struct CodexResponseLivenessExhaustedError {
    continuations: u32,
}

impl std::fmt::Display for CodexResponseLivenessExhaustedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Codex response liveness failed after {} automatic same-session continuations",
            self.continuations
        )
    }
}

impl std::error::Error for CodexResponseLivenessExhaustedError {}

fn ensure_not_expired_with_refresh() -> Result<(), crate::claude_auth::AuthError> {
    if crate::credential::hermetic_provider_test_mode() {
        return Ok(());
    }
    if crate::claude_auth::ensure_not_expired().is_err() {
        eprintln!("  Token expired — refreshing credentials before launch.");
        crate::credential::refresh_credentials().map_err(|error| {
            crate::claude_auth::AuthError::RefreshFailed {
                failure: error.probe_failure(),
            }
        })?;
        if let Err(err) = crate::claude_auth::ensure_not_expired() {
            return Err(err);
        }
        eprintln!("  Credential refresh resolved the expiry — proceeding.");
    }
    Ok(())
}

/// Parsed rate-limit info from a coder transcript.
#[derive(Debug, Clone)]
pub struct RateLimitInfo {
    pub retry_at: SystemTime,
    pub reason: String,
}

/// Track whether the retry loop is in a rate-limited state, so
/// notifications fire on state transitions rather than on every retry.
#[derive(Debug, Clone)]
enum RateLimitState {
    Normal,
    RateLimited,
}

fn rate_limit_retry_after() -> Duration {
    let secs = std::env::var("FLUENT_RATE_LIMIT_RETRY_AFTER_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_RATE_LIMIT_RETRY_AFTER_SECS);
    Duration::from_secs(secs)
}

fn jitter_max_secs() -> u64 {
    std::env::var("FLUENT_RATE_LIMIT_JITTER_MAX_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_JITTER_MAX_SECS)
}

/// Per-process randomized jitter to stagger concurrent Fluent runs.
pub fn rate_limit_jitter() -> Duration {
    rate_limit_jitter_with_max(jitter_max_secs())
}

fn rate_limit_jitter_with_max(max: u64) -> Duration {
    if max == 0 {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    let jitter_secs = (nanos ^ (std::process::id() as u64)) % (max + 1);
    Duration::from_secs(jitter_secs)
}

/// Parse structured rate-limit info from a transcript JSONL file.
///
/// Walks all lines and returns the last (most recent) rate-limit event
/// that contains parseable timing information. Returns `None` when no
/// such event is found.
///
/// Handles two provider event shapes:
/// - Claude Code: `{"type":"rate_limit_event","retry_after":N,...}` or
///   `{"type":"rate_limit_event","reset_at":"ISO-8601",...}`
/// - Codex: `{"type":"error","code":"rate_limit","retry_after":N,...}`
pub fn parse_rate_limit_from_transcript(transcript_path: &Path) -> Option<RateLimitInfo> {
    let file = File::open(transcript_path).ok()?;
    let reader = BufReader::new(file);
    let mut last: Option<RateLimitInfo> = None;

    for line in reader.lines().map_while(Result::ok) {
        let val: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let event_type = val["type"].as_str().unwrap_or("");

        let info = match event_type {
            "rate_limit_event" => parse_claude_rate_limit_event(&val),
            "error" => parse_codex_error_event(&val),
            _ => None,
        };

        if info.is_some() {
            last = info;
        }
    }

    last
}

/// Parse a Claude Code `rate_limit_event` into `RateLimitInfo`.
///
/// Accepted fields (checked in order):
/// - `retry_after`: seconds until retry (integer)
/// - `retry_after_ms`: milliseconds until retry (integer)
/// - `reset_at`: ISO-8601 timestamp when the limit resets
fn parse_claude_rate_limit_event(val: &serde_json::Value) -> Option<RateLimitInfo> {
    let reason = val["message"]
        .as_str()
        .unwrap_or("Rate limited")
        .to_string();

    let retry_at = if let Some(secs) = val["retry_after"].as_u64() {
        SystemTime::now() + Duration::from_secs(secs)
    } else if let Some(ms) = val["retry_after_ms"].as_u64() {
        SystemTime::now() + Duration::from_millis(ms)
    } else if let Some(reset_str) = val["reset_at"].as_str() {
        parse_iso8601_to_system_time(reset_str)?
    } else {
        return None;
    };

    Some(RateLimitInfo { retry_at, reason })
}

/// Parse a Codex `error` event with `code: "rate_limit"` into `RateLimitInfo`.
fn parse_codex_error_event(val: &serde_json::Value) -> Option<RateLimitInfo> {
    if val["code"].as_str() != Some("rate_limit") {
        return None;
    }

    let reason = val["message"]
        .as_str()
        .unwrap_or("Rate limited")
        .to_string();

    let retry_at = if let Some(secs) = val["retry_after"].as_u64() {
        SystemTime::now() + Duration::from_secs(secs)
    } else if let Some(reset_str) = val["reset_at"].as_str() {
        parse_iso8601_to_system_time(reset_str)?
    } else {
        return None;
    };

    Some(RateLimitInfo { retry_at, reason })
}

/// Parse an ISO-8601 UTC timestamp into `SystemTime`.
fn parse_iso8601_to_system_time(s: &str) -> Option<SystemTime> {
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    let epoch_secs = dt.timestamp();
    if epoch_secs < 0 {
        return None;
    }
    let nanos = dt.timestamp_subsec_nanos();
    Some(
        SystemTime::UNIX_EPOCH
            + Duration::from_secs(epoch_secs as u64)
            + Duration::from_nanos(nanos as u64),
    )
}

/// Format a `SystemTime` as a human-readable local time string.
fn format_retry_time(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%H:%M:%S").to_string()
}

/// Advance the rate-limit state machine. Fires notifications on
/// Normal→RateLimited only; RateLimited→RateLimited updates the
/// retry_at without re-notifying.
fn transition_rate_limit_state(
    current: &RateLimitState,
    reason: &str,
    retry_at: SystemTime,
    notify: &dyn Fn(&str, &str),
) -> RateLimitState {
    match current {
        RateLimitState::Normal => {
            let retry_time = format_retry_time(retry_at);
            notify(
                "Fluent",
                &format!("Fluent paused: {reason}. Will retry at {retry_time}."),
            );
            RateLimitState::RateLimited
        }
        RateLimitState::RateLimited => RateLimitState::RateLimited,
    }
}

/// Scan a transcript for a Claude session-limit marker. Returns true if the
/// session was rate-limited (i.e. the non-zero exit is a transient capacity
/// failure, not a real Task failure).
pub fn transcript_indicates_rate_limit(transcript_path: &Path) -> bool {
    let Ok(file) = File::open(transcript_path) else {
        return false;
    };
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        let l = line.to_lowercase();
        if l.contains("session limit") || l.contains("rate limit") || l.contains("rate-limit") {
            return true;
        }
    }
    false
}

fn real_credential_refresh() -> Result<(), crate::claude_auth::AuthError> {
    crate::credential::refresh_credentials().map_err(|error| {
        crate::claude_auth::AuthError::RefreshFailed {
            failure: error.probe_failure(),
        }
    })
}

/// Preserve the transcript of a just-finished attempt as an immutable sibling
/// before the next attempt truncates the live path. Each retried phase (a 401
/// refresh or a rate-limit wait) leaves its own durable `.<n>.jsonl` artifact,
/// so a session-ending 401 is not overwritten by the attempt that recovers it.
///
/// The sibling is opened create-new so an existing per-phase artifact is never
/// overwritten, and every failure propagates: a lost transcript record must not
/// pass silently, since it is the only durable evidence of the recovered phase.
/// Preserve the live transcript as an immutable per-phase sibling before a 401
/// or rate-limit retry replaces it. A failure here is a transcript-pump
/// infrastructure failure — the coder may already have produced side effects, so
/// it must never be mistaken for an ordinary retryable coder error and relaunch
/// a coder; a supported resume retries after the operator fixes the transport.
fn preserve_transcript_phase(
    transcript_file: Option<&Path>,
    phase: &mut u32,
) -> std::result::Result<(), crate::transcript_pump::TranscriptPumpError> {
    use crate::transcript_pump::TranscriptPumpError;
    let Some(path) = transcript_file else {
        return Ok(());
    };
    let preserved = phase_transcript_path(path, *phase);
    let contents = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(TranscriptPumpError::new(format!(
                "read live transcript at {} before phase preservation: {err}",
                path.display()
            )));
        }
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&preserved)
        .map_err(|err| {
            TranscriptPumpError::new(format!(
                "preserve transcript phase to {}: {err}",
                preserved.display()
            ))
        })?;
    file.write_all(&contents).map_err(|err| {
        TranscriptPumpError::new(format!(
            "write preserved transcript phase to {}: {err}",
            preserved.display()
        ))
    })?;
    *phase += 1;
    Ok(())
}

/// Freeze every launch diagnostic before a missing-session fallback replaces
/// the canonical files. Existing phases remain immutable across Task retries.
pub(crate) fn preserve_missing_claude_launch(
    transcript: &Path,
    report: &CoderSupervisionReport,
) -> Result<()> {
    let mut phase = next_transcript_phase(Some(transcript));
    let number = phase;
    prepare_transcript_retry_phase(Some(transcript), &mut phase)?;
    for source in [
        provider_stderr_path(transcript),
        crate::transcript_pump::status_path_for(transcript),
    ] {
        let bytes = std::fs::read(&source)?;
        let target = phase_transcript_path(&source, number);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    let path = transcript
        .parent()
        .context("Claude transcript has no artifact directory")?
        .join(format!("coder-supervision.{number}.json"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(&serde_json::to_vec_pretty(report)?)?;
    file.sync_all()?;
    Ok(())
}

/// Preserve the last invocation before an outer Task retry replaces its files.
/// Failed setup may leave only some files; retain each one that exists.
pub(crate) fn preserve_claude_invocation(transcript: &Path) -> Result<()> {
    let status = crate::transcript_pump::status_path_for(transcript);
    let sources = [
        status.clone(),
        transcript.to_path_buf(),
        provider_stderr_path(transcript),
        transcript.with_file_name("coder-supervision.json"),
        transcript.with_file_name("native-claude-stderr.log"),
        transcript.with_file_name("native-claude-exit.json"),
        transcript.with_file_name("native-claude-settlement.json"),
        transcript.with_file_name("native-claude-startup-diagnostic.json"),
        transcript.with_file_name("native-claude-runtime-diagnostic.json"),
        transcript.with_file_name("execution.json"),
        transcript.with_file_name("execution-receipt"),
    ];
    // A failed preservation may have saved only some files. Continue past
    // every occupied phase on repair so partial evidence remains immutable.
    let phase = sources
        .iter()
        .map(|source| next_transcript_phase(Some(source)))
        .max()
        .unwrap_or(0);
    let mut status_preserved = false;
    let result: Result<()> = (|| {
        for source in sources {
            let bytes = match std::fs::read(&source) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("read Claude invocation evidence at {}", source.display())
                    });
                }
            };
            if let Some(bytes) = bytes {
                let target = phase_transcript_path(&source, phase);
                (|| -> std::io::Result<()> {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)?;
                    file.write_all(&bytes)?;
                    file.sync_all()
                })()
                .with_context(|| {
                    format!(
                        "preserve Claude invocation evidence at {}",
                        target.display()
                    )
                })?;
            }
            if source == status {
                status_preserved = true;
            }
        }
        Ok(())
    })();
    result.map_err(|error| {
        let error = crate::transcript_pump::TranscriptPumpError::new(format!("{error:#}"));
        // Never replace a prior diagnostic until its bytes have been retained.
        // If that fails, the typed error still reaches the Task's durable pause.
        if status_preserved {
            crate::transcript_pump::record_prelaunch_failure(transcript, error).into()
        } else {
            error.into()
        }
    })
}

/// The immutable per-phase transcript path derived from a live transcript path:
/// `run.jsonl` becomes `run.<phase>.jsonl`.
/// The next safe per-phase transcript number for a Task, derived from existing
/// `<stem>.N.<ext>` siblings on disk. Returns one past the highest existing
/// phase, or `0` when none exist, so a resumed Task continues numbering rather
/// than restarting a process-local counter and colliding with preserved
/// evidence.
fn next_transcript_phase(transcript_file: Option<&Path>) -> u32 {
    let Some(path) = transcript_file else {
        return 0;
    };
    let Some(dir) = path.parent() else {
        return 0;
    };
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path.extension().map(|e| e.to_string_lossy().to_string());
    let prefix = format!("{stem}.");

    let mut max_phase: Option<u32> = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            // Only regular files are preserved phase evidence; ignore anything
            // else so a stray directory cannot inflate the counter.
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(rest) = name.strip_prefix(&prefix) else {
                continue;
            };
            let number = match &ext {
                Some(ext) => rest.strip_suffix(&format!(".{ext}")),
                None => Some(rest),
            };
            if let Some(number) = number
                && let Ok(parsed) = number.parse::<u32>()
            {
                max_phase = Some(max_phase.map_or(parsed, |m| m.max(parsed)));
            }
        }
    }
    max_phase.map_or(0, |m| m + 1)
}

fn phase_transcript_path(path: &Path, phase: u32) -> PathBuf {
    let mut name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    name.push_str(&format!(".{phase}"));
    if let Some(ext) = path.extension() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    path.with_file_name(name)
}

/// Run a Coder command with rate-limit-aware retry. After a non-zero exit
/// whose transcript contains a rate-limit marker, parse the retry-after
/// timing from the transcript, apply per-run jitter, and sleep before
/// retrying. Falls back to the configured fixed wait when no structured
/// timing is available. Fires notifications on rate-limit state transitions.
#[cfg(test)]
fn run_with_transcript_retrying<F>(
    build_cmd: F,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
    notify_fn: &dyn Fn(&str, &str),
    refresh_fn: &dyn Fn() -> Result<(), crate::claude_auth::AuthError>,
) -> Result<i32>
where
    F: Fn() -> Command,
{
    run_with_transcript_retrying_reported(
        build_cmd,
        transcript_file,
        config,
        notify_fn,
        refresh_fn,
        false,
        None,
    )
    .into_result()
}

/// The reported retry loop: identical retry behavior, but it returns the terminal
/// outcome AND the final attempt's supervision report, so an unconfirmed group sweep
/// survives auth/rate-limit retries and reaches the role artifact boundary.
fn run_with_transcript_retrying_reported<F>(
    build_cmd: F,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
    notify_fn: &dyn Fn(&str, &str),
    refresh_fn: &dyn Fn() -> Result<(), crate::claude_auth::AuthError>,
    claude_no_progress_recovery: bool,
    launch_deadline: Option<SupervisionDeadline>,
) -> CoderRunCompletion
where
    F: Fn() -> Command,
{
    run_with_transcript_retrying_reported_using(
        build_cmd,
        transcript_file,
        config,
        notify_fn,
        refresh_fn,
        claude_no_progress_recovery,
        launch_deadline,
        &|cmd, transcript, cfg, deadline| {
            run_with_transcript_reported(cmd, transcript, cfg, deadline)
        },
    )
}

/// The retry loop returning a `Result<i32>`, parameterized by a per-attempt run
/// function. Retained for tests that observe the exact config threaded into each
/// auth/rate-limit retry phase without spawning a real pump.
#[cfg(test)]
fn run_with_transcript_retrying_using<F>(
    build_cmd: F,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
    notify_fn: &dyn Fn(&str, &str),
    refresh_fn: &dyn Fn() -> Result<(), crate::claude_auth::AuthError>,
    run_fn: &dyn Fn(
        Command,
        Option<&Path>,
        &crate::transcript_pump::TranscriptPumpConfig,
    ) -> Result<i32>,
) -> Result<i32>
where
    F: Fn() -> Command,
{
    run_with_transcript_retrying_reported_using(
        build_cmd,
        transcript_file,
        config,
        notify_fn,
        refresh_fn,
        false,
        None,
        &|cmd, transcript, cfg, _deadline| {
            CoderRunCompletion::terminal_only(run_fn(cmd, transcript, cfg))
        },
    )
    .into_result()
}

/// The retry loop core, parameterized by a per-attempt run function that returns a
/// [`CoderRunCompletion`]. The final attempt's supervision report is retained across
/// every auth/rate-limit retry and returned alongside the terminal outcome.
fn run_with_transcript_retrying_reported_using<F>(
    build_cmd: F,
    transcript_file: Option<&Path>,
    config: &crate::transcript_pump::TranscriptPumpConfig,
    notify_fn: &dyn Fn(&str, &str),
    refresh_fn: &dyn Fn() -> Result<(), crate::claude_auth::AuthError>,
    claude_no_progress_recovery: bool,
    launch_deadline: Option<SupervisionDeadline>,
    run_fn: &dyn Fn(
        Command,
        Option<&Path>,
        &crate::transcript_pump::TranscriptPumpConfig,
        Option<SupervisionDeadline>,
    ) -> CoderRunCompletion,
) -> CoderRunCompletion
where
    F: Fn() -> Command,
{
    let mut attempt: u32 = 0;
    let mut rl_state = RateLimitState::Normal;
    let mut auth_refreshed = false;
    let mut no_progress_retries = 0u32;
    // Derive the starting phase from existing per-phase siblings so a resumed
    // Task never overwrites or collides with `.N.jsonl` evidence a prior run
    // preserved; the process-local counter alone would restart at 0.
    let mut phase: u32 = next_transcript_phase(transcript_file);
    // Accumulate EVERY phase's supervision launch in order, so an earlier auth/rate-limit
    // phase's unconfirmed sweep is never dropped when a later retry runs clean.
    let mut aggregate = CoderSupervisionReport::default();

    loop {
        // The one resolved config value is retained across every auth/rate-limit
        // phase of this launch, so a mid-launch retry never re-resolves or picks
        // up a different value.
        let deadline = launch_deadline.or_else(|| {
            (claude_no_progress_recovery
                && transcript_file.is_some()
                && config.claude_no_progress_retries > 0)
                .then_some(SupervisionDeadline::ClaudeNoProgress(
                    config.claude_no_progress_timeout,
                ))
        });
        let completion = run_fn(build_cmd(), transcript_file, config, deadline);
        aggregate.extend_ordered(completion.report);
        let exit = match completion.terminal {
            Ok(exit) => exit,
            Err(err) => {
                if claude_no_progress_recovery && err.is::<ClaudeNoProgressTimeoutError>() {
                    if no_progress_retries >= config.claude_no_progress_retries {
                        return CoderRunCompletion {
                            terminal: Err(anyhow::Error::new(ClaudeNoProgressExhaustedError::new(
                                no_progress_retries.saturating_add(1),
                            ))),
                            report: aggregate,
                        };
                    }
                    if let Err(phase_error) =
                        prepare_transcript_retry_phase(transcript_file, &mut phase)
                    {
                        return CoderRunCompletion {
                            terminal: Err(anyhow::Error::new(phase_error)),
                            report: aggregate,
                        };
                    }
                    let factor = 1u32.checked_shl(no_progress_retries).unwrap_or(u32::MAX);
                    let wait = config
                        .claude_no_progress_backoff
                        .checked_mul(factor)
                        .unwrap_or(Duration::MAX);
                    no_progress_retries = no_progress_retries.saturating_add(1);
                    eprintln!(
                        "  Claude made no model progress before the deadline; retrying the same Task after {}s ({}/{}).",
                        wait.as_secs(),
                        no_progress_retries,
                        config.claude_no_progress_retries
                    );
                    if let Some(path) = transcript_file
                        && let Err(error) = write_provider_retry_wait(path, wait)
                    {
                        eprintln!(
                            "warning: could not persist Claude no-progress retry timing: {error:#}"
                        );
                    }
                    std::thread::sleep(wait);
                    if let Some(path) = transcript_file
                        && let Err(error) = finish_provider_retry_wait(path)
                    {
                        eprintln!(
                            "warning: could not finalize Claude no-progress retry timing: {error:#}"
                        );
                    }
                    continue;
                }
                return CoderRunCompletion {
                    terminal: Err(err),
                    report: aggregate,
                };
            }
        };
        if exit == 0 {
            if auth_refreshed {
                notify_fn("Fluent", "Recovered after credential refresh.");
                eprintln!("  Credential refresh resolved the auth issue — continuing.");
            }
            if matches!(rl_state, RateLimitState::RateLimited) {
                notify_fn("Fluent", "Fluent resumed after rate-limit pause.");
                eprintln!("  Rate-limit cleared — resuming.");
            }
            return CoderRunCompletion {
                terminal: Ok(exit),
                report: aggregate,
            };
        }

        let Some(path) = transcript_file else {
            return CoderRunCompletion {
                terminal: Ok(exit),
                report: aggregate,
            };
        };

        if let Some(auth_err) = crate::claude_auth::classify_transcript_auth_failure(path) {
            if !auth_refreshed {
                auth_refreshed = true;
                if matches!(auth_err, crate::claude_auth::AuthError::NotLoggedIn) {
                    eprintln!(
                        "  Claude login failure detected — refreshing credentials and retrying."
                    );
                } else {
                    eprintln!("  Auth 401 detected — refreshing credentials and retrying.");
                }
                if let Err(err) = prepare_transcript_retry_phase(transcript_file, &mut phase) {
                    return CoderRunCompletion {
                        terminal: Err(anyhow::Error::new(err)),
                        report: aggregate,
                    };
                }
                if let Err(error) = refresh_fn() {
                    return CoderRunCompletion {
                        terminal: Err(anyhow::Error::new(error)),
                        report: aggregate,
                    };
                }
                continue;
            }
            return CoderRunCompletion {
                terminal: Err(anyhow::Error::new(auth_err)),
                report: aggregate,
            };
        }

        // Try structured parsing first, then fall back to text detection.
        let parsed = parse_rate_limit_from_transcript(path);
        let is_rate_limited = parsed.is_some() || transcript_indicates_rate_limit(path);

        if !is_rate_limited {
            return CoderRunCompletion {
                terminal: Ok(exit),
                report: aggregate,
            };
        }

        if attempt >= RATE_LIMIT_MAX_RETRIES {
            eprintln!(
                "  Rate-limit detected on attempt {}; retry budget exhausted.",
                attempt + 1
            );
            return CoderRunCompletion {
                terminal: Err(anyhow::Error::new(RateLimitExhaustedError::new(exit))),
                report: aggregate,
            };
        }

        let jitter = rate_limit_jitter();

        let (wait, reason) = if let Some(ref info) = parsed {
            let now = SystemTime::now();
            let base_wait = info.retry_at.duration_since(now).unwrap_or(Duration::ZERO);
            (base_wait + jitter, info.reason.clone())
        } else {
            (
                rate_limit_retry_after() + jitter,
                "Rate limited".to_string(),
            )
        };

        let retry_at = SystemTime::now() + wait;
        rl_state = transition_rate_limit_state(&rl_state, &reason, retry_at, notify_fn);

        eprintln!(
            "  Rate-limit detected on attempt {} ({reason}); sleeping {}s before retry.",
            attempt + 1,
            wait.as_secs()
        );
        if let Err(err) = prepare_transcript_retry_phase(transcript_file, &mut phase) {
            return CoderRunCompletion {
                terminal: Err(anyhow::Error::new(err)),
                report: aggregate,
            };
        }
        if let Err(error) = write_provider_retry_wait(path, wait) {
            eprintln!("warning: could not persist provider retry timing: {error:#}");
        }
        std::thread::sleep(wait);
        if let Err(error) = finish_provider_retry_wait(path) {
            eprintln!("warning: could not finalize provider retry timing: {error:#}");
        }
        attempt += 1;
    }
}

/// Mock coder for testing. Calls a closure to determine behavior.
#[cfg(test)]
pub struct MockCoder<F>
where
    F: Fn(&str, u32) -> (i32, Option<String>),
{
    pub handler: F,
    pub call_count: std::sync::atomic::AtomicU32,
}

#[cfg(test)]
impl<F> Coder for MockCoder<F>
where
    F: Fn(&str, u32) -> (i32, Option<String>) + Send + Sync,
{
    fn run(
        &self,
        prompt: &str,
        _system_prompt: &str,
        _working_dir: &Path,
        _extra_args: &[String],
        _extra_env: &[(String, String)],
        _transcript_file: Option<&Path>,
    ) -> Result<i32> {
        let n = self
            .call_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let (exit_code, status_to_write) = (self.handler)(prompt, n);
        // The mock doesn't write status — the test setup handles it
        let _ = status_to_write;
        Ok(exit_code)
    }

    fn run_interactive(
        &self,
        _system_prompt: &str,
        _working_dir: &Path,
        _extra_args: &[String],
        _extra_env: &[(String, String)],
    ) -> Result<i32> {
        Ok(0)
    }
}

#[cfg(test)]
mod pump_supervision_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// A pump reader that panics on its first read, modelling a pump that crashes
    /// while its coder is still alive.
    struct PanicOnRead;

    impl std::io::Read for PanicOnRead {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("simulated pump panic");
        }
    }

    #[cfg(unix)]
    #[test]
    fn pump_panic_recovers_while_console_is_saturated() {
        // B6: a pump that panics while its coder is still alive must recover
        // promptly. The panic never blocks on a saturated console: the production
        // sink declines every preview (never touching fd 2) and the process-wide
        // hook keeps the pump thread's panic off the blocking default stderr path.
        // Supervision returns a typed failure and its guard terminates and reaps
        // the still-live coder.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let status = crate::transcript_pump::status_path_for(&transcript);

        // A live coder that outlives the pump panic.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("sleep 5");
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.spawn().unwrap();
        let child_id = child.id();

        // A pump whose reader panics immediately, while the coder keeps running.
        let pump = crate::transcript_pump::spawn_pump(
            PanicOnRead,
            transcript.clone(),
            Some(status.clone()),
            crate::transcript_pump::console_preview_sink(),
            crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();

        let mut supervisor = CoderSupervisor::new(child, child_id);
        supervisor.attach_pump(pump);

        let started = Instant::now();
        let result = supervisor.supervise(None);
        let elapsed = started.elapsed();

        let err = result.expect_err("a pump panic must surface as a typed failure");
        assert!(
            err.downcast_ref::<crate::transcript_pump::TranscriptPumpError>()
                .is_some(),
            "the failure must be a typed transcript-pump error: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "panic recovery must be prompt, well before the coder's 5s sleep; took {elapsed:?}"
        );

        // The guard terminates and reaps the still-live coder.
        drop(supervisor);
        let alive = Command::new("/bin/kill")
            .args(["-0", &child_id.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "the live coder must be terminated and reaped after the pump panic"
        );

        // The terminal status names the panic.
        let persisted: crate::transcript_pump::PumpStatus =
            serde_json::from_slice(&std::fs::read(&status).unwrap()).unwrap();
        assert_eq!(persisted.state, crate::transcript_pump::PumpState::Failed);
        assert!(persisted.error.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn pump_failure_terminates_and_reaps_live_coder() {
        // Once both processes are ready, start a pump whose transcript path is a
        // directory, so it fails while the coder is still alive. A pump failure must
        // terminate and reap the coder's WHOLE process group — the leader and a
        // backgrounded descendant that never touches stdout, so neither can be
        // killed incidentally by SIGPIPE. Both must be gone and neither's delayed
        // side effect may occur after the typed failure returns.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::create_dir(&transcript).unwrap();
        let d = dir.path().display();

        // Delay startup to exercise the readiness barrier. The leader records
        // both PIDs; each process waits for the test before its delayed side effect.
        // Nothing reads or writes stdout, so neither dies incidentally from SIGPIPE.
        // Require each delay to succeed: a group SIGKILL can reach sleep before
        // its waiting shell, which must not turn that interruption into a marker.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "sleep 0.1; echo $$ > {d}/leader.pid; \
             ( while [ ! -f {d}/ready ]; do sleep 0.01; done; \
               sleep 1 && : > {d}/descendant-ran ) & echo $! > {d}/descendant.pid; \
             while [ ! -f {d}/ready ]; do sleep 0.01; done; \
             sleep 1 && : > {d}/leader-ran"
        ));
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.stdout(Stdio::piped()).spawn().unwrap();
        let child_id = child.id();
        let mut supervisor = CoderSupervisor::new(child, child_id);
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        let pids = ["leader.pid", "descendant.pid"].map(|pidfile| {
            loop {
                if let Ok(pid) = std::fs::read_to_string(dir.path().join(pidfile)) {
                    if pid.trim().parse::<u32>().is_ok() {
                        break pid;
                    }
                }
                assert!(
                    Instant::now() < ready_deadline,
                    "{pidfile} was not recorded"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let started = Instant::now();
        std::fs::write(dir.path().join("ready"), "").unwrap();
        let pump = crate::transcript_pump::spawn_pump(
            supervisor.take_stdout().unwrap(),
            transcript.clone(),
            Some(crate::transcript_pump::status_path_for(&transcript)),
            crate::transcript_pump::console_preview_sink(),
            crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        supervisor.attach_pump(pump);
        let result = supervisor.supervise(None);
        drop(supervisor);
        let elapsed = started.elapsed();

        let err = result.expect_err("a pump failure must surface as an error");
        assert!(
            err.downcast_ref::<crate::transcript_pump::TranscriptPumpError>()
                .is_some(),
            "the failure must be a typed transcript-pump infrastructure error: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "the live coder group must be terminated promptly; took {elapsed:?}"
        );

        let is_alive = |pid: &str| {
            Command::new("/bin/kill")
                .args(["-0", pid.trim()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        for pid in pids {
            assert!(!is_alive(&pid), "process {pid} survived the pump failure");
        }

        // Wait past the 1s side-effect delay: neither the leader nor the reaped
        // descendant may run its delayed side effect after the boundary returned.
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            !dir.path().join("leader-ran").exists(),
            "the leader ran a delayed side effect after termination"
        );
        assert!(
            !dir.path().join("descendant-ran").exists(),
            "the descendant ran a delayed side effect after termination"
        );

        let status_path = crate::transcript_pump::status_path_for(&transcript);
        let status: crate::transcript_pump::PumpStatus =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        assert_eq!(status.state, crate::transcript_pump::PumpState::Failed);
        assert!(
            status.error.is_some(),
            "the persisted status must name the specific pump error"
        );
    }

    #[test]
    fn successful_capture_returns_coder_exit_and_persists_bytes() {
        // The ordinary path: the coder writes records and exits 0. Every byte is
        // captured and the coder's exit code is returned.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("printf '{\"type\":\"a\"}\\n{\"type\":\"b\"}\\n'; exit 0");

        let exit = run_with_transcript(
            cmd,
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        assert_eq!(exit, 0);
        let body = std::fs::read_to_string(&transcript).unwrap();
        assert!(body.contains("\"type\":\"a\""));
        assert!(body.contains("\"type\":\"b\""));
        let execution: crate::execution::ExecutionRecord = serde_json::from_slice(
            &std::fs::read(crate::execution::record_path_for_transcript(&transcript)).unwrap(),
        )
        .unwrap();
        assert_eq!(execution.state, crate::execution::ExecutionState::Settled);
        assert_eq!(execution.owner_pid, std::process::id());
        assert!(execution.settled_at.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn transcript_capture_returns_when_descendant_holds_stdout_open() {
        // The leader emits a record and exits while a same-group descendant
        // inherits stdout and sleeps, holding the pipe's write end open. The
        // pump would wait for EOF forever unless supervision terminates the
        // surviving descendant first. Fluent must return promptly, reap the
        // descendant, preserve the leader's output, and leave terminal pump
        // status — not wait out the descendant's 30-second sleep.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let pid_path = dir.path().join("descendant.pid");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("sleep 30 & echo $! > descendant.pid; printf '{\"type\":\"leader\"}\\n'; exit 0")
            .current_dir(dir.path());

        let started = Instant::now();
        let exit = run_with_transcript(
            cmd,
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(exit, 0);
        assert!(
            elapsed < Duration::from_secs(10),
            "supervision must not wait out the descendant's sleep; took {elapsed:?}"
        );

        let body = std::fs::read_to_string(&transcript).unwrap();
        assert!(
            body.contains("\"type\":\"leader\""),
            "the leader's output must be preserved: {body:?}"
        );

        let pid = std::fs::read_to_string(&pid_path).unwrap();
        let alive = Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            !alive.success(),
            "the same-group descendant must be reaped before returning"
        );

        let status_path = crate::transcript_pump::status_path_for(&transcript);
        let status: crate::transcript_pump::PumpStatus =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        assert_eq!(
            status.state,
            crate::transcript_pump::PumpState::Complete,
            "terminal pump status must record completed capture"
        );
    }

    /// A programmable leader for deterministic cleanup-ordering and failure tests.
    /// It records every operation the managed child performs, so the sweep-before-
    /// reap order, the direct-kill fallback, and exactly-once reaping are observable
    /// without spawning real processes.
    struct FakeLeader {
        id: u32,
        calls: Arc<Mutex<Vec<&'static str>>>,
        poll: ExitObservation,
        group_settles: bool,
        kill_succeeds: bool,
        /// Successive reap results, popped per call; an empty queue reaps `None`.
        reaps: std::collections::VecDeque<Option<i32>>,
    }

    impl FakeLeader {
        fn new(calls: Arc<Mutex<Vec<&'static str>>>, reap: Option<i32>) -> Self {
            Self {
                id: 4242,
                calls,
                poll: ExitObservation::Running,
                group_settles: true,
                kill_succeeds: true,
                reaps: std::collections::VecDeque::from([reap]),
            }
        }
    }

    impl LeaderProcess for FakeLeader {
        fn id(&self) -> u32 {
            self.id
        }
        fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
            None
        }
        fn poll_exit(&mut self) -> ExitObservation {
            self.calls.lock().unwrap().push("poll_exit");
            self.poll
        }
        fn wait_exit(&mut self) -> ExitObservation {
            self.calls.lock().unwrap().push("wait_exit");
            ExitObservation::Exited
        }
        fn signal_group(&mut self, _observation: ExitObservation) -> GroupSweep {
            self.calls.lock().unwrap().push("signal_group");
            if self.group_settles {
                GroupSweep::Delivered
            } else {
                // Inject a real OS error so the retained sweep diagnostic carries a
                // recoverable ErrorKind and message, as a genuine EPERM sweep would.
                GroupSweep::Failed(ProcessOpError::from_io(
                    "fake group signal",
                    &std::io::Error::from_raw_os_error(libc::EPERM),
                ))
            }
        }
        fn kill_leader(&mut self) -> Result<(), ProcessOpError> {
            self.calls.lock().unwrap().push("kill_leader");
            if self.kill_succeeds {
                Ok(())
            } else {
                Err(ProcessOpError::from_io(
                    "fake direct kill",
                    &std::io::Error::from_raw_os_error(libc::EPERM),
                ))
            }
        }
        fn reap(&mut self) -> Result<i32, ProcessOpError> {
            self.calls.lock().unwrap().push("reap");
            self.reaps.pop_front().unwrap_or(None).ok_or_else(|| {
                ProcessOpError::from_io(
                    "fake reap",
                    &std::io::Error::from_raw_os_error(libc::ECHILD),
                )
            })
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn exited_macos_group_eperm_means_no_signalable_members() {
        let failed = || {
            GroupSweep::Failed(ProcessOpError::from_io(
                "kill process group",
                &std::io::Error::from_raw_os_error(libc::EPERM),
            ))
        };

        assert!(matches!(
            classify_group_sweep_after_observation(ExitObservation::Exited, failed()),
            GroupSweep::AlreadyGone
        ));
        assert!(matches!(
            classify_group_sweep_after_observation(ExitObservation::Running, failed()),
            GroupSweep::Failed(_)
        ));
    }

    #[test]
    fn group_signal_failure_falls_back_to_child_kill_and_reaps_once() {
        // B6: when the verified group signal fails, cleanup falls back to killing the
        // direct child while it is still owned, and reaps the leader exactly once
        // even across a repeated cleanup call.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            group_settles: false,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut managed = ManagedChild::new(Box::new(leader));
        // A direct-kill fallback terminates and reaps the leader — a successful
        // cleanup for the run — even though the group could not be verifiably swept.
        // A failed group signal after a reaped leader is a normal path (the group is
        // already gone), not a run-aborting fault; the same successful outcome is
        // cached and returned verbatim on repeat.
        assert_eq!(managed.terminate_and_reap().unwrap(), 0);
        assert_eq!(
            managed.terminate_and_reap().unwrap(),
            0,
            "the reaped outcome is cached on repeat, never re-signaled"
        );
        // The group was not verifiably swept, so Drop must stay conservative and not
        // join a pump that a surviving descendant could keep open.
        assert!(
            !managed.group_swept(),
            "an unconfirmed group sweep is never recorded as swept"
        );
        // The structured sweep failure stays retained and inspectable (a non-blocking
        // diagnostic), rather than being written to a possibly-saturated stderr.
        assert!(
            managed.unconfirmed_group_sweep().is_some(),
            "the unconfirmed sweep's OS error is retained for observation"
        );

        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| **c == "signal_group").count(),
            1,
            "the group is signaled once"
        );
        assert_eq!(
            calls.iter().filter(|c| **c == "kill_leader").count(),
            1,
            "a failed group signal falls back to a direct child kill"
        );
        assert_eq!(
            calls.iter().filter(|c| **c == "reap").count(),
            1,
            "the leader is reaped exactly once"
        );
        // The group is signaled before the leader is reaped.
        let signal_at = calls.iter().position(|c| *c == "signal_group").unwrap();
        let reap_at = calls.iter().position(|c| *c == "reap").unwrap();
        assert!(signal_at < reap_at, "the group is signaled before reaping");
    }

    #[test]
    fn repeated_cleanup_is_a_no_op_after_success() {
        // B6: once cleanup succeeds, a repeated explicit cleanup (or a later Drop) is
        // a no-op — it never re-signals the group or re-reaps the leader.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            poll: ExitObservation::Exited,
            ..FakeLeader::new(Arc::clone(&calls), Some(7))
        };
        let mut managed = ManagedChild::new(Box::new(leader));
        assert_eq!(managed.terminate_and_reap().unwrap(), 7);
        assert_eq!(managed.terminate_and_reap().unwrap(), 7);
        assert_eq!(managed.terminate_and_reap().unwrap(), 7);
        // The reaped code is cached on the finalized outcome, so a later reader (a
        // caller that already reaped, or Drop) can recover it without re-waiting.
        assert_eq!(
            managed.exit_code(),
            Some(7),
            "the finalized outcome caches the reaped exit code"
        );

        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            ["poll_exit", "signal_group", "reap"],
            "sweep before reaping the exited leader, without repeating cleanup or falling back to a direct kill"
        );
    }

    #[test]
    fn no_transcript_wait_error_uses_managed_cleanup() {
        // B6: a no-transcript coder whose reap fails still routes through managed
        // cleanup — the group is swept — and the error surfaces rather than leaking.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            poll: ExitObservation::Exited,
            ..FakeLeader::new(Arc::clone(&calls), None)
        };
        let mut supervisor = CoderSupervisor::with_leader(Box::new(leader));
        let result = supervisor.wait_no_pump();
        assert!(result.is_err(), "a failed reap surfaces as an error");
        assert!(
            calls.lock().unwrap().iter().any(|c| *c == "signal_group"),
            "managed cleanup swept the group despite the reap failure"
        );
    }

    #[test]
    fn double_termination_failure_is_cached_not_retried() {
        // B6: when both the group signal and the direct kill fail, cleanup returns a
        // NotTerminated failure without blocking on a reap, and — because cleanup is
        // one-shot — a later call returns the cached failure verbatim without
        // re-signaling a PID that may by then be recycled.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            group_settles: false,
            kill_succeeds: false,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut managed = ManagedChild::new(Box::new(leader));
        assert!(
            matches!(
                managed.terminate_and_reap(),
                Err(CleanupError::NotTerminated { .. })
            ),
            "an unterminable coder is a cleanup failure, not a clean reap"
        );
        assert!(matches!(
            managed.terminate_and_reap(),
            Err(CleanupError::NotTerminated { .. })
        ));
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| **c == "signal_group").count(),
            1,
            "the failed termination is cached, never re-signaled"
        );
        assert_eq!(
            calls.iter().filter(|c| **c == "reap").count(),
            0,
            "an unterminated coder never blocks on a reap"
        );
    }

    #[test]
    fn reap_failure_is_cached_not_retried() {
        // B6: a failed reap is cached, not retried — a later call returns the cached
        // NotReaped failure without a second reap that, on a recycled PID, could reap
        // an unrelated process. One-shot cleanup is the safety contract.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut leader = FakeLeader::new(Arc::clone(&calls), None);
        leader.reaps = std::collections::VecDeque::from([None, Some(5)]);
        let mut managed = ManagedChild::new(Box::new(leader));
        assert!(matches!(
            managed.terminate_and_reap(),
            Err(CleanupError::NotReaped { .. })
        ));
        assert!(
            matches!(
                managed.terminate_and_reap(),
                Err(CleanupError::NotReaped { .. })
            ),
            "the failed reap is cached, not retried into a second reap"
        );
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| **c == "signal_group").count(),
            1,
            "the settled group is not re-signaled"
        );
        assert_eq!(
            calls.iter().filter(|c| **c == "reap").count(),
            1,
            "the leader is never reaped a second time"
        );
    }

    #[test]
    fn identity_lost_leader_is_never_signaled_and_stays_unswept() {
        // B5/B6: an ECHILD identity loss must never signal, kill, or reap the
        // possibly-recycled PID, and it must NOT be recorded as swept — the group and
        // its descendants are not proven gone, so `group_swept()` stays false and a
        // pump join is never attempted on Drop. The result is cached one-shot.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            poll: ExitObservation::IdentityLost,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut managed = ManagedChild::new(Box::new(leader));
        assert!(matches!(
            managed.terminate_and_reap(),
            Err(CleanupError::IdentityLost { .. })
        ));
        assert!(
            !managed.group_swept(),
            "identity loss does not prove the group swept"
        );
        // A repeat returns the cached identity loss without re-observing or touching
        // the recycled PID.
        assert!(matches!(
            managed.terminate_and_reap(),
            Err(CleanupError::IdentityLost { .. })
        ));
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| **c == "poll_exit").count(),
            1,
            "the leader is observed once, then the identity loss is cached"
        );
        assert_eq!(
            calls.iter().filter(|c| **c == "signal_group").count(),
            0,
            "a recycled PID/PGID is never signaled"
        );
        assert_eq!(calls.iter().filter(|c| **c == "kill_leader").count(), 0);
        assert_eq!(
            calls.iter().filter(|c| **c == "reap").count(),
            0,
            "a recycled PID is never reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_with_unswept_group_does_not_block_joining_a_live_pump() {
        // B5/B6: this pins the Drop *wall-clock* contract — when the group sweep is
        // unconfirmed (`group_swept()` is false, here via an ECHILD identity loss),
        // Drop detaches the still-running pump instead of joining it, returning
        // within a deadline rather than hanging forever on a pump that never reaches
        // EOF. The pipe here is held open by an independent process standing in for a
        // surviving descendant — this test isolates the non-join timing, NOT real
        // process-group descendant sweeping, which `no_transcript_sweeps_real_descendants`
        // and `real_leader_is_reaped_exactly_once_and_leaves_no_zombie` cover at the
        // OS boundary.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let status = crate::transcript_pump::status_path_for(&transcript);

        // An independent process that holds the pump's read source open without ever
        // writing to it or closing it, so the pump thread blocks on read — a stand-in
        // for a surviving descendant that keeps the transcript pipe open.
        let mut writer = Command::new("/bin/sh");
        writer.arg("-c").arg("sleep 30").stdout(Stdio::piped());
        let mut writer_child = writer.spawn().unwrap();
        let source = writer_child.stdout.take().unwrap();

        let pump = crate::transcript_pump::spawn_pump(
            source,
            transcript.clone(),
            Some(status.clone()),
            crate::transcript_pump::console_preview_sink(),
            crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();

        // A leader whose identity was already lost (ECHILD): the group is never
        // verifiably swept, so `group_swept()` stays false and Drop must not join.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            poll: ExitObservation::IdentityLost,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut supervisor = CoderSupervisor::with_leader(Box::new(leader));
        supervisor.attach_pump(pump);

        let started = Instant::now();
        drop(supervisor);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "Drop must not block joining a pump whose descendant still holds stdout; took {elapsed:?}"
        );

        // Release the still-blocked pump reader so its detached thread can exit.
        let _ = writer_child.kill();
        let _ = writer_child.wait();
    }

    #[test]
    fn cleanup_failure_composes_with_primary_pump_error() {
        // B6/B7: a primary pump error is preserved as the cause while a cleanup
        // failure is attached as context — cleanup never masks the primary fault.
        let err = compose_pump_error(
            crate::transcript_pump::TranscriptPumpError::new("primary pump fault"),
            Err(CleanupError::NotReaped {
                id: 99,
                source: ProcessOpError::from_io(
                    "reap leader",
                    &std::io::Error::from_raw_os_error(libc::ECHILD),
                ),
            }),
        );
        assert!(
            err.downcast_ref::<crate::transcript_pump::TranscriptPumpError>()
                .is_some(),
            "the primary pump fault is preserved as the cause: {err:#}"
        );
        // The typed cleanup failure is attached as downcastable context, not a
        // flattened string, so both faults stay structurally recoverable.
        assert!(
            err.downcast_ref::<CleanupError>().is_some(),
            "the cleanup failure is attached as typed context: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("could not be reaped"),
            "the cleanup failure is attached as context: {err:#}"
        );
    }

    #[test]
    fn process_op_error_retains_structured_kind_and_message() {
        // B5/B6: a failed process operation retains an OWNED structured payload — the
        // operation, the OS ErrorKind, the errno, and the original message — that is
        // recoverable structurally (not by parsing rendered text) and rendered in the
        // durable diagnostic.
        let err = ProcessOpError::from_io(
            "kill process group",
            &std::io::Error::from_raw_os_error(libc::EPERM),
        );
        assert_eq!(
            err.kind(),
            Some(std::io::ErrorKind::PermissionDenied),
            "the structured OS ErrorKind is retained, not reconstructed from errno"
        );
        let message = err.message().expect("the original OS message is retained");
        assert!(
            message.contains("os error"),
            "the retained message is the original OS message: {message}"
        );

        let rendered = err.to_string();
        assert!(
            rendered.contains("kill process group"),
            "the failed operation is named: {rendered}"
        );
        assert!(
            rendered.contains(message),
            "the durable diagnostic renders the retained OS message: {rendered}"
        );
        assert!(
            rendered.contains("PermissionDenied"),
            "the durable diagnostic renders the structured ErrorKind category: {rendered}"
        );
    }

    #[test]
    fn unconfirmed_group_sweep_recovers_structured_kind_and_message() {
        // B5/B6: the retained sweep diagnostic exposes the structured payload of a
        // failed group signal, so a caller recovers the OS ErrorKind and message from
        // the returned/durable diagnostic — not only from the rendered CleanupError.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            group_settles: false,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut managed = ManagedChild::new(Box::new(leader));
        assert_eq!(managed.terminate_and_reap().unwrap(), 0);

        let sweep = managed
            .unconfirmed_group_sweep()
            .expect("the unconfirmed group sweep retains its structured OS error");
        assert_eq!(
            sweep.kind(),
            Some(std::io::ErrorKind::PermissionDenied),
            "the ErrorKind is recoverable from the returned diagnostic"
        );
        assert!(
            sweep.message().is_some_and(|m| m.contains("os error")),
            "the original OS message is recoverable from the returned diagnostic: {sweep}"
        );
    }

    #[test]
    fn setup_error_is_finalized_through_managed_cleanup() {
        // B6: a stdout/pump SETUP failure is finalized through the managed child — the
        // group is swept and the leader reaped now — and the typed setup error is
        // composed with any structured cleanup failure rather than left to Drop or
        // discarded.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            group_settles: false,
            kill_succeeds: false,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut supervisor = CoderSupervisor::with_leader(Box::new(leader));
        let err = supervisor.finalize_setup_error(anyhow::anyhow!("coder stdout was not piped"));

        assert!(
            format!("{err:#}").contains("coder stdout was not piped"),
            "the setup error is preserved as the primary cause: {err:#}"
        );
        assert!(
            err.downcast_ref::<CleanupError>().is_some(),
            "the cleanup failure is composed in as typed context: {err:#}"
        );
        assert!(
            calls.lock().unwrap().iter().any(|c| *c == "signal_group"),
            "setup finalization swept the group rather than leaving it to Drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn real_leader_is_reaped_exactly_once_and_leaves_no_zombie() {
        // B5/B6: a real leader is observed then reaped exactly once. After cleanup the
        // kernel holds no zombie for its PID (a raw WNOHANG waitid returns ECHILD), and
        // a repeated cleanup returns the cached exit code without a second reap that
        // would itself ECHILD-fail. This is the zombie-sensitive exactly-once evidence
        // a deterministic FakeLeader seam cannot provide.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("exit 7").stdout(Stdio::null());
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.spawn().expect("spawn real leader");
        let pid = child.id();
        let mut managed = ManagedChild::new(Box::new(SystemLeader::new(child, pid)));

        // Wait for the leader's own exit (without reaping), then sweep and reap once;
        // the natural exit code survives the group SIGKILL to the already-exited leader.
        let code = managed
            .await_exit_then_cleanup()
            .expect("the leader is reaped");
        assert_eq!(
            code, 7,
            "the natural exit code is preserved through cleanup"
        );

        // Zombie-sensitive: no waitable child remains for this PID. A missed reap
        // would leave a waitable zombie; a double reap is impossible because the code
        // is cached and the leader is never waited twice.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG,
            )
        };
        assert_eq!(rc, -1, "no waitable child remains for the reaped leader");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD),
            "the leader left no zombie: it was reaped exactly once"
        );

        // A repeated cleanup returns the cached code without a second reap.
        assert_eq!(
            managed.terminate_and_reap().expect("cached exit code"),
            7,
            "repeated cleanup returns the cached code without reaping again"
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_transcript_sweeps_real_descendants() {
        // B6: a no-transcript coder that backgrounds a descendant routes through the
        // managed child, so the descendant is swept after the leader exits rather
        // than leaking. Uses a real process group, no pump.
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("descendant.pid");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("sleep 5 & echo $! > descendant.pid; exit 0")
            .current_dir(dir.path())
            .stdout(Stdio::null());

        let exit = run_with_transcript(
            cmd,
            None,
            &crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        assert_eq!(exit, 0);

        let pid = std::fs::read_to_string(&pid_path).unwrap();
        // Give the group signal a moment to land and the descendant to be reaped.
        std::thread::sleep(Duration::from_millis(200));
        let alive = Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "the no-transcript coder's backgrounded descendant must be swept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn natural_exit_sweeps_group_before_reaping() {
        // B5: the leader exits naturally and the pump reaches EOF, but a same-group
        // descendant (with stdout redirected away, so it does not hold the pipe) is
        // still swept. The fake-leader test pins signal-before-reap ordering;
        // this real-process test also waits for the OS to reap the descendant.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let pid_path = dir.path().join("descendant.pid");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(
                "( sleep 5 >/dev/null 2>&1 ) & echo $! > descendant.pid; \
                 printf '{\"type\":\"leader\"}\\n'; exit 0",
            )
            .current_dir(dir.path());

        let started = Instant::now();
        let exit = run_with_transcript(
            cmd,
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(exit, 0, "the leader's natural exit code is returned");
        assert!(
            elapsed < Duration::from_secs(4),
            "must not wait out the descendant's sleep; took {elapsed:?}"
        );

        let pid = std::fs::read_to_string(&pid_path).unwrap();
        // SIGKILL delivery can precede reaping by the descendant's new parent.
        // Bound observation below its natural sleep so a missed sweep still fails.
        let deadline = started + Duration::from_secs(4);
        let alive = loop {
            let alive = Command::new("/bin/kill")
                .args(["-0", pid.trim()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("probe the descendant after the group sweep")
                .success();
            if !alive || Instant::now() >= deadline {
                break alive;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            !alive,
            "the same-group descendant must exit before its natural sleep completes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pump_eof_does_not_end_child_supervision() {
        // B5: the leader closes its own stdout and keeps working. The pump reaches
        // EOF immediately, but EOF is NOT leader completion: supervision must neither
        // return nor terminate the healthy leader — it must let the leader finish its
        // work and preserve its distinctive natural exit code.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let d = dir.path().display();

        // Close stdout up front, then do work and exit with a distinctive code.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "exec 1>&-; sleep 0.3; : > {d}/leader-finished; exit 42"
        ));

        let started = Instant::now();
        let exit = run_with_transcript(
            cmd,
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            exit, 42,
            "the healthy leader's natural exit code must be preserved, not a kill"
        );
        assert!(
            dir.path().join("leader-finished").exists(),
            "the leader must run to completion; EOF must not terminate it early"
        );
        assert!(
            elapsed >= Duration::from_millis(250),
            "supervision must wait for the leader's own exit, not return at EOF; took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn descendant_that_closes_stdout_is_still_terminated() {
        // B5: a backgrounded descendant closes the inherited stdout (so the pump
        // reaches EOF) but keeps running. It must be swept before the boundary
        // returns, not left to run its delayed side effect.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let d = dir.path().display();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "( exec 1>&-; sleep 5; : > {d}/descendant-ran ) & echo $! > {d}/descendant.pid; \
             printf '{{\"type\":\"leader\"}}\\n'; exit 0"
        ));

        let started = Instant::now();
        let exit = run_with_transcript(
            cmd,
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(exit, 0);
        assert!(
            elapsed < Duration::from_secs(4),
            "must not wait out the descendant's sleep; took {elapsed:?}"
        );

        let pid = std::fs::read_to_string(dir.path().join("descendant.pid")).unwrap();
        let alive = Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "the descendant that closed stdout must still be swept"
        );
        std::thread::sleep(Duration::from_millis(700));
        assert!(
            !dir.path().join("descendant-ran").exists(),
            "the swept descendant must not run its delayed side effect"
        );
    }

    /// A pump reader that errors on its first read, modelling stdout failing while
    /// the coder is still alive.
    struct ErrorOnFirstRead;

    impl std::io::Read for ErrorOnFirstRead {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("simulated stdout read failure"))
        }
    }

    /// A pump reader that reaches EOF immediately, so capture succeeds and the
    /// coordinator settles a Complete status.
    struct EofReader;

    impl std::io::Read for EofReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    /// A status store that persists Running immediately but announces when it enters
    /// a terminal write and then blocks it until the test releases the gate. The
    /// handshake proves the store is blocked inside terminal persistence before the
    /// test observes the coder being reaped. It can also fail the Complete write, so
    /// the blocked write is the Failed fallback.
    struct GateTerminalStore {
        entered: std::sync::mpsc::Sender<crate::transcript_pump::PumpState>,
        gate: std::sync::mpsc::Receiver<()>,
        fail_complete: bool,
    }

    impl crate::transcript_pump::StatusStore for GateTerminalStore {
        fn write(&mut self, status: &crate::transcript_pump::PumpStatus) -> Result<(), String> {
            use crate::transcript_pump::PumpState;
            match status.state {
                PumpState::Running => Ok(()),
                PumpState::Complete if self.fail_complete => {
                    Err("simulated complete write failure".to_string())
                }
                _ => {
                    // Announce entry into the terminal write, then block on the gate.
                    let _ = self.entered.send(status.state);
                    let _ = self.gate.recv();
                    Ok(())
                }
            }
        }
    }

    /// Drive supervision against a coder and a gated terminal store, proving the
    /// coder is terminated and reaped while the store is blocked inside terminal
    /// persistence — the first fault reaches supervision before settlement unblocks.
    #[cfg(unix)]
    fn assert_first_fault_reaps_before_settlement<R>(reader: R, fail_complete: bool, coder: &str)
    where
        R: std::io::Read + Send + 'static,
    {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(coder);
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.spawn().unwrap();
        let child_id = child.id();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let store = GateTerminalStore {
            entered: entered_tx,
            gate: gate_rx,
            fail_complete,
        };
        let pump = crate::transcript_pump::spawn_pump_with_store(
            reader,
            transcript.clone(),
            Some(Box::new(store)),
            crate::transcript_pump::console_preview_sink(),
            crate::transcript_pump::TranscriptPumpConfig::default(),
        )
        .unwrap();

        let mut supervisor = CoderSupervisor::new(child, child_id);
        supervisor.attach_pump(pump);
        let handle = std::thread::spawn(move || supervisor.supervise(None));

        // Handshake: the store has entered terminal persistence and is now blocked.
        let entered = entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the store must enter a blocked terminal write");
        assert_ne!(entered, crate::transcript_pump::PumpState::Running);

        // While it is blocked, the coder must be terminated and reaped.
        let is_alive = |pid: u32| {
            Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while is_alive(child_id) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !is_alive(child_id),
            "the coder must be reaped while the terminal write is still blocked"
        );

        // Only now release the blocked terminal write; supervision returns typed.
        let _ = gate_tx.send(());
        let result = handle.join().unwrap();
        let err = result.expect_err("the first fault must surface as a typed failure");
        assert!(
            err.downcast_ref::<crate::transcript_pump::TranscriptPumpError>()
                .is_some(),
            "the failure must be a typed transcript-pump error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_fault_reaches_supervisor_before_terminal_status_unblocks() {
        // B2: a capture read fault publishes the first fault before terminal
        // settlement; supervision reaps the still-live coder while the terminal
        // (Failed) write is blocked.
        assert_first_fault_reaps_before_settlement(ErrorOnFirstRead, false, "sleep 5");
    }

    #[cfg(unix)]
    #[test]
    fn capture_panic_first_fault_reaches_supervisor_before_settlement() {
        // B2: a capture PANIC (not just a returned error) is caught, its first fault
        // published before settlement, and supervision reaps the still-live coder
        // while the terminal write is blocked.
        assert_first_fault_reaps_before_settlement(PanicOnRead, false, "sleep 5");
    }

    #[cfg(unix)]
    #[test]
    fn complete_write_failure_first_fault_reaches_supervisor_before_fallback() {
        // Re-audit regression: capture succeeds but the Complete write fails and the
        // Failed fallback blocks. The Complete failure must publish the first fault
        // BEFORE the blocked fallback, so supervision reaps the still-running coder
        // without waiting for the fallback to unblock.
        assert_first_fault_reaps_before_settlement(EofReader, true, "sleep 5");
    }

    #[test]
    fn supervise_report_carries_an_unconfirmed_group_sweep() {
        // B5/B6: the supervisor SURFACES a per-launch report, so a reaped-but-unswept
        // group's diagnostic reaches the role artifact boundary instead of being
        // dropped with the ManagedChild. A run whose group signal fails (EPERM) but
        // whose direct kill and reap succeed is a successful run with an unconfirmed
        // sweep, and the report carries the structured OS error.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            group_settles: false,
            poll: ExitObservation::Exited,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut supervisor = CoderSupervisor::with_leader(Box::new(leader));
        let exit = supervisor
            .wait_no_pump()
            .expect("the reaped-but-unswept run still succeeds");
        assert_eq!(exit, 0);
        let launch = supervisor.launch_supervision();
        assert_eq!(
            launch.exit_code,
            Some(0),
            "the reaped exit code rides on the launch"
        );
        let diag = match &launch.group_sweep {
            GroupSweepDisposition::Unconfirmed(diag) => diag,
            other => panic!("expected an unconfirmed sweep disposition, got {other:?}"),
        };
        assert_eq!(
            diag.errno,
            Some(libc::EPERM),
            "the EPERM errno is retained structurally, not only in rendered text"
        );
        assert!(
            diag.message.is_some(),
            "the original OS message is retained on the durable diagnostic"
        );
        assert!(
            !CoderSupervisionReport::of_launch(launch).is_clean(),
            "an unconfirmed group sweep is a non-clean report worth persisting"
        );
    }

    #[test]
    fn supervise_report_is_clean_when_the_group_is_swept() {
        // A verifiably swept group leaves nothing to persist: the report is clean.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let leader = FakeLeader {
            poll: ExitObservation::Exited,
            ..FakeLeader::new(Arc::clone(&calls), Some(0))
        };
        let mut supervisor = CoderSupervisor::with_leader(Box::new(leader));
        supervisor.wait_no_pump().unwrap();
        let launch = supervisor.launch_supervision();
        assert_eq!(
            launch.group_sweep,
            GroupSweepDisposition::Delivered,
            "a delivered SIGKILL is a truthful clean disposition"
        );
        assert!(
            CoderSupervisionReport::of_launch(launch).is_clean(),
            "a swept group produces no supervision diagnostic"
        );
    }

    /// A one-launch report carrying an unconfirmed group sweep with the given errno.
    fn unconfirmed_report(errno: i32) -> CoderSupervisionReport {
        CoderSupervisionReport::of_launch(CoderLaunchSupervision {
            exit_code: Some(0),
            group_sweep: GroupSweepDisposition::Unconfirmed(ProcessOpDiagnostic {
                operation: "kill process group".to_string(),
                kind: Some("PermissionDenied".to_string()),
                errno: Some(errno),
                message: Some("Operation not permitted".to_string()),
            }),
            provider_liveness: None,
        })
    }

    #[test]
    fn finish_supervised_run_persists_a_non_clean_report() {
        // The role artifact boundary persists a non-clean report as coder-supervision.json.
        let dir = tempfile::tempdir().unwrap();
        let completion = CoderRunCompletion {
            terminal: Ok(0),
            report: unconfirmed_report(libc::EPERM),
        };
        let code = finish_supervised_coder_run(completion, dir.path()).unwrap();
        assert_eq!(code, 0, "the terminal outcome passes through unchanged");
        let path = dir.path().join(CODER_SUPERVISION_SIDECAR);
        assert!(
            path.exists(),
            "a non-clean report is persisted as a sidecar"
        );
        let persisted: CoderSupervisionReport =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        match &persisted.launches[0].group_sweep {
            GroupSweepDisposition::Unconfirmed(diag) => assert_eq!(
                diag.errno,
                Some(libc::EPERM),
                "the persisted sidecar retains the structured OS error"
            ),
            other => panic!("expected a persisted unconfirmed sweep, got {other:?}"),
        }
    }

    #[test]
    fn retry_report_retains_an_earlier_phase_unconfirmed_sweep() {
        // The retry loop aggregates EVERY phase's launch in order, so an earlier phase's
        // unconfirmed sweep survives even when the final retry runs clean. Two attempts:
        // the first reports an unconfirmed sweep, the second a delivered sweep.
        let phase = std::sync::atomic::AtomicUsize::new(0);
        let run_fn = |_cmd: Command,
                      _t: Option<&Path>,
                      _c: &crate::transcript_pump::TranscriptPumpConfig,
                      _deadline: Option<SupervisionDeadline>|
         -> CoderRunCompletion {
            let n = phase.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // A non-zero exit on the first phase drives one auth retry.
                CoderRunCompletion {
                    terminal: Ok(1),
                    report: unconfirmed_report(libc::EPERM),
                }
            } else {
                CoderRunCompletion {
                    terminal: Ok(0),
                    report: CoderSupervisionReport::of_launch(CoderLaunchSupervision {
                        exit_code: Some(0),
                        group_sweep: GroupSweepDisposition::Delivered,
                        provider_liveness: None,
                    }),
                }
            }
        };

        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        // A 401 result event on the first phase so the loop takes exactly one auth retry.
        std::fs::write(
            &transcript,
            b"{\"type\":\"result\",\"api_error_status\":401}\n",
        )
        .unwrap();

        let completion = run_with_transcript_retrying_reported_using(
            || Command::new("/bin/true"),
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
            false,
            None,
            &run_fn,
        );
        assert_eq!(completion.terminal.unwrap(), 0, "the final retry succeeds");
        assert_eq!(
            completion.report.launches.len(),
            2,
            "both phases' launches are retained in order"
        );
        assert!(
            matches!(
                completion.report.launches[0].group_sweep,
                GroupSweepDisposition::Unconfirmed(_)
            ),
            "the earlier phase's unconfirmed sweep is not dropped by the clean retry"
        );
        assert!(
            !completion.report.is_clean(),
            "a report with any non-clean launch is persisted"
        );
    }

    #[test]
    fn claude_no_progress_retries_same_logical_run_and_preserves_phases() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let calls = std::sync::atomic::AtomicU32::new(0);
        let run_fn = |_cmd: Command,
                      path: Option<&Path>,
                      _config: &crate::transcript_pump::TranscriptPumpConfig,
                      deadline: Option<SupervisionDeadline>| {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(matches!(
                deadline,
                Some(SupervisionDeadline::ClaudeNoProgress(value))
                    if value == Duration::from_millis(25)
            ));
            std::fs::write(
                path.unwrap(),
                "{\"type\":\"system\",\"subtype\":\"api_retry\",\"retry_delay_ms\":25}\n",
            )
            .unwrap();
            if call < 2 {
                CoderRunCompletion::terminal_only(Err(anyhow::Error::new(
                    ClaudeNoProgressTimeoutError {
                        deadline: Duration::from_millis(25),
                    },
                )))
            } else {
                CoderRunCompletion::terminal_only(Ok(0))
            }
        };
        let config = crate::transcript_pump::TranscriptPumpConfig {
            claude_no_progress_timeout: Duration::from_millis(25),
            claude_no_progress_retries: 2,
            claude_no_progress_backoff: Duration::ZERO,
            ..Default::default()
        };

        let completion = run_with_transcript_retrying_reported_using(
            || Command::new("/bin/true"),
            Some(&transcript),
            &config,
            &|_, _| {},
            &|| Ok(()),
            true,
            None,
            &run_fn,
        );

        assert_eq!(completion.terminal.unwrap(), 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(phase_transcript_path(&transcript, 0).is_file());
        assert!(phase_transcript_path(&transcript, 1).is_file());
        assert_eq!(
            read_provider_retry_timing(&provider_timing_path(&transcript))
                .unwrap()
                .retry_count,
            2,
            "each no-progress backoff is visible as provider wait"
        );
    }

    #[test]
    fn claude_no_progress_exhaustion_remains_typed() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let calls = std::sync::atomic::AtomicU32::new(0);
        let run_fn = |_cmd: Command,
                      path: Option<&Path>,
                      _config: &crate::transcript_pump::TranscriptPumpConfig,
                      _deadline: Option<SupervisionDeadline>| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::fs::write(
                path.unwrap(),
                "{\"type\":\"system\",\"subtype\":\"init\"}\n",
            )
            .unwrap();
            CoderRunCompletion::terminal_only(Err(anyhow::Error::new(
                ClaudeNoProgressTimeoutError {
                    deadline: Duration::from_millis(1),
                },
            )))
        };
        let config = crate::transcript_pump::TranscriptPumpConfig {
            claude_no_progress_timeout: Duration::from_millis(1),
            claude_no_progress_retries: 1,
            claude_no_progress_backoff: Duration::ZERO,
            ..Default::default()
        };

        let completion = run_with_transcript_retrying_reported_using(
            || Command::new("/bin/true"),
            Some(&transcript),
            &config,
            &|_, _| {},
            &|| Ok(()),
            true,
            None,
            &run_fn,
        );

        assert!(
            completion
                .terminal
                .unwrap_err()
                .is::<ClaudeNoProgressExhaustedError>()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn zero_claude_no_progress_retries_disables_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let run_fn = |_cmd: Command,
                      _path: Option<&Path>,
                      _config: &crate::transcript_pump::TranscriptPumpConfig,
                      deadline: Option<SupervisionDeadline>| {
            assert_eq!(deadline, None);
            CoderRunCompletion::terminal_only(Ok(0))
        };
        let config = crate::transcript_pump::TranscriptPumpConfig {
            claude_no_progress_retries: 0,
            ..Default::default()
        };

        let completion = run_with_transcript_retrying_reported_using(
            || Command::new("/bin/true"),
            Some(&transcript),
            &config,
            &|_, _| {},
            &|| Ok(()),
            true,
            None,
            &run_fn,
        );

        assert_eq!(completion.terminal.unwrap(), 0);
    }

    #[test]
    fn finish_supervised_run_skips_a_clean_report() {
        // A clean report has nothing to persist, so no sidecar is written.
        let dir = tempfile::tempdir().unwrap();
        finish_supervised_coder_run(CoderRunCompletion::terminal_only(Ok(0)), dir.path()).unwrap();
        assert!(
            !dir.path().join(CODER_SUPERVISION_SIDECAR).exists(),
            "a clean supervision report writes no sidecar"
        );
    }

    #[test]
    fn finish_supervised_run_composes_a_sidecar_obstruction_as_typed_secondary() {
        // A sidecar obstruction (the artifact dir path is a FILE) is a typed
        // non-retryable error. When the run also failed, the typed run primary is
        // preserved as the base of the chain and the sidecar error rides along as a
        // downcastable secondary — neither is flattened, and the coder is never relaunched.
        let dir = tempfile::tempdir().unwrap();
        let obstruction = dir.path().join("not-a-dir");
        std::fs::write(&obstruction, b"x").unwrap();
        let report = unconfirmed_report(libc::EPERM);

        // A successful run whose sidecar write fails returns the typed sidecar error.
        let ok = CoderRunCompletion {
            terminal: Ok(0),
            report: report.clone(),
        };
        let err = finish_supervised_coder_run(ok, &obstruction)
            .expect_err("an obstructed sidecar surfaces an error");
        assert!(
            err.downcast_ref::<SupervisionSidecarError>().is_some(),
            "the sidecar obstruction is a downcastable typed error: {err:#}"
        );

        // A failed run whose sidecar ALSO fails preserves the typed run primary and
        // composes the sidecar error as a downcastable secondary.
        let pump = crate::transcript_pump::TranscriptPumpError::new("pump fault".to_string());
        let both = CoderRunCompletion {
            terminal: Err(anyhow::Error::new(pump)),
            report,
        };
        let composed = finish_supervised_coder_run(both, &obstruction)
            .expect_err("the composed failure still surfaces");
        assert!(
            composed
                .downcast_ref::<crate::transcript_pump::TranscriptPumpError>()
                .is_some(),
            "the typed run primary is preserved: {composed:#}"
        );
        assert!(
            composed.downcast_ref::<SupervisionSidecarError>().is_some(),
            "the sidecar error rides as a downcastable secondary: {composed:#}"
        );
    }
}

#[cfg(test)]
mod transcript_rate_limit_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn detects_session_limit_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.txt");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "Some normal output line").unwrap();
        writeln!(
            f,
            "You've hit your session limit · resets 7:10pm (America/Los_Angeles)"
        )
        .unwrap();
        writeln!(f, "Error: Coder exited with code 1").unwrap();
        drop(f);
        assert!(transcript_indicates_rate_limit(&path));
    }

    #[test]
    fn detects_generic_rate_limit_phrase() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.txt");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "Some normal output line").unwrap();
        writeln!(f, "rate-limit exceeded").unwrap();
        drop(f);
        assert!(transcript_indicates_rate_limit(&path));
    }

    #[test]
    fn no_marker_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.txt");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "All good, no limit hit here").unwrap();
        writeln!(f, "Some other text").unwrap();
        drop(f);
        assert!(!transcript_indicates_rate_limit(&path));
    }

    #[test]
    fn missing_file_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.txt");
        assert!(!transcript_indicates_rate_limit(&path));
    }
}

#[cfg(test)]
mod rate_limit_parsing_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn claude_code_parses_retry_after_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"system","subtype":"init","session_id":"s1","model":"claude-opus-4-6"}}"#
        )
        .unwrap();
        writeln!(f, r#"{{"type":"rate_limit_event","retry_after":300,"message":"Rate limited for 5 minutes"}}"#).unwrap();
        drop(f);

        let info = parse_rate_limit_from_transcript(&path).expect("should parse");
        assert_eq!(info.reason, "Rate limited for 5 minutes");
        let until_retry = info.retry_at.duration_since(SystemTime::now()).unwrap();
        assert!(until_retry.as_secs() <= 300);
        assert!(until_retry.as_secs() >= 298);
    }

    #[test]
    fn claude_code_parses_retry_after_ms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"rate_limit_event","retry_after_ms":60000,"message":"Wait 60s"}}"#
        )
        .unwrap();
        drop(f);

        let info = parse_rate_limit_from_transcript(&path).expect("should parse");
        assert_eq!(info.reason, "Wait 60s");
        let until_retry = info.retry_at.duration_since(SystemTime::now()).unwrap();
        assert!(until_retry.as_secs() <= 60);
        assert!(until_retry.as_secs() >= 58);
    }

    #[test]
    fn claude_code_parses_reset_at_iso8601() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"rate_limit_event","reset_at":"2099-01-01T00:00:00Z","message":"Resets Jan 1"}}"#).unwrap();
        drop(f);

        let info = parse_rate_limit_from_transcript(&path).expect("should parse");
        assert_eq!(info.reason, "Resets Jan 1");
        assert!(info.retry_at > SystemTime::now());
    }

    #[test]
    fn claude_code_returns_none_for_no_timing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"rate_limit_event"}}"#).unwrap();
        drop(f);

        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn claude_code_returns_none_for_unstructured_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.txt");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "You've hit your session limit · resets 7:10pm").unwrap();
        drop(f);

        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn claude_code_returns_latest_event_when_multiple_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"rate_limit_event","retry_after":60,"message":"First"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"rate_limit_event","retry_after":300,"message":"Second"}}"#
        )
        .unwrap();
        drop(f);

        let info = parse_rate_limit_from_transcript(&path).expect("should parse");
        assert_eq!(info.reason, "Second");
        let until_retry = info.retry_at.duration_since(SystemTime::now()).unwrap();
        assert!(until_retry.as_secs() >= 298);
    }

    #[test]
    fn codex_parses_rate_limit_error_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"thread.started","thread_id":"t1"}}"#).unwrap();
        writeln!(f, r#"{{"type":"error","code":"rate_limit","retry_after":120,"message":"Rate limit exceeded"}}"#).unwrap();
        drop(f);

        let info = parse_rate_limit_from_transcript(&path).expect("should parse");
        assert_eq!(info.reason, "Rate limit exceeded");
        let until_retry = info.retry_at.duration_since(SystemTime::now()).unwrap();
        assert!(until_retry.as_secs() <= 120);
        assert!(until_retry.as_secs() >= 118);
    }

    #[test]
    fn codex_returns_none_for_non_rate_limit_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"error","code":"internal","message":"Something broke"}}"#
        )
        .unwrap();
        drop(f);

        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn codex_returns_none_for_no_rate_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"thread.started","thread_id":"t1"}}"#).unwrap();
        writeln!(f, r#"{{"type":"turn.completed"}}"#).unwrap();
        drop(f);

        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn returns_none_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.jsonl");
        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn returns_none_for_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.jsonl");
        File::create(&path).unwrap();
        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn fixture_claude_code_retry_after() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "tests/fixtures/rate-limit-transcripts/claude-code/rate-limit-with-retry-after.jsonl",
        );
        let info = parse_rate_limit_from_transcript(&path).expect("should parse fixture");
        assert_eq!(
            info.reason,
            "You've hit your rate limit. Retry after 300 seconds."
        );
    }

    #[test]
    fn fixture_claude_code_reset_at() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "tests/fixtures/rate-limit-transcripts/claude-code/rate-limit-with-reset-at.jsonl",
        );
        let info = parse_rate_limit_from_transcript(&path).expect("should parse fixture");
        assert!(info.reason.contains("session limit"));
    }

    #[test]
    fn fixture_claude_code_no_timing() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rate-limit-transcripts/claude-code/rate-limit-no-timing.jsonl");
        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn fixture_claude_code_no_rate_limit() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rate-limit-transcripts/claude-code/no-rate-limit.jsonl");
        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }

    #[test]
    fn fixture_claude_code_multiple_events() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rate-limit-transcripts/claude-code/multiple-rate-limits.jsonl");
        let info = parse_rate_limit_from_transcript(&path).expect("should parse fixture");
        assert!(info.reason.contains("Second"));
    }

    #[test]
    fn codex_parses_reset_at_iso8601() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"error","code":"rate_limit","reset_at":"2099-01-01T00:00:00Z","message":"Resets Jan 1"}}"#).unwrap();
        drop(f);

        let info = parse_rate_limit_from_transcript(&path).expect("should parse");
        assert_eq!(info.reason, "Resets Jan 1");
        assert!(info.retry_at > SystemTime::now());
    }

    #[test]
    fn fixture_codex_retry_after() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rate-limit-transcripts/codex/rate-limit-with-retry-after.jsonl");
        let info = parse_rate_limit_from_transcript(&path).expect("should parse fixture");
        assert_eq!(info.reason, "Rate limit exceeded. Retry after 120 seconds.");
    }

    #[test]
    fn fixture_codex_reset_at() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rate-limit-transcripts/codex/rate-limit-with-reset-at.jsonl");
        let info = parse_rate_limit_from_transcript(&path).expect("should parse fixture");
        assert!(info.reason.contains("Resets at"));
        assert!(info.retry_at > SystemTime::now());
    }

    #[test]
    fn fixture_codex_no_rate_limit() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rate-limit-transcripts/codex/no-rate-limit.jsonl");
        assert!(parse_rate_limit_from_transcript(&path).is_none());
    }
}

#[cfg(test)]
mod jitter_tests {
    use super::*;

    #[test]
    fn jitter_respects_max() {
        let max = DEFAULT_JITTER_MAX_SECS;
        for _ in 0..100 {
            let j = rate_limit_jitter_with_max(max);
            assert!(j.as_secs() <= max);
        }
    }

    #[test]
    fn jitter_returns_zero_when_max_is_zero() {
        let j = rate_limit_jitter_with_max(0);
        assert_eq!(j, Duration::ZERO);
    }

    #[test]
    fn jitter_respects_custom_max() {
        let max = 10;
        for _ in 0..100 {
            let j = rate_limit_jitter_with_max(max);
            assert!(j.as_secs() <= max);
        }
    }
}

#[cfg(test)]
mod rate_limit_state_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn normal_to_rate_limited_fires_enter_notification() {
        let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let notify = move |title: &str, body: &str| {
            calls_clone
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
        };

        let state = RateLimitState::Normal;
        let retry_at = SystemTime::now() + Duration::from_secs(300);
        let new_state = transition_rate_limit_state(&state, "Rate limited", retry_at, &notify);

        assert!(matches!(new_state, RateLimitState::RateLimited));
        let notifications = calls.lock().unwrap();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].0, "Fluent");
        assert!(notifications[0].1.contains("Fluent paused: Rate limited"));
    }

    #[test]
    fn rate_limited_to_rate_limited_does_not_refire_notification() {
        let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let notify = move |title: &str, body: &str| {
            calls_clone
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
        };

        let _retry_at = SystemTime::now() + Duration::from_secs(300);
        let state = RateLimitState::RateLimited;
        let new_retry_at = SystemTime::now() + Duration::from_secs(600);
        let new_state =
            transition_rate_limit_state(&state, "Rate limited again", new_retry_at, &notify);

        assert!(matches!(new_state, RateLimitState::RateLimited));
        let notifications = calls.lock().unwrap();
        assert_eq!(notifications.len(), 0);
    }

    #[test]
    fn full_cycle_fires_enter_once_and_leave_once() {
        let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let notify = move |title: &str, body: &str| {
            calls_clone
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
        };

        // Normal → RateLimited (enter notification)
        let state = RateLimitState::Normal;
        let retry_at = SystemTime::now() + Duration::from_secs(300);
        let state = transition_rate_limit_state(&state, "Rate limited", retry_at, &notify);
        assert_eq!(calls.lock().unwrap().len(), 1);

        // RateLimited → RateLimited (no notification)
        let new_retry = SystemTime::now() + Duration::from_secs(600);
        let state = transition_rate_limit_state(&state, "Still limited", new_retry, &notify);
        assert_eq!(calls.lock().unwrap().len(), 1);

        // RateLimited → RateLimited again (no notification)
        let newer_retry = SystemTime::now() + Duration::from_secs(900);
        let _state = transition_rate_limit_state(&state, "Still limited", newer_retry, &notify);
        assert_eq!(calls.lock().unwrap().len(), 1);

        // The leave notification is checked separately in run_with_transcript_retrying
        // via the `if matches!(rl_state, RateLimited)` guard on exit-0.
    }
}

#[cfg(test)]
mod coder_kind_tests {
    use super::*;

    #[test]
    fn native_mapping_requires_only_provider_required_values() {
        for provider in [CoderKind::Claude, CoderKind::Codex, CoderKind::Pi] {
            assert!(
                provider
                    .validate_native_mapping(None, Some("high"))
                    .is_err()
            );
            assert!(
                provider
                    .validate_native_mapping(Some(""), Some("high"))
                    .is_err()
            );
            assert!(
                provider
                    .validate_native_mapping(Some("selected"), Some("high"))
                    .is_ok()
            );
        }
        assert!(
            CoderKind::Codex
                .validate_native_mapping(Some("selected"), None)
                .is_ok()
        );
        for effort in [None, Some("")] {
            assert!(
                CoderKind::Claude
                    .validate_native_mapping(Some("selected"), effort)
                    .is_err()
            );
            assert!(
                CoderKind::Pi
                    .validate_native_mapping(Some("selected"), effort)
                    .is_err()
            );
        }
        assert!(
            CoderKind::Pi
                .validate_native_mapping(Some("selected"), Some("invalid"))
                .is_err()
        );
        assert!(
            CoderKind::Pi
                .validate_native_mapping(Some("selected"), Some("off"))
                .is_ok()
        );
    }

    #[test]
    fn coder_kind_resolves_pi() {
        let kind = CoderKind::resolve(Some("pi")).unwrap();
        assert_eq!(kind, CoderKind::Pi);
    }

    #[test]
    fn coder_kind_resolves_claude() {
        let kind = CoderKind::resolve(Some("claude")).unwrap();
        assert_eq!(kind, CoderKind::Claude);
    }

    #[test]
    fn coder_kind_resolves_codex() {
        let kind = CoderKind::resolve(Some("codex")).unwrap();
        assert_eq!(kind, CoderKind::Codex);
    }

    #[test]
    fn coder_kind_resolves_opencode() {
        let kind = CoderKind::resolve(Some("opencode")).unwrap();
        assert_eq!(kind, CoderKind::Opencode);
        assert_eq!(kind.as_str(), "opencode");
    }

    #[test]
    fn coder_kind_serializes_opencode_as_kebab_case() {
        let json = serde_json::to_string(&CoderKind::Opencode).unwrap();
        assert_eq!(json, "\"opencode\"");
    }

    #[test]
    fn coder_kind_rejects_unknown_lists_opencode() {
        let err = CoderKind::resolve(Some("unknown")).unwrap_err().to_string();
        assert!(
            err.contains("opencode"),
            "error should list opencode: {err}"
        );
    }

    #[test]
    fn coder_kind_rejects_unknown() {
        let result = CoderKind::resolve(Some("unknown"));
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("pi"), "error should list pi: {err}");
    }

    #[test]
    fn coder_kind_serializes_pi_as_kebab_case() {
        let json = serde_json::to_string(&CoderKind::Pi).unwrap();
        assert_eq!(json, "\"pi\"");
    }

    #[test]
    fn coder_kind_serializes_claude_as_kebab_case() {
        let json = serde_json::to_string(&CoderKind::Claude).unwrap();
        assert_eq!(json, "\"claude\"");
    }

    #[test]
    fn coder_kind_round_trips_all_variants() {
        for kind in [
            CoderKind::Claude,
            CoderKind::Codex,
            CoderKind::Opencode,
            CoderKind::Pi,
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            let parsed: CoderKind = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn pi_as_str_returns_pi() {
        assert_eq!(CoderKind::Pi.as_str(), "pi");
    }
}

#[cfg(test)]
mod model_default_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn pi_default_matches_local_vllm() {
        // Pi's local vllm serves this exact name; drift silently 404s Pi launches.
        assert_eq!(DEFAULT_PI_MODEL, "qwen3.6-35b-a3b");
    }

    #[test]
    fn apply_coder_env_sets_git_editor_defaults() {
        let mut cmd = Command::new("/bin/true");
        let dir = tempfile::tempdir().unwrap();
        cmd.current_dir(dir.path());
        apply_coder_env(&mut cmd, &[]);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| *k == OsStr::new("GIT_EDITOR") && *v == Some(OsStr::new("false"))),
            "GIT_EDITOR default missing"
        );
        assert!(
            envs.iter()
                .any(|(k, v)| *k == OsStr::new("GIT_SEQUENCE_EDITOR")
                    && *v == Some(OsStr::new("false"))),
            "GIT_SEQUENCE_EDITOR default missing"
        );
        assert!(
            envs.iter()
                .any(|(k, v)| { *k == OsStr::new("PWD") && *v == Some(dir.path().as_os_str()) })
        );
        assert!(
            envs.iter()
                .any(|(k, v)| *k == OsStr::new("OLDPWD") && v.is_none())
        );
    }

    #[test]
    fn trusted_sandbox_always_uses_the_system_launcher() {
        assert_eq!(trusted_sandbox_executable(), "/usr/bin/sandbox-exec");
    }

    #[test]
    fn trusted_coder_environment_drops_unapproved_parent_paths() {
        let mut command = Command::new("/usr/bin/env");
        command.env("FLUENT_LIVE_PATH_SENTINEL", "/live/project");
        restrict_trusted_coder_env(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success());
        let environment = String::from_utf8(output.stdout).unwrap();
        assert!(!environment.contains("FLUENT_LIVE_PATH_SENTINEL"));
        assert!(!environment.lines().any(|line| line.starts_with("PWD=")));
        assert!(!environment.lines().any(|line| line.starts_with("OLDPWD=")));
    }

    #[cfg(unix)]
    #[test]
    fn coder_run_terminates_background_descendants_before_returning() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("descendant.pid");
        let launched_path = dir.path().join("descendant-launched");
        let denied_path = dir.path().join("descendant-write");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                "(echo launched > descendant-launched; sleep 0.2; echo escaped > descendant-write) & pid=$!; while [ ! -f descendant-launched ]; do :; done; echo $pid > descendant.pid",
            )
            .current_dir(dir.path());

        assert_eq!(
            run_with_transcript(
                command,
                None,
                &crate::transcript_pump::TranscriptPumpConfig::default()
            )
            .unwrap(),
            0
        );
        assert!(
            launched_path.exists(),
            "hostile descendant actually executed"
        );
        let pid = std::fs::read_to_string(pid_path).unwrap();
        // A killed process may linger as a zombie while init reaps it. Poll
        // until the process table entry is gone rather than racing init.
        let gone = {
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            let mut cleared = false;
            while std::time::Instant::now() < deadline {
                let s = Command::new("/bin/kill")
                    .args(["-0", pid.trim()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap();
                if !s.success() {
                    cleared = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            cleared
        };
        assert!(gone, "background descendant survived coder return");
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !denied_path.exists(),
            "terminated descendant wrote after the coder boundary returned"
        );
    }

    #[test]
    fn apply_coder_env_lets_caller_override() {
        let mut cmd = Command::new("/bin/true");
        apply_coder_env(&mut cmd, &[("GIT_EDITOR".to_string(), "vim".to_string())]);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| *k == OsStr::new("GIT_EDITOR") && *v == Some(OsStr::new("vim"))),
            "caller override of GIT_EDITOR should win"
        );
    }

    fn cmd_has_arg(cmd: &Command, arg: &str) -> bool {
        cmd.get_args().any(|a| a == OsStr::new(arg))
    }

    #[test]
    fn claude_command_omits_model_when_unset() {
        let coder = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
            effort: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(
            !cmd_has_arg(&cmd, "--model"),
            "should not pass --model when no model is configured"
        );
    }

    #[test]
    fn claude_command_passes_model_when_set() {
        let coder = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: Some("claude-sonnet-4-6".to_string()),
            effort: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(
            cmd_has_arg(&cmd, "--model"),
            "should pass --model when model is configured"
        );
        assert!(
            cmd_has_arg(&cmd, "claude-sonnet-4-6"),
            "should pass the configured model"
        );
    }

    #[test]
    fn trusted_claude_sandbox_uses_the_system_launcher() {
        let coder = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: true,
            model_override: None,
            effort: None,
        };
        let dir = tempfile::tempdir().unwrap();

        let cmd = coder.build_command(dir.path(), true);

        assert_eq!(cmd.get_program(), OsStr::new("/usr/bin/sandbox-exec"));
    }

    #[test]
    fn bare_claude_command_omits_model_when_unset() {
        let coder = BareClaudeCode {
            model_override: None,
            effort: None,
        };
        assert!(
            coder.effective_model().is_none(),
            "effective_model should be None when no model is configured"
        );
    }

    #[test]
    fn autonomous_claude_commands_use_safe_mode() {
        let dir = tempfile::tempdir().unwrap();
        let sandboxed = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
            effort: None,
        };
        let bare = BareClaudeCode {
            model_override: None,
            effort: None,
        };

        assert!(cmd_has_arg(
            &sandboxed.build_command(dir.path(), true),
            "--safe-mode"
        ));
        assert!(cmd_has_arg(
            &bare.build_command(dir.path(), true),
            "--safe-mode"
        ));
    }

    #[test]
    fn interactive_claude_commands_preserve_user_customizations() {
        let dir = tempfile::tempdir().unwrap();
        let sandboxed = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
            effort: None,
        };
        let bare = BareClaudeCode {
            model_override: None,
            effort: None,
        };

        assert!(!cmd_has_arg(
            &sandboxed.build_command(dir.path(), false),
            "--safe-mode"
        ));
        assert!(!cmd_has_arg(
            &bare.build_command(dir.path(), false),
            "--safe-mode"
        ));
    }

    #[test]
    fn codex_command_omits_model_when_unset() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(
            !cmd_has_arg(&cmd, "--model"),
            "codex should not pass --model when no model is configured"
        );
    }

    #[test]
    fn opencode_interactive_command_uses_a_private_server() {
        let coder = OpencodeCode {
            sandbox_profile: Some("/tmp/profile".into()),
            trusted_sandbox: false,
            model_override: None,
        };
        let cmd = coder.build_interactive_command(Path::new("."), "");
        assert!(cmd_has_arg(&cmd, "--standalone"));
        assert!(!cmd_has_arg(&cmd, "--auto"));
    }

    #[test]
    fn opencode_run_command_uses_v2_standalone_and_json() {
        let coder = OpencodeCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: Some("anthropic/claude-sonnet-4-5".to_string()),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd =
            coder.build_run_command(dir.path(), CoderSession::Ephemeral, "SYSTEM", "TASK", true);

        assert_eq!(cmd.get_program(), OsStr::new("opencode"));
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|arg| arg == "run"));
        assert!(args.iter().any(|arg| arg == "--standalone"));
        assert!(args.iter().any(|arg| arg == "--auto"));
        assert!(args.windows(2).any(|pair| pair == ["--agent", "build"]));
        assert!(args.windows(2).any(|pair| pair == ["--format", "json"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--model", "anthropic/claude-sonnet-4-5"])
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("SYSTEM\n\n---\n\nTASK")
        );
        assert!(cmd.get_envs().any(|(key, value)| {
            key == OsStr::new("OPENCODE_DISABLE_AUTOUPDATE") && value == Some(OsStr::new("1"))
        }));
    }

    #[test]
    fn opencode_resume_uses_session_and_continuation_prompt() {
        let coder = OpencodeCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_run_command(
            dir.path(),
            CoderSession::Resume("ses_123"),
            "SYSTEM",
            "TASK",
            true,
        );
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(args.windows(2).any(|pair| pair == ["--session", "ses_123"]));
        assert_eq!(
            args.last().map(String::as_str),
            Some(format!("{OPENCODE_CONTINUATION_PROMPT}\n\nTASK").as_str())
        );
        assert!(!args.iter().any(|arg| arg.contains("SYSTEM")));
    }

    #[test]
    fn opencode_omits_json_format_without_transcript() {
        let coder = OpencodeCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd =
            coder.build_run_command(dir.path(), CoderSession::Ephemeral, "SYSTEM", "TASK", false);
        assert!(!cmd_has_arg(&cmd, "--format"));
    }

    #[test]
    fn opencode_command_omits_model_when_unset() {
        let coder = OpencodeCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
        };
        assert!(
            coder.effective_model().is_none(),
            "OpenCode must fall back to its own configured default model"
        );
        let dir = tempfile::tempdir().unwrap();
        let cmd =
            coder.build_run_command(dir.path(), CoderSession::Ephemeral, "SYSTEM", "TASK", true);
        assert!(
            !cmd_has_arg(&cmd, "--model"),
            "opencode should not pass --model when no model is configured"
        );
    }

    #[test]
    fn opencode_model_requires_a_provider_qualified_global_model() {
        assert_eq!(
            resolve_opencode_model(None, Some("anthropic/claude-sonnet-4-5")).as_deref(),
            Some("anthropic/claude-sonnet-4-5")
        );
        assert_eq!(
            resolve_opencode_model(None, Some("claude-sonnet-4-5")),
            None,
            "an unqualified shared FLUENT_MODEL must not reach OpenCode"
        );
        assert_eq!(
            resolve_opencode_model(Some("openrouter/x"), Some("claude-sonnet-4-5")).as_deref(),
            Some("openrouter/x")
        );
        assert_eq!(
            resolve_opencode_model(Some("  "), Some("claude-sonnet-4-5")),
            None
        );
    }

    #[test]
    fn opencode_model_warns_only_for_an_unqualified_global_model() {
        assert!(opencode_model_warning_is_due(
            None,
            Some("claude-sonnet-4-5")
        ));
        assert!(opencode_model_warning_is_due(Some("  "), Some("claude")));
        assert!(!opencode_model_warning_is_due(
            Some("openrouter/x"),
            Some("claude-sonnet-4-5")
        ));
        assert!(!opencode_model_warning_is_due(
            None,
            Some("anthropic/claude-sonnet-4-5")
        ));
        assert!(!opencode_model_warning_is_due(None, None));
        assert!(!opencode_model_warning_is_due(None, Some("  ")));
    }

    #[test]
    #[serial_test::serial]
    fn opencode_worker_launch_retains_only_its_provider_keys() {
        let _gemini = auth_refresh_tests::ScopedEnv::set("GEMINI_API_KEY", "gemini-test");
        let _codex = auth_refresh_tests::ScopedEnv::set("CODEX_API_KEY", "codex-test");
        let _claude = auth_refresh_tests::ScopedEnv::set("CLAUDE_CODE_OAUTH_TOKEN", "claude-test");
        let dir = tempfile::tempdir().unwrap();
        let opencode = OpencodeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: true,
            model_override: None,
        };
        let claude = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: true,
            model_override: None,
            effort: None,
        };
        let opencode_env = opencode
            .build_run_command(dir.path(), CoderSession::Ephemeral, "SYSTEM", "TASK", true)
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(|v| v.to_os_string())))
            .collect::<Vec<_>>();
        let claude_env = claude
            .build_command(dir.path(), true)
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(|v| v.to_os_string())))
            .collect::<Vec<_>>();

        assert!(
            opencode_env.iter().any(|(key, value)| {
                key == OsStr::new("GEMINI_API_KEY")
                    && value.as_deref() == Some(OsStr::new("gemini-test"))
            }),
            "an OpenCode trusted launch must retain its provider keys"
        );
        for key in ["CODEX_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
            assert!(
                !opencode_env
                    .iter()
                    .any(|(name, value)| name == OsStr::new(key) && value.is_some())
            );
        }
        assert!(
            !claude_env
                .iter()
                .any(|(key, _)| key == OsStr::new("GEMINI_API_KEY")),
            "a Claude trusted launch must not inherit OpenCode provider keys"
        );
    }

    #[test]
    fn opencode_sandbox_wraps_the_run_command() {
        let coder = OpencodeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd =
            coder.build_run_command(dir.path(), CoderSession::Ephemeral, "SYSTEM", "TASK", true);
        assert_eq!(cmd.get_program(), OsStr::new("sandbox-exec"));
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(&args[..3], ["-f", "/tmp/profile", "opencode"]);
        assert_eq!(args.get(3).map(String::as_str), Some("run"));
    }

    #[test]
    fn bare_codex_command_uses_prepared_absolute_executable() {
        let executable = PathBuf::from("/external/codex/bin/codex");
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: executable.clone(),
        };
        let dir = tempfile::tempdir().unwrap();

        let command = coder.build_command(dir.path(), true);

        assert_eq!(command.get_program(), executable);
    }

    #[test]
    fn sandboxed_codex_command_passes_prepared_absolute_executable() {
        let executable = PathBuf::from("/external/codex/bin/codex");
        let coder = CodexCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: executable.clone(),
        };
        let dir = tempfile::tempdir().unwrap();

        let command = coder.build_command(dir.path(), true);

        assert_eq!(command.get_program(), "sandbox-exec");
        assert!(command.get_args().any(|argument| argument == executable));
    }

    #[test]
    fn autonomous_codex_command_isolated_from_user_hooks_config_and_sessions() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: Some("gpt-5".to_string()),
            effort: Some("high".to_string()),
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);

        assert!(cmd_has_arg(&cmd, "exec"));
        assert!(cmd_has_arg(&cmd, "--disable"));
        assert!(cmd_has_arg(&cmd, "hooks"));
        assert!(cmd_has_arg(&cmd, "--ignore-user-config"));
        assert!(cmd_has_arg(&cmd, "--ephemeral"));
        assert!(cmd_has_arg(&cmd, "gpt-5"));
        assert!(cmd_has_arg(&cmd, "model_reasoning_effort=high"));
    }

    #[test]
    fn fresh_writer_codex_command_persists_its_session() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();

        let cmd = coder.build_writer_command(dir.path(), CoderSession::FreshPersistent);

        assert!(cmd_has_arg(&cmd, "exec"));
        assert!(!cmd_has_arg(&cmd, "resume"));
        assert!(!cmd_has_arg(&cmd, "--ephemeral"));
    }

    #[test]
    fn resumed_writer_codex_command_uses_the_recorded_session() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();

        let cmd = coder.build_writer_command(dir.path(), CoderSession::Resume("writer-thread-1"));
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let resume = args.iter().position(|arg| arg == "resume").unwrap();
        assert_eq!(args[resume - 1], "exec");
        assert!(
            args[resume + 1..]
                .iter()
                .any(|arg| arg == "writer-thread-1")
        );
        assert!(
            !args.iter().any(|arg| arg == "--cd"),
            "the resume subcommand does not accept exec's --cd option: {args:?}"
        );
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
        assert!(!args.iter().any(|arg| arg == "--ephemeral"));
    }

    #[test]
    fn resumed_writer_claude_command_uses_the_recorded_session() {
        let coder = BareClaudeCode {
            model_override: None,
            effort: None,
        };
        let dir = tempfile::tempdir().unwrap();

        let cmd = coder.build_writer_command(dir.path(), CoderSession::Resume("writer-session-1"));
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let resume = args.iter().position(|arg| arg == "--resume").unwrap();
        assert_eq!(args[resume + 1], "writer-session-1");
    }

    #[test]
    fn interactive_codex_command_preserves_user_configuration() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), false);

        assert!(!cmd_has_arg(&cmd, "--ignore-user-config"));
        assert!(!cmd_has_arg(&cmd, "--ephemeral"));
        assert!(!cmd_has_arg(&cmd, "hooks"));
        assert!(cmd_has_arg(
            &cmd,
            "--dangerously-bypass-approvals-and-sandbox"
        ));
        assert!(cmd_has_arg(
            &coder.build_command(dir.path(), true),
            "--dangerously-bypass-approvals-and-sandbox"
        ));
    }

    #[test]
    fn codex_command_passes_model_when_set() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: Some("gpt-4o".to_string()),
            effort: None,
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(
            cmd_has_arg(&cmd, "--model"),
            "codex should pass --model when model is configured"
        );
        assert!(
            cmd_has_arg(&cmd, "gpt-4o"),
            "codex should pass the configured model"
        );
    }

    #[test]
    fn claude_effort_passed_when_set() {
        let coder = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
            effort: Some("high".to_string()),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(cmd_has_arg(&cmd, "--effort"), "should pass --effort flag");
        assert!(cmd_has_arg(&cmd, "high"), "should pass effort value");
    }

    #[test]
    fn claude_effort_omitted_when_unset() {
        let coder = SandboxedClaudeCode {
            sandbox_profile: Some("/tmp/profile".to_string()),
            trusted_sandbox: false,
            model_override: None,
            effort: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(
            !cmd_has_arg(&cmd, "--effort"),
            "should not pass --effort when unset"
        );
    }

    #[test]
    fn codex_effort_passed_as_config_flag() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: Some("medium".to_string()),
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        assert!(
            cmd_has_arg(&cmd, "model_reasoning_effort=medium"),
            "codex should pass effort via -c flag"
        );
    }

    #[test]
    fn codex_effort_omitted_when_unset() {
        let coder = CodexCode {
            sandbox_profile: None,
            trusted_sandbox: false,
            model_override: None,
            effort: None,
            executable: PathBuf::from("codex"),
        };
        let dir = tempfile::tempdir().unwrap();
        let cmd = coder.build_command(dir.path(), true);
        let args: Vec<_> = cmd.get_args().collect();
        let has_effort = args
            .iter()
            .any(|a| a.to_string_lossy().contains("model_reasoning_effort"));
        assert!(!has_effort, "codex should not pass effort when unset");
    }
}

#[cfg(test)]
mod auth_refresh_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    pub(super) struct ScopedEnv {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ScopedEnv {
        pub(super) fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: this serial test restores the process environment on drop.
            unsafe { std::env::set_var(key, value) };
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            // SAFETY: restore the value this test observed before mutating it.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn make_401_script(counter_path: &Path, succeed_on_call: Option<u32>) -> String {
        let counter = counter_path.display();
        let success_check = match succeed_on_call {
            Some(n) => format!(r#"if [ "$count" -ge {n} ]; then exit 0; fi"#),
            None => String::new(),
        };
        format!(
            r#"count=0
if [ -f "{counter}" ]; then count=$(cat "{counter}"); fi
count=$((count + 1))
printf '%s' "$count" > "{counter}"
{success_check}
echo '{{"type":"result","api_error_status":401,"request_id":"req-test"}}'
exit 1"#
        )
    }

    #[test]
    #[serial_test::serial]
    fn rate_limit_retry_helper_exhausts_every_provider_launch() {
        let _jitter = ScopedEnv::set("FLUENT_RATE_LIMIT_JITTER_MAX_SECONDS", "0");
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("launches");
        let script = format!(
            "count=0; [ -f '{0}' ] && count=$(cat '{0}'); count=$((count + 1)); \\
             printf '%s' \"$count\" > '{0}'; \\
             printf '%s\\n' '{{\"type\":\"error\",\"code\":\"rate_limit\",\"retry_after\":0}}'; \\
             exit 1",
            counter.display()
        );

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
        );

        let error = result.unwrap_err();
        let exhausted = error
            .downcast_ref::<RateLimitExhaustedError>()
            .expect("rate-limit exhaustion remains typed");
        assert_eq!(exhausted.exit_code(), 1);
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap(),
            (RATE_LIMIT_MAX_RETRIES + 1).to_string(),
            "the real capture-and-retry helper launches the provider through its full bounded budget"
        );
        for phase in 0..RATE_LIMIT_MAX_RETRIES {
            assert!(
                transcript
                    .with_file_name(format!("transcript.{phase}.jsonl"))
                    .is_file(),
                "retry phase {phase} must be preserved before the next launch"
            );
        }
        let timing = read_provider_retry_timing(&provider_timing_path(&transcript))
            .expect("outer rate-limit waits persist provider timing");
        assert_eq!(timing.retry_count, u64::from(RATE_LIMIT_MAX_RETRIES));
        assert_eq!(timing.resume_at_ms, None);
    }

    #[test]
    fn retry_phase_preserves_pump_provider_timing() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(&transcript, "phase zero body\n").unwrap();
        let status = crate::transcript_pump::PumpStatus {
            schema_version: crate::transcript_pump::PUMP_STATUS_SCHEMA_VERSION,
            state: crate::transcript_pump::PumpState::Complete,
            started_at_ms: 100,
            updated_at_ms: 900,
            bytes: 16,
            records: 2,
            dropped_console: 2,
            provider_timing: crate::transcript_pump::ProviderTimingDiagnostics {
                retry_count: 2,
                wait_ms: 700,
                waiting_since_ms: None,
                resume_at_ms: None,
            },
            provider_liveness: Default::default(),
            error: None,
            periodic_error: None,
            transport: Default::default(),
        };
        std::fs::write(
            crate::transcript_pump::status_path_for(&transcript),
            serde_json::to_vec_pretty(&status).unwrap(),
        )
        .unwrap();
        let mut phase = 0;

        prepare_transcript_retry_phase(Some(&transcript), &mut phase).unwrap();
        absorb_pump_provider_timing(&transcript, 0).unwrap();

        let timing = read_provider_retry_timing(&provider_timing_path(&transcript)).unwrap();
        assert_eq!(timing.retry_count, 2);
        assert_eq!(timing.wait_ms, 700);
        assert_eq!(timing.absorbed_through_phase, Some(0));
        assert_eq!(phase, 1);
    }

    #[test]
    fn capture_config_is_stable_across_retry_phases() {
        // B8: one immutable resolved config is retained across a launch's auth-refresh
        // retry phase — the same distinctive value flows into every attempt, never
        // re-resolved (which a concurrent launch could once perturb).
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let capture = TranscriptCapture::with_config(
            &transcript,
            crate::transcript_pump::TranscriptPumpConfig {
                console_preview_limit: 4321,
                ..Default::default()
            },
        );

        let seen: Arc<Mutex<Vec<crate::transcript_pump::TranscriptPumpConfig>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_run = Arc::clone(&seen);
        // 401 on the first call, success on the second.
        let script = make_401_script(&counter, Some(2));
        let run_fn = move |cmd: Command,
                           tf: Option<&Path>,
                           cfg: &crate::transcript_pump::TranscriptPumpConfig|
              -> Result<i32> {
            seen_run.lock().unwrap().push(cfg.clone());
            run_with_transcript(cmd, tf, cfg)
        };

        let result = run_with_transcript_retrying_using(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &capture.config,
            &|_, _| {},
            &|| Ok(()),
            &run_fn,
        );
        assert_eq!(result.unwrap(), 0, "the retry recovers");

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "the original attempt plus one auth-refresh retry"
        );
        assert_eq!(
            seen[0], seen[1],
            "the same resolved config flows into every retry phase"
        );
        assert_eq!(
            seen[0].console_preview_limit, 4321,
            "the distinctive resolved config is retained, not re-resolved to defaults"
        );
    }

    #[test]
    fn coder_retries_once_after_credential_refresh_on_401() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, None);

        let refresh_count = Arc::new(Mutex::new(0u32));
        let refresh_clone = Arc::clone(&refresh_count);
        let refresh = move || {
            *refresh_clone.lock().unwrap() += 1;
            Ok(())
        };

        let _ = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &refresh,
        );

        let count: u32 = std::fs::read_to_string(&counter)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            count, 2,
            "should invoke command exactly twice (original + one retry)"
        );
        assert_eq!(
            *refresh_count.lock().unwrap(),
            1,
            "should invoke refresh exactly once"
        );
    }

    #[test]
    fn coder_retries_once_then_surfaces_structured_login_failure() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = format!(
            "count=0; [ -f '{0}' ] && count=$(cat '{0}'); count=$((count + 1)); \
             printf '%s' \"$count\" > '{0}'; \
             printf '%s\\n' '{{\"type\":\"assistant\",\"error\":\"authentication_failed\"}}' \
             '{{\"type\":\"result\",\"is_error\":true,\"api_error_status\":null}}'; \
             exit 1",
            counter.display()
        );

        let refresh_count = Arc::new(Mutex::new(0u32));
        let refresh_clone = Arc::clone(&refresh_count);
        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &move || {
                *refresh_clone.lock().unwrap() += 1;
                Ok(())
            },
        );

        assert!(matches!(
            result
                .unwrap_err()
                .downcast_ref::<crate::claude_auth::AuthError>(),
            Some(crate::claude_auth::AuthError::NotLoggedIn)
        ));
        assert_eq!(std::fs::read_to_string(counter).unwrap(), "2");
        assert_eq!(*refresh_count.lock().unwrap(), 1);
    }

    #[test]
    fn coder_succeeds_on_retry_when_refresh_fixes_auth() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, Some(2));

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
        );

        assert_eq!(result.unwrap(), 0, "should succeed after retry");
    }

    #[test]
    fn failed_refresh_probe_stops_the_auth_retry() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, Some(2));

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| {
                Err(crate::claude_auth::AuthError::RefreshFailed {
                    failure: crate::claude_diagnostics::ClaudeProbeFailure::new(
                        crate::claude_diagnostics::ClaudeProbeFailureKind::Timeout,
                        "refresh timeout",
                    ),
                })
            },
        );

        assert!(matches!(
            result
                .unwrap_err()
                .downcast_ref::<crate::claude_auth::AuthError>(),
            Some(crate::claude_auth::AuthError::RefreshFailed { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(counter).unwrap().lines().count(),
            1,
            "a failed refresh must not consume a second coder phase"
        );
    }

    #[test]
    fn coder_surfaces_auth_error_when_refresh_does_not_help() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, None);

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
        );

        let err = result.unwrap_err();
        assert!(
            err.downcast_ref::<crate::claude_auth::AuthError>()
                .is_some(),
            "should return AuthError, got: {err}"
        );
    }

    #[test]
    fn phase_transcript_path_inserts_phase_before_extension() {
        let base = Path::new("/tmp/learner/transcript.jsonl");
        assert_eq!(
            phase_transcript_path(base, 0),
            Path::new("/tmp/learner/transcript.0.jsonl")
        );
        assert_eq!(
            phase_transcript_path(base, 3),
            Path::new("/tmp/learner/transcript.3.jsonl")
        );
        let no_ext = Path::new("/tmp/learner/transcript");
        assert_eq!(
            phase_transcript_path(no_ext, 1),
            Path::new("/tmp/learner/transcript.1")
        );
    }

    #[test]
    fn auth_refresh_preserves_prior_transcript_phase() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        // First call emits a session-ending 401; the refreshed retry exits 0
        // with no output, truncating the live transcript.
        let script = make_401_script(&counter, Some(2));

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
        );
        assert_eq!(result.unwrap(), 0, "should recover after refresh");

        // The recovering run truncates the live transcript, but the
        // session-ending 401 stays captured in an immutable per-phase sibling.
        let preserved = dir.path().join("transcript.0.jsonl");
        assert!(
            preserved.exists(),
            "the pre-refresh transcript phase must be preserved"
        );
        let body = std::fs::read_to_string(&preserved).unwrap();
        assert!(
            body.contains("\"api_error_status\":401"),
            "the preserved phase must capture the session-ending 401: {body}"
        );
    }

    #[test]
    fn preserve_transcript_phase_refuses_to_overwrite_an_existing_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(&transcript, "live phase\n").unwrap();
        // A per-phase sibling already occupies phase 0's slot.
        let occupied = dir.path().join("transcript.0.jsonl");
        std::fs::write(&occupied, "earlier immutable record\n").unwrap();

        let mut phase = 0;
        let err = preserve_transcript_phase(Some(&transcript), &mut phase)
            .expect_err("create-new must refuse to overwrite an existing artifact");
        assert!(
            err.to_string().contains("preserve transcript phase"),
            "the failure must surface, not pass silently: {err}"
        );
        assert_eq!(phase, 0, "a failed preservation must not advance the phase");
        assert_eq!(
            std::fs::read_to_string(&occupied).unwrap(),
            "earlier immutable record\n",
            "the earlier immutable record must be left intact"
        );
    }

    #[test]
    fn next_transcript_phase_continues_past_existing_siblings() {
        // On resume the phase counter must continue past preserved evidence, not
        // restart at 0 and collide with an existing `.N.jsonl` sibling.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");

        // No siblings yet.
        assert_eq!(next_transcript_phase(Some(&transcript)), 0);

        std::fs::write(dir.path().join("transcript.0.jsonl"), "p0\n").unwrap();
        std::fs::write(dir.path().join("transcript.1.jsonl"), "p1\n").unwrap();
        // The live transcript and adjacent status file must be ignored.
        std::fs::write(&transcript, "live\n").unwrap();
        std::fs::write(dir.path().join("transcript-pump.json"), "{}").unwrap();

        assert_eq!(
            next_transcript_phase(Some(&transcript)),
            2,
            "the next phase must be one past the highest preserved sibling"
        );
    }

    #[test]
    fn resumed_retry_preserves_a_new_phase_without_collision() {
        // With phases 0 and 1 already preserved, a resumed retry that hits a 401
        // must preserve the live transcript as phase 2 rather than colliding.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(dir.path().join("transcript.0.jsonl"), "earlier 0\n").unwrap();
        std::fs::write(dir.path().join("transcript.1.jsonl"), "earlier 1\n").unwrap();

        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, Some(2));
        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
        );

        assert_eq!(result.unwrap(), 0, "should recover after refresh");
        assert!(
            dir.path().join("transcript.2.jsonl").exists(),
            "the resumed retry must preserve a fresh phase 2 sibling"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("transcript.0.jsonl")).unwrap(),
            "earlier 0\n",
            "preserved evidence from a prior run must be untouched"
        );
    }

    #[test]
    fn preserve_transcript_phase_copies_live_bytes_and_advances() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(&transcript, "phase zero body\n").unwrap();

        let mut phase = 0;
        preserve_transcript_phase(Some(&transcript), &mut phase).unwrap();
        assert_eq!(phase, 1, "a successful preservation advances the phase");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("transcript.0.jsonl")).unwrap(),
            "phase zero body\n"
        );

        // The next phase writes a distinct immutable sibling.
        std::fs::write(&transcript, "phase one body\n").unwrap();
        preserve_transcript_phase(Some(&transcript), &mut phase).unwrap();
        assert_eq!(phase, 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("transcript.1.jsonl")).unwrap(),
            "phase one body\n"
        );
    }

    #[test]
    fn phase_preservation_failure_surfaces_as_a_transcript_pump_error() {
        // A 401 refresh preserves the prior transcript phase before replacing it.
        // When that preservation fails — here phase 0's immutable sibling slot is
        // already occupied — the retry path must surface a typed transcript-pump
        // infrastructure error, not an ordinary coder error. The classifier then
        // keeps it out of the generic retry budget, so a coder is never relaunched
        // after possible side effects.
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        // Occupy phase 0's slot with a directory: it is not a regular file, so
        // phase derivation ignores it and still targets phase 0, where
        // create-new then fails — exercising the typed phase-preservation error.
        std::fs::create_dir(dir.path().join("transcript.0.jsonl")).unwrap();

        let script = "echo '{\"type\":\"result\",\"api_error_status\":401,\"request_id\":\"req-test\"}'; exit 1";
        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &|| Ok(()),
        );

        let err = result.expect_err("a failed phase preservation must surface as an error");
        assert!(
            err.downcast_ref::<crate::transcript_pump::TranscriptPumpError>()
                .is_some(),
            "phase-preservation failure must be a typed transcript-pump error: {err:#}"
        );
    }

    #[test]
    fn recovered_after_refresh_posts_notification() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, Some(2));

        let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let notify = move |title: &str, body: &str| {
            calls_clone
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
        };

        let refresh_count = Arc::new(Mutex::new(0u32));
        let refresh_clone = Arc::clone(&refresh_count);
        let refresh = move || {
            *refresh_clone.lock().unwrap() += 1;
            Ok(())
        };

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &notify,
            &refresh,
        );

        assert_eq!(result.unwrap(), 0);
        let notifications = calls.lock().unwrap();
        assert_eq!(
            notifications.len(),
            1,
            "should post exactly one notification"
        );
        assert_eq!(notifications[0].0, "Fluent");
        assert!(
            notifications[0].1.contains("credential refresh"),
            "notification should mention credential refresh: {}",
            notifications[0].1
        );
        assert_eq!(
            *refresh_count.lock().unwrap(),
            1,
            "should invoke refresh exactly once"
        );
    }

    /// Exercise the real credential-refresh path end-to-end.
    /// Requires a valid Anthropic session; run with:
    ///   cargo nextest run --run-ignored -E 'test(real_credential_refresh)'
    #[test]
    #[ignore]
    fn real_credential_refresh_through_retry_path() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let counter = dir.path().join("counter");
        let script = make_401_script(&counter, Some(2));

        let result = run_with_transcript_retrying(
            move || {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                cmd
            },
            Some(&transcript),
            &crate::transcript_pump::TranscriptPumpConfig::default(),
            &|_, _| {},
            &real_credential_refresh,
        );

        assert_eq!(result.unwrap(), 0, "should succeed after real refresh");
    }
}
