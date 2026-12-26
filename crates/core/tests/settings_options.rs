use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hypersession_core::{
    AgentCli, AppConfig, OptionChoice, SettingsDiscoveryOptions, SettingsOptionCatalog,
    discover_settings_options_with,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_http_server(
    status: u16,
    body: &'static str,
    delay: Duration,
) -> (String, Arc<AtomicUsize>, Arc<tokio::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let hits_clone = hits.clone();
    let reqs_clone = requests.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let reqs_inner = reqs_clone.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                reqs_inner.lock().await.push(req);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let reason = if status == 200 { "OK" } else { "ERROR" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), hits, requests)
}

fn write_stub_script(dir: &tempfile::TempDir, name: &str, body: &str) -> String {
    let path = dir.path().join(name);
    let content = format!("#!/bin/sh\n{body}\n");
    std::fs::write(&path, content).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path.to_string_lossy().to_string()
}

fn base_config() -> AppConfig {
    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/s.db"), PathBuf::from("/tmp/s.sock"));
    cfg.elevenlabs_api_key = None;
    cfg.openai_api_key = None;
    cfg.gemini_api_key = None;
    cfg.summarizer_api_key = None;
    cfg
}

#[test]
fn static_catalog_filters_agent_and_summarizer_models_by_context() {
    let catalog = SettingsOptionCatalog::default();

    let agy = catalog.agent_models_for(AgentCli::Agy);
    assert_eq!(agy[0].value, "");
    assert!(agy.iter().any(|c| c.value == "gemini-pro-orchestrator-neon"));
    assert!(!agy.iter().any(|c| c.value.starts_with("anthropic/")));

    let omp = catalog.agent_models_for(AgentCli::Omp);
    assert_eq!(omp[0].value, "");
    assert!(omp.iter().any(|c| c.value == "anthropic/claude-sonnet-5-5"));
    assert!(!omp.iter().any(|c| c.value == "gemini-pro-orchestrator-neon"));

    let gem_sum = catalog.summarizer_models_for(
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
    );
    assert!(gem_sum.iter().any(|c| c.value == "gemini-3.5-flash-lite"));
    assert!(!gem_sum.iter().any(|c| c.value == "gpt-4.1-mini"));

    let oa_sum = catalog.summarizer_models_for("https://api.openai.com/v1/chat/completions");
    assert!(oa_sum.iter().any(|c| c.value == "gpt-4.1-mini"));
    assert!(!oa_sum.iter().any(|c| c.value == "gemini-3.5-flash-lite"));

    let ollama_sum = catalog.summarizer_models_for("http://localhost:11434/v1/chat/completions");
    assert!(ollama_sum.iter().any(|c| c.value == "gemini-3.5-flash-lite"));
    assert!(ollama_sum.iter().any(|c| c.value == "gpt-4.1-mini"));
}

#[tokio::test]
async fn discovers_cli_and_http_sources_with_filtering_auth_and_dedup() {
    let tmp = tempfile::tempdir().unwrap();
    let agy_bin = write_stub_script(
        &tmp,
        "agy",
        r#"cat <<'EOF'
Fetching available models...
gemini-live-test	Gemini Live Test
custom-agy	Custom AGY
gemini-live-test	Duplicate Should Skip
plain status line without tab
EOF"#,
    );
    let omp_bin = write_stub_script(
        &tmp,
        "omp",
        r#"cat <<'EOF'
{"models":[
  {"provider":"anthropic","selector":"anthropic/claude-test","name":"Claude Test"},
  {"provider":"openrouter","selector":"openrouter/should-skip","name":"Skip Me"},
  {"provider":"OpenRouter","selector":"openrouter/skip-case","name":"Skip Case"},
  {"provider":"openai","selector":"openai/gpt-test","name":"openai/gpt-test"},
  {"provider":"anthropic","selector":"anthropic/claude-test","name":"Duplicate"}
]}
EOF"#,
    );

    let (el_url, el_hits, el_reqs) = spawn_http_server(
        200,
        r#"{"voices":[
            {"voice_id":"v1","name":"Alice Custom"},
            {"voice_id":"v1","name":"Alice Dup"},
            {"voice_id":"v2","name":"v2"},
            {"name":"NameOnly"}
        ]}"#,
        Duration::ZERO,
    )
    .await;
    let (oa_url, oa_hits, oa_reqs) = spawn_http_server(
        200,
        r#"{"data":[
            {"id":"gpt-realtime-2"},
            {"id":"gpt-realtime-2"},
            {"id":"gpt-4.1-mini"},
            {"id":"o3-mini"},
            {"id":"gpt-4o-audio-preview"},
            {"id":"gpt-4o-mini-tts"},
            {"id":"whisper-1"},
            {"id":"text-embedding-3-small"},
            {"id":"gpt-image-1"},
            {"id":"dall-e-3"}
        ]}"#,
        Duration::ZERO,
    )
    .await;
    let (gem_url, gem_hits, gem_reqs) = spawn_http_server(
        200,
        r#"{"models":[
            {"name":"models/gemini-2.5-pro","displayName":"Gemini 2.5 Pro","supportedGenerationMethods":["generateContent"]},
            {"name":"models/gemini-2.5-flash","displayName":"Gemini 2.5 Flash","supportedGenerationMethods":["generateContent"]},
            {"name":"models/gemini-2.5-flash-lite","displayName":"Gemini 2.5 Flash Lite","supportedGenerationMethods":["generateContent"]},
            {"name":"models/gemini-2.5-live-preview","displayName":"Gemini Live","supportedGenerationMethods":["bidiGenerateContent"]},
            {"name":"models/gemini-2.5-live-preview","displayName":"Dup Live","supportedGenerationMethods":["bidiGenerateContent"]},
            {"name":"models/embedding-001","displayName":"Embedding","supportedGenerationMethods":["embedContent"]}
        ]}"#,
        Duration::ZERO,
    )
    .await;

    let mut cfg = base_config();
    cfg.elevenlabs_api_key = Some("el-secret".into());
    cfg.openai_api_key = Some("oa-secret".into());
    cfg.gemini_api_key = Some("gem-secret".into());

    let opts = SettingsDiscoveryOptions {
        timeout: Duration::from_secs(2),
        agy_bin,
        omp_bin,
        openai_api_base_url: oa_url,
        elevenlabs_api_base_url_override: Some(el_url),
        gemini_api_base_url_override: Some(gem_url),
    };

    let catalog = discover_settings_options_with(&cfg, &opts).await;

    assert_eq!(el_hits.load(Ordering::SeqCst), 1);
    assert_eq!(oa_hits.load(Ordering::SeqCst), 1);
    assert_eq!(gem_hits.load(Ordering::SeqCst), 1);

    let el_req = el_reqs.lock().await[0].to_ascii_lowercase();
    assert!(el_req.contains("get /v1/voices"), "{el_req}");
    assert!(el_req.contains("xi-api-key: el-secret"), "{el_req}");

    let oa_req = oa_reqs.lock().await[0].to_ascii_lowercase();
    assert!(oa_req.contains("get /v1/models"), "{oa_req}");
    assert!(oa_req.contains("authorization: bearer oa-secret"), "{oa_req}");

    let gem_req = gem_reqs.lock().await[0].clone();
    assert!(
        gem_req.contains("GET /v1beta/models?key=gem-secret"),
        "{gem_req}"
    );

    assert_eq!(
        catalog.agy_models,
        vec![
            OptionChoice::static_choice("", "(auto / CLI default)"),
            OptionChoice::owned("gemini-live-test", "gemini-live-test (Gemini Live Test)"),
            OptionChoice::owned("custom-agy", "custom-agy (Custom AGY)"),
        ]
    );
    assert_eq!(
        catalog.omp_models,
        vec![
            OptionChoice::static_choice("", "(auto / CLI default)"),
            OptionChoice::owned("anthropic/claude-test", "anthropic/claude-test (Claude Test)"),
            OptionChoice::owned("openai/gpt-test", "openai/gpt-test"),
        ]
    );
    assert_eq!(
        catalog.elevenlabs_voices,
        vec![
            OptionChoice::static_choice("default", "default (ElevenLabs default)"),
            OptionChoice::owned("v1", "Alice Custom (v1)"),
            OptionChoice::owned("v2", "v2"),
            OptionChoice::owned("NameOnly", "NameOnly"),
        ]
    );
    assert_eq!(
        catalog.openai_realtime_models,
        vec![OptionChoice::owned("gpt-realtime-2", "gpt-realtime-2")]
    );
    assert_eq!(
        catalog.openai_summarizer_models,
        vec![
            OptionChoice::owned("gpt-4.1-mini", "gpt-4.1-mini"),
            OptionChoice::owned("o3-mini", "o3-mini"),
        ]
    );
    assert_eq!(
        catalog.gemini_live_models,
        vec![OptionChoice::owned(
            "gemini-2.5-live-preview",
            "gemini-2.5-live-preview (Gemini Live)"
        )]
    );
    assert_eq!(
        catalog.gemini_summarizer_models,
        vec![
            OptionChoice::owned(
                "gemini-2.5-flash-lite",
                "gemini-2.5-flash-lite (Gemini 2.5 Flash Lite)"
            ),
            OptionChoice::owned(
                "gemini-2.5-flash",
                "gemini-2.5-flash (Gemini 2.5 Flash)"
            ),
            OptionChoice::owned("gemini-2.5-pro", "gemini-2.5-pro (Gemini 2.5 Pro)"),
        ]
    );
}

#[tokio::test]
async fn skips_http_when_keys_missing_and_falls_back_on_errors_or_timeouts() {
    let tmp = tempfile::tempdir().unwrap();
    let agy_fail = write_stub_script(&tmp, "agy", "echo boom >&2; exit 1");
    let omp_bad = write_stub_script(&tmp, "omp", "echo 'not json'");

    let (el_url, el_hits, _) = spawn_http_server(200, r#"{"voices":[]}"#, Duration::ZERO).await;
    let (oa_url, oa_hits, _) = spawn_http_server(500, r#"{"error":"down"}"#, Duration::ZERO).await;
    let (gem_url, gem_hits, _) = spawn_http_server(
        200,
        r#"{"models":[{"name":"models/slow","supportedGenerationMethods":["bidiGenerateContent"]}]}"#,
        Duration::from_millis(500),
    )
    .await;

    let mut cfg = base_config();
    // ElevenLabs key absent -> should skip HTTP completely.
    cfg.elevenlabs_api_key = None;
    // OpenAI key present -> HTTP 500 -> static fallback.
    cfg.openai_api_key = Some("oa-key".into());
    // Gemini key absent directly, provided via summarizer_api_key when targeting Gemini -> timeout -> static fallback.
    cfg.gemini_api_key = None;
    cfg.summarizer_api_url =
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into();
    cfg.summarizer_api_key = Some("sum-gem-key".into());

    let opts = SettingsDiscoveryOptions {
        timeout: Duration::from_millis(120),
        agy_bin: agy_fail,
        omp_bin: omp_bad,
        openai_api_base_url: oa_url,
        elevenlabs_api_base_url_override: Some(el_url),
        gemini_api_base_url_override: Some(gem_url),
    };

    let catalog = discover_settings_options_with(&cfg, &opts).await;
    assert_eq!(el_hits.load(Ordering::SeqCst), 0);
    assert_eq!(oa_hits.load(Ordering::SeqCst), 1);
    assert_eq!(gem_hits.load(Ordering::SeqCst), 1);
    assert_eq!(catalog, SettingsOptionCatalog::default());
}
