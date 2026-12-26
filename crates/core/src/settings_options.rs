use std::borrow::Cow;
use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::config::endpoint_host;
use crate::{AgentCli, AppConfig};

/// A selectable option presented in inline cycling and the option picker modal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChoice {
    pub value: Cow<'static, str>,
    pub label: Cow<'static, str>,
}

impl OptionChoice {
    pub const fn static_choice(value: &'static str, label: &'static str) -> Self {
        Self {
            value: Cow::Borrowed(value),
            label: Cow::Borrowed(label),
        }
    }

    pub fn owned(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: Cow::Owned(value.into()),
            label: Cow::Owned(label.into()),
        }
    }
}

pub const AGY_AGENT_MODEL_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("", "(auto / CLI default)"),
    OptionChoice::static_choice(
        "gemini-pro-orchestrator-neon",
        "gemini-pro-orchestrator-neon",
    ),
    OptionChoice::static_choice("gemini-pro-orchestrator", "gemini-pro-orchestrator"),
    OptionChoice::static_choice("gemini-4-neon-high", "gemini-4-neon-high"),
    OptionChoice::static_choice("gemini-4-neon-medium", "gemini-4-neon-medium"),
    OptionChoice::static_choice("gemini-helium-medium", "gemini-helium-medium"),
    OptionChoice::static_choice("gemini-4-carbon-high", "gemini-4-carbon-high"),
];

pub const OMP_AGENT_MODEL_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("", "(auto / CLI default)"),
    OptionChoice::static_choice(
        "anthropic/claude-sonnet-5-5",
        "anthropic/claude-sonnet-5-5",
    ),
    OptionChoice::static_choice("anthropic/claude-opus-5-5", "anthropic/claude-opus-5-5"),
];

pub const ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("default", "default (ElevenLabs default)"),
    OptionChoice::static_choice("brian", "brian"),
    OptionChoice::static_choice("rachel", "rachel"),
    OptionChoice::static_choice("aria", "aria"),
    OptionChoice::static_choice("sarah", "sarah"),
    OptionChoice::static_choice("adam", "adam"),
    OptionChoice::static_choice("roger", "roger"),
    OptionChoice::static_choice("charlie", "charlie"),
    OptionChoice::static_choice("george", "george"),
    OptionChoice::static_choice("alice", "alice"),
    OptionChoice::static_choice("lily", "lily"),
    OptionChoice::static_choice("daniel", "daniel"),
    OptionChoice::static_choice("jessica", "jessica"),
];

pub const OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("gpt-realtime", "gpt-realtime (default)"),
    OptionChoice::static_choice("gpt-realtime-mini", "gpt-realtime-mini"),
    OptionChoice::static_choice("gpt-4o-realtime-preview", "gpt-4o-realtime-preview"),
    OptionChoice::static_choice(
        "gpt-4o-mini-realtime-preview",
        "gpt-4o-mini-realtime-preview",
    ),
];

pub const OPENAI_SUMMARIZER_MODEL_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("gpt-4.1-mini", "gpt-4.1-mini"),
    OptionChoice::static_choice("gpt-4.1-nano", "gpt-4.1-nano"),
    OptionChoice::static_choice("gpt-4o-mini", "gpt-4o-mini"),
];

pub const GEMINI_LIVE_MODEL_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("gemini-live-1", "gemini-live-1 (default)"),
    OptionChoice::static_choice(
        "gemini-2.5-flash-native-audio-preview-12-2025",
        "gemini-2.5-flash-native-audio-preview-12-2025",
    ),
    OptionChoice::static_choice(
        "gemini-2.5-flash-preview-native-audio-dialog",
        "gemini-2.5-flash-preview-native-audio-dialog",
    ),
    OptionChoice::static_choice("gemini-2.0-flash-live-001", "gemini-2.0-flash-live-001"),
];

pub const GEMINI_SUMMARIZER_MODEL_FALLBACK_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("gemini-3.5-flash-lite", "gemini-3.5-flash-lite (default)"),
    OptionChoice::static_choice("gemini-2.5-flash-lite", "gemini-2.5-flash-lite"),
    OptionChoice::static_choice("gemini-2.5-flash", "gemini-2.5-flash"),
];

pub const GEMINI_API_BASE_URL_OPTIONS: &[OptionChoice] = &[OptionChoice::static_choice(
    "https://generativelanguage.googleapis.com",
    "https://generativelanguage.googleapis.com (default)",
)];

/// Serializable catalog of settings option lists populated from static fallbacks
/// and optionally refreshed via dynamic CLI / HTTP discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsOptionCatalog {
    pub agy_models: Vec<OptionChoice>,
    pub omp_models: Vec<OptionChoice>,
    pub elevenlabs_voices: Vec<OptionChoice>,
    pub openai_realtime_models: Vec<OptionChoice>,
    pub openai_summarizer_models: Vec<OptionChoice>,
    pub gemini_live_models: Vec<OptionChoice>,
    pub gemini_summarizer_models: Vec<OptionChoice>,
}

impl Default for SettingsOptionCatalog {
    fn default() -> Self {
        Self::static_defaults()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SummarizerBackend {
    Gemini,
    Openai,
    Custom,
}

fn classify_summarizer_backend(api_url: &str) -> SummarizerBackend {
    match endpoint_host(api_url) {
        Some(host) if host.eq_ignore_ascii_case("generativelanguage.googleapis.com") => {
            SummarizerBackend::Gemini
        }
        Some(host) if host.eq_ignore_ascii_case("api.openai.com") => SummarizerBackend::Openai,
        _ => SummarizerBackend::Custom,
    }
}

fn push_unique_choice(
    out: &mut Vec<OptionChoice>,
    seen: &mut HashSet<String>,
    raw_id: &str,
    raw_label: &str,
) {
    let id = raw_id.trim();
    if id.is_empty() || !seen.insert(id.to_string()) {
        return;
    }
    let label_part = raw_label.trim();
    let label = if !label_part.is_empty() && label_part != id {
        format!("{id} ({label_part})")
    } else {
        id.to_string()
    };
    out.push(OptionChoice::owned(id.to_string(), label));
}

impl SettingsOptionCatalog {
    pub fn static_defaults() -> Self {
        Self {
            agy_models: AGY_AGENT_MODEL_FALLBACK_OPTIONS.to_vec(),
            omp_models: OMP_AGENT_MODEL_FALLBACK_OPTIONS.to_vec(),
            elevenlabs_voices: ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS.to_vec(),
            openai_realtime_models: OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS.to_vec(),
            openai_summarizer_models: OPENAI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec(),
            gemini_live_models: GEMINI_LIVE_MODEL_FALLBACK_OPTIONS.to_vec(),
            gemini_summarizer_models: GEMINI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec(),
        }
    }

    pub fn agent_models_for(&self, cli: AgentCli) -> &[OptionChoice] {
        match cli {
            AgentCli::Agy => &self.agy_models,
            AgentCli::Omp => &self.omp_models,
        }
    }

    pub fn summarizer_models_for(&self, api_url: &str) -> Vec<OptionChoice> {
        match classify_summarizer_backend(api_url) {
            SummarizerBackend::Gemini => self.gemini_summarizer_models.clone(),
            SummarizerBackend::Openai => self.openai_summarizer_models.clone(),
            SummarizerBackend::Custom => {
                let mut combined = GEMINI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec();
                combined.extend_from_slice(OPENAI_SUMMARIZER_MODEL_FALLBACK_OPTIONS);
                combined
            }
        }
    }
}

/// Configurable endpoints, executables, and timeout for dynamic settings option discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDiscoveryOptions {
    pub timeout: Duration,
    pub agy_bin: String,
    pub omp_bin: String,
    pub openai_api_base_url: String,
    pub elevenlabs_api_base_url_override: Option<String>,
    pub gemini_api_base_url_override: Option<String>,
}

impl Default for SettingsDiscoveryOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(3),
            agy_bin: "agy".to_string(),
            omp_bin: "omp".to_string(),
            openai_api_base_url: "https://api.openai.com".to_string(),
            elevenlabs_api_base_url_override: None,
            gemini_api_base_url_override: None,
        }
    }
}

/// Runs dynamic discovery against all configured CLIs and provider APIs using default options.
pub async fn discover_settings_options(config: &AppConfig) -> SettingsOptionCatalog {
    discover_settings_options_with(config, &SettingsDiscoveryOptions::default()).await
}

/// Runs dynamic discovery concurrently across all five sources, falling back independently
/// to curated static presets whenever a key is absent, a CLI is missing, or a call fails/times out.
pub async fn discover_settings_options_with(
    config: &AppConfig,
    opts: &SettingsDiscoveryOptions,
) -> SettingsOptionCatalog {
    let client = reqwest::Client::builder().timeout(opts.timeout).build().ok();

    let summarizer_backend = classify_summarizer_backend(&config.summarizer_api_url);
    let summarizer_key = clean_opt(config.summarizer_api_key.as_deref());

    let elevenlabs_key = clean_opt(config.elevenlabs_api_key.as_deref());
    let openai_key = clean_opt(config.openai_api_key.as_deref())
        .or_else(|| (summarizer_backend == SummarizerBackend::Openai).then_some(summarizer_key).flatten());
    let gemini_key = clean_opt(config.gemini_api_key.as_deref())
        .or_else(|| (summarizer_backend == SummarizerBackend::Gemini).then_some(summarizer_key).flatten());

    let el_base = opts
        .elevenlabs_api_base_url_override
        .as_deref()
        .unwrap_or(&config.elevenlabs_api_base_url)
        .trim_end_matches('/');
    let oa_base = opts.openai_api_base_url.trim_end_matches('/');
    let gem_base = opts
        .gemini_api_base_url_override
        .as_deref()
        .unwrap_or(&config.gemini_api_base_url)
        .trim_end_matches('/');

    let (agy_models, omp_models, elevenlabs_voices, openai_models, gemini_models) = tokio::join!(
        discover_agy_models(&opts.agy_bin, opts.timeout),
        discover_omp_models(&opts.omp_bin, opts.timeout),
        discover_elevenlabs_voices(client.as_ref(), el_base, elevenlabs_key, opts.timeout),
        discover_openai_models(client.as_ref(), oa_base, openai_key, opts.timeout),
        discover_gemini_models(client.as_ref(), gem_base, gemini_key, opts.timeout),
    );

    let (openai_realtime_models, openai_summarizer_models) = openai_models;
    let (gemini_live_models, gemini_summarizer_models) = gemini_models;

    SettingsOptionCatalog {
        agy_models,
        omp_models,
        elevenlabs_voices,
        openai_realtime_models,
        openai_summarizer_models,
        gemini_live_models,
        gemini_summarizer_models,
    }
}

fn clean_opt(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

async fn run_cli_stdout(bin: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, cmd.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

async fn discover_agy_models(bin: &str, timeout: Duration) -> Vec<OptionChoice> {
    let Some(stdout) = run_cli_stdout(bin, &["models"], timeout).await else {
        return AGY_AGENT_MODEL_FALLBACK_OPTIONS.to_vec();
    };
    let parsed = parse_agy_models(&stdout);
    if parsed.len() <= 1 {
        AGY_AGENT_MODEL_FALLBACK_OPTIONS.to_vec()
    } else {
        parsed
    }
}

fn parse_agy_models(stdout: &str) -> Vec<OptionChoice> {
    let mut out = vec![OptionChoice::static_choice("", "(auto / CLI default)")];
    let mut seen = HashSet::new();
    for line in stdout.lines() {
        let Some((raw_id, raw_label)) = line.split_once('\t') else {
            continue;
        };
        push_unique_choice(&mut out, &mut seen, raw_id, raw_label);
    }
    out
}

#[derive(Deserialize)]
struct OmpModelsResponse {
    models: Vec<OmpModelEntry>,
}

#[derive(Deserialize)]
struct OmpModelEntry {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    selector: String,
    #[serde(default)]
    name: String,
}

async fn discover_omp_models(bin: &str, timeout: Duration) -> Vec<OptionChoice> {
    let Some(stdout) = run_cli_stdout(bin, &["models", "--json"], timeout).await else {
        return OMP_AGENT_MODEL_FALLBACK_OPTIONS.to_vec();
    };
    let parsed = parse_omp_models(&stdout);
    if parsed.len() <= 1 {
        OMP_AGENT_MODEL_FALLBACK_OPTIONS.to_vec()
    } else {
        parsed
    }
}

fn parse_omp_models(stdout: &str) -> Vec<OptionChoice> {
    let Ok(resp) = serde_json::from_str::<OmpModelsResponse>(stdout) else {
        return Vec::new();
    };
    let mut out = vec![OptionChoice::static_choice("", "(auto / CLI default)")];
    let mut seen = HashSet::new();
    for entry in resp.models {
        if entry.provider.trim().eq_ignore_ascii_case("openrouter") {
            continue;
        }
        push_unique_choice(&mut out, &mut seen, &entry.selector, &entry.name);
    }
    out
}

#[derive(Deserialize)]
struct ElevenLabsVoicesResponse {
    voices: Vec<ElevenLabsVoiceEntry>,
}

#[derive(Deserialize)]
struct ElevenLabsVoiceEntry {
    #[serde(default)]
    voice_id: String,
    #[serde(default)]
    name: String,
}

async fn discover_elevenlabs_voices(
    client: Option<&reqwest::Client>,
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Vec<OptionChoice> {
    let (Some(client), Some(key)) = (client, api_key) else {
        return ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS.to_vec();
    };
    let url = format!("{base_url}/v1/voices");
    let fut = async {
        let resp = client
            .get(&url)
            .header("xi-api-key", key)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<ElevenLabsVoicesResponse>().await.ok()
    };
    let Some(body) = tokio::time::timeout(timeout, fut).await.ok().flatten() else {
        return ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS.to_vec();
    };
    let mut out = vec![OptionChoice::static_choice(
        "default",
        "default (ElevenLabs default)",
    )];
    let mut seen = HashSet::from(["default".to_string()]);
    for voice in body.voices {
        let voice_id = voice.voice_id.trim();
        let name = voice.name.trim();
        let value = if !voice_id.is_empty() {
            voice_id
        } else if !name.is_empty() {
            name
        } else {
            continue;
        };
        if !seen.insert(value.to_string()) {
            continue;
        }
        let label = if !name.is_empty() && !voice_id.is_empty() && name != voice_id {
            format!("{name} ({voice_id})")
        } else {
            value.to_string()
        };
        out.push(OptionChoice::owned(value.to_string(), label));
    }
    if out.len() <= 1 {
        ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS.to_vec()
    } else {
        out
    }
}

#[derive(Deserialize)]
struct OpenAiModelsResponse {
    data: Vec<OpenAiModelEntry>,
}

#[derive(Deserialize)]
struct OpenAiModelEntry {
    #[serde(default)]
    id: String,
}

async fn discover_openai_models(
    client: Option<&reqwest::Client>,
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> (Vec<OptionChoice>, Vec<OptionChoice>) {
    let fallback = || {
        (
            OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS.to_vec(),
            OPENAI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec(),
        )
    };
    let (Some(client), Some(key)) = (client, api_key) else {
        return fallback();
    };
    let url = format!("{base_url}/v1/models");
    let fut = async {
        let resp = client.get(&url).bearer_auth(key).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<OpenAiModelsResponse>().await.ok()
    };
    let Some(body) = tokio::time::timeout(timeout, fut).await.ok().flatten() else {
        return fallback();
    };
    let mut ids: Vec<String> = body
        .data
        .into_iter()
        .map(|e| e.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();

    let mut realtime = Vec::new();
    let mut summarizer = Vec::new();
    for id in ids {
        let lower = id.to_ascii_lowercase();
        if lower.contains("realtime") {
            realtime.push(OptionChoice::owned(id.clone(), id));
        } else if (lower.starts_with("gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4"))
            && !lower.contains("audio")
            && !lower.contains("tts")
            && !lower.contains("whisper")
            && !lower.contains("embedding")
            && !lower.contains("image")
        {
            summarizer.push(OptionChoice::owned(id.clone(), id));
        }
    }

    if realtime.is_empty() {
        realtime = OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS.to_vec();
    }
    if summarizer.is_empty() {
        summarizer = OPENAI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec();
    }
    (realtime, summarizer)
}

#[derive(Deserialize)]
struct GeminiModelsResponse {
    models: Vec<GeminiModelEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

async fn discover_gemini_models(
    client: Option<&reqwest::Client>,
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> (Vec<OptionChoice>, Vec<OptionChoice>) {
    let fallback = || {
        (
            GEMINI_LIVE_MODEL_FALLBACK_OPTIONS.to_vec(),
            GEMINI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec(),
        )
    };
    let (Some(client), Some(key)) = (client, api_key) else {
        return fallback();
    };
    let url = format!("{base_url}/v1beta/models");
    let fut = async {
        let resp = client.get(&url).query(&[("key", key)]).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<GeminiModelsResponse>().await.ok()
    };
    let Some(body) = tokio::time::timeout(timeout, fut).await.ok().flatten() else {
        return fallback();
    };

    let mut seen_live = HashSet::new();
    let mut seen_sum = HashSet::new();
    let mut live = Vec::new();
    let mut summarizer = Vec::new();

    for entry in body.models {
        let id = entry
            .name
            .trim()
            .strip_prefix("models/")
            .unwrap_or(entry.name.trim());
        if id.is_empty() {
            continue;
        }
        let display = entry.display_name.trim();
        let label = if !display.is_empty() && display != id {
            format!("{id} ({display})")
        } else {
            id.to_string()
        };
        let is_live = entry
            .supported_generation_methods
            .iter()
            .any(|m| m == "bidiGenerateContent");
        let is_gen = entry
            .supported_generation_methods
            .iter()
            .any(|m| m == "generateContent");
        if is_live && seen_live.insert(id.to_string()) {
            live.push(OptionChoice::owned(id.to_string(), label.clone()));
        }
        if is_gen && seen_sum.insert(id.to_string()) {
            summarizer.push(OptionChoice::owned(id.to_string(), label));
        }
    }

    summarizer.sort_by_key(|choice| {
        let lower = choice.value.to_ascii_lowercase();
        let has_flash = lower.contains("flash");
        let has_lite = lower.contains("lite");
        match (has_flash, has_lite) {
            (true, true) => 0u8,
            (true, false) => 1u8,
            (false, true) => 2u8,
            (false, false) => 3u8,
        }
    });

    if live.is_empty() {
        live = GEMINI_LIVE_MODEL_FALLBACK_OPTIONS.to_vec();
    }
    if summarizer.is_empty() {
        summarizer = GEMINI_SUMMARIZER_MODEL_FALLBACK_OPTIONS.to_vec();
    }
    (live, summarizer)
}
