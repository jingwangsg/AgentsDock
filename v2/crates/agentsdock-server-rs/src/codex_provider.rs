//! A chat owns a credential revision, never a reference to the mutable endpoint picker.
use agentsdock_proto::{Backend, Session};
use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

pub(crate) const DIR: &str = "admin/codex-provider";
pub(crate) const PROVIDER_ID: &str = "agentsdock_custom";
pub(crate) const ENV_KEY: &str = "AGENTSDOCK_CODEX_PROVIDER_API_KEY";
const MISSING: &str = "The original custom Codex endpoint is unavailable. Restore it or start a new chat.";

// Private storage only. Never derive Debug or include this object in a session or RPC.
#[derive(Serialize, Deserialize, Default)]
pub(crate) struct CustomProvider {
    pub credential_id: String,
    pub base_url: String,
    pub model: Option<String>,
    pub api_key: String,
    #[serde(default)]
    pub discovered_models: Vec<Value>,
    #[serde(default)]
    pub model_capabilities: HashMap<String, Value>,
    #[serde(default)]
    pub compatibility: HashMap<String, String>,
    pub updated_at: String,
}

pub(crate) fn validate_provider_url(raw: &str) -> Result<String, &'static str> {
    let u = raw.trim().trim_end_matches('/');
    let invalid = "Provide an HTTPS base URL (HTTP only on loopback), without credentials, query, fragment or operation suffix.";
    let parsed = reqwest::Url::parse(u).map_err(|_| invalid)?;
    // The URL parser normalizes short and numeric IPv4 forms. Require literal loopback for HTTP.
    let authority = u.split_once("://").ok_or(invalid)?.1.split('/').next().ok_or(invalid)?;
    let host = authority.rsplit_once(':').filter(|(_, port)| port.parse::<u16>().is_ok())
        .map_or(authority, |(host, _)| host);
    let local = matches!(host, "127.0.0.1" | "[::1]") || host.eq_ignore_ascii_case("localhost");
    let path = parsed.path().to_ascii_lowercase();
    if !(parsed.scheme() == "https" || parsed.scheme() == "http" && local)
        || parsed.host_str().is_none() || authority.is_empty() || authority.contains('@') || parsed.port() == Some(0)
        || parsed.query().is_some() || parsed.fragment().is_some() || u.contains('\\')
        || u.len() > 2048 || !u.bytes().all(|b| b.is_ascii_graphic())
        || path.ends_with("/responses") || path.ends_with("/chat/completions")
    {
        return Err(invalid);
    }
    Ok(u.to_owned())
}

pub(crate) fn valid_model(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.starts_with('-') && id.bytes().all(|b| b.is_ascii_graphic())
}

fn revision_path(state: &Path, revision: &str) -> Result<PathBuf> {
    ensure!(revision.len() == 32 && revision.bytes().all(|b| b.is_ascii_hexdigit()), MISSING);
    Ok(state.join(DIR).join(format!("credential-{revision}.json")))
}

impl CustomProvider {
    pub fn current(state: &Path) -> Option<Self> {
        let config = fs::read(state.join(DIR).join("config.json")).ok()?;
        let rev: Value = serde_json::from_slice(&config).ok()?;
        let id = rev["credential_id"].as_str()?;
        let path = revision_path(state, id).ok()?;
        // Older Rust installations kept the entire selection in config.json.
        let saved: Self = if path.is_file() {
            serde_json::from_slice(&fs::read(path).ok()?).ok()?
        } else {
            serde_json::from_slice(&config).ok()?
        };
        (saved.credential_id == id && !saved.api_key.is_empty() && validate_provider_url(&saved.base_url).is_ok())
            .then_some(saved)
    }

    pub fn save_revision(&self, state: &Path) -> Result<()> {
        let path = revision_path(state, &self.credential_id)?;
        let dir = state.join(DIR);
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        crate::codex_routes::write_private_atomic(&path, &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub fn for_session(state: &Path, session: &Session) -> Result<Option<Self>> {
        if session.codex_provider.as_deref() != Some("custom") { return Ok(None); }
        ensure!(session.backend == Backend::Codex && crate::providers::codex_app_server_enabled(),
            "Custom endpoints require the native Codex app-server.");
        let id = session.extra.get("codex_provider_revision").and_then(Value::as_str).ok_or_else(|| anyhow!(MISSING))?;
        let bytes = fs::read(revision_path(state, id)?).map_err(|_| anyhow!(MISSING))?;
        let saved: Self = serde_json::from_slice(&bytes).map_err(|_| anyhow!(MISSING))?;
        ensure!(saved.credential_id == id && !saved.api_key.is_empty() && validate_provider_url(&saved.base_url).is_ok()
            && session.codex_provider_catalog.as_ref().is_some_and(|c| c["base_url"] == saved.base_url), MISSING);
        Ok(Some(saved))
    }

    pub fn catalog(&self) -> Value {
        let mut models = self.discovered_models.clone();
        if let Some(id) = self.model.as_deref().filter(|id| !models.iter().any(|m| m["value"] == *id)) {
            models.push(json!({"id":id,"value":id,"label":id}));
        }
        let mut capabilities = self.model_capabilities.clone();
        let mut levels = Map::new();
        for row in &models {
            let Some(id) = row["value"].as_str() else { continue };
            let cap = capabilities.entry(id.to_owned()).or_insert_with(|| json!({}));
            cap["compatibility"] = json!(self.compatibility.get(id).map(String::as_str).unwrap_or("unverified"));
            let efforts = cap["reasoning_efforts"].as_array().into_iter().flatten()
                .map(|level| json!({"value":level,"label":level})).collect();
            levels.insert(id.to_owned(), Value::Array(efforts));
        }
        for (id, status) in &self.compatibility {
            capabilities.entry(id.clone()).or_insert_with(|| json!({}))["compatibility"] = json!(status);
        }
        let default = self.model.as_deref().or_else(|| models.first()?.get("value")?.as_str());
        json!({"available":crate::providers::codex_app_server_enabled(), "configured":true,
            "credential_id":self.credential_id,"base_url":self.base_url,"model":self.model,"default_model":default,
            "models":models,"efforts":[],"model_efforts":levels,"default_effort":null,"model_capabilities":capabilities})
    }

    pub fn selection(&self, model: Option<&str>, effort: Option<&str>) -> Result<CustomModel> {
        let id = model.or(self.model.as_deref()).or_else(|| self.discovered_models.first()?["value"].as_str())
            .filter(|id| valid_model(id)).ok_or_else(|| anyhow!("Choose a custom Codex model."))?;
        ensure!(self.compatibility.get(id).is_none_or(|status| status != "unsupported"), "This endpoint does not support the selected model.");
        let cap = self.model_capabilities.get(id).unwrap_or(&Value::Null);
        if let Some(e) = effort {
            ensure!(cap["reasoning_efforts"].as_array().is_some_and(|levels| levels.iter().any(|v| v == e)),
                "Unsupported effort for this model.");
        }
        Ok(CustomModel {
            id: id.to_owned(), effort: effort.map(str::to_owned),
            summary: if cap["reasoning_summary_supported"] == true { "auto" } else { "none" },
        })
    }

    pub async fn configure(&self, cmd: &mut Command, bin: &str, catalog: &Path) -> Result<()> {
        let program = bin.to_owned();
        let path = catalog.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            // Use the installed CLI's tool schemas, but not its account, reasoning defaults or Lite transport.
            let tmp = tempfile::tempdir()?;
            let mut probe = Command::new(program);
            probe.current_dir(tmp.path()).env_clear()
                .envs(std::env::vars().filter(|(k,_)| matches!(k.as_str(), "PATH" | "LANG" | "LC_ALL" | "SYSTEMROOT" | "WINDIR" | "PATHEXT")))
                .env("HOME", tmp.path()).env("CODEX_HOME", tmp.path()).env("OTEL_SDK_DISABLED", "true")
                .args(["-c", "cli_auth_credentials_store=\"ephemeral\"", "-c", "model_provider=\"offline\"",
                    "-c", "model_providers.offline.name=\"Offline\"", "-c", "model_providers.offline.wire_api=\"responses\"",
                    "-c", "model_providers.offline.base_url=\"http://127.0.0.1:9/v1\"",
                    "-c", "model_providers.offline.requires_openai_auth=false", "debug", "models"]);
            let raw = crate::runtime_catalog::capture_probe(probe, None, Duration::from_secs(15))
                .ok_or_else(|| anyhow!("The native Codex model catalog is unavailable."))?;
            let mut data: Value = serde_json::from_str(&raw)?;
            let rows = data["models"].as_array_mut().filter(|a| !a.is_empty() && a.len() <= 512)
                .ok_or_else(|| anyhow!("Invalid native Codex model catalog."))?;
            for row in rows.iter_mut() {
                ensure!(row["slug"].as_str().is_some_and(valid_model), "Invalid native Codex model.");
                row["default_reasoning_level"] = Value::Null;
                row["multi_agent_reasoning_effort"] = Value::Null;
                row["default_reasoning_summary"] = json!("none");
                row["supports_reasoning_summary_parameter"] = json!(true);
                row["supports_experimental_context"] = json!(false);
                row["use_responses_lite"] = json!(false);
            }
            crate::codex_routes::write_private_atomic(&path, &serde_json::to_vec(&json!({"models":rows}))?)?;
            Ok(())
        }).await??;
        let prefix = format!("model_providers.{PROVIDER_ID}");
        for (name, value) in [
            ("model_provider".to_owned(), json!(PROVIDER_ID)),
            ("model_catalog_json".to_owned(), json!(catalog)),
            ("model_reasoning_summary".to_owned(), json!("none")),
            ("cli_auth_credentials_store".to_owned(), json!("ephemeral")),
            (format!("{prefix}.name"), json!("AgentsDock custom endpoint")),
            (format!("{prefix}.base_url"), json!(self.base_url)),
            (format!("{prefix}.env_key"), json!(ENV_KEY)),
            (format!("{prefix}.requires_openai_auth"), json!(false)),
            (format!("{prefix}.supports_websockets"), json!(false)),
            (format!("{prefix}.wire_api"), json!("responses")),
        ] { cmd.arg("-c").arg(format!("{name}={value}")); }
        cmd.env(ENV_KEY, &self.api_key).env("RUST_LOG", "off").args(["--listen", "stdio://"]);
        Ok(())
    }

    pub fn apply_thread(&self, config: &Value, params: &mut Value) -> Result<()> {
        let provider = &config["model_providers"][PROVIDER_ID];
        ensure!(config["model_provider"] == PROVIDER_ID && config["cli_auth_credentials_store"] == "ephemeral"
            && provider["base_url"] == self.base_url && provider["env_key"] == ENV_KEY && provider["requires_openai_auth"] == false,
            "Codex could not confirm the custom endpoint.");
        let mut excluded = vec![json!(ENV_KEY)];
        for list in [&config["shell_environment_policy"]["exclude"], &params["config"]["shell_environment_policy.exclude"]] {
            if list.is_null() { continue; }
            for item in list.as_array().ok_or_else(|| anyhow!("Invalid Codex shell environment policy."))? {
                ensure!(item.is_string(), "Invalid Codex shell environment exclusion.");
                if !excluded.contains(item) { excluded.push(item.clone()); }
            }
        }
        params["config"]["shell_environment_policy.exclude"] = Value::Array(excluded);
        params["modelProvider"] = json!(PROVIDER_ID);
        Ok(())
    }
}

pub(crate) struct CustomModel {
    pub id: String,
    pub effort: Option<String>,
    pub summary: &'static str,
}

impl CustomModel {
    pub fn apply_turn(&self, params: &mut Map<String, Value>) {
        // A null turn.effort inherits the parent. Replace the native collaboration settings to clear it.
        params.insert("model".into(), json!(self.id));
        params.insert("summary".into(), json!(self.summary));
        params.insert("collaborationMode".into(), json!({"mode":"default","settings":{
            "model":self.id,"reasoning_effort":self.effort,"developer_instructions":null}}));
        if let Some(level) = &self.effort { params.insert("effort".into(), json!(level)); }
        else { params.remove("effort"); }
    }
}

pub(crate) fn bind_session(state: &Path, session: &mut Session, choice: &Value) -> Result<()> {
    let custom = match choice.as_str() {
        Some("custom") => true,
        Some("default") => false,
        None if choice.is_null() => false,
        _ => anyhow::bail!("Codex provider must be default or custom."),
    };
    let was_custom = session.codex_provider.as_deref() == Some("custom");
    if custom != was_custom {
        ensure!(!session.backend_locked && !session.running && session.effective_provider_session_id().is_none(),
            "The Codex endpoint cannot change after a conversation has started.");
    }
    if !custom {
        session.codex_provider = Some("default".into());
        session.codex_provider_catalog = None;
        session.extra.remove("codex_provider_revision");
        return Ok(());
    }
    ensure!(session.backend == Backend::Codex && crate::providers::codex_app_server_enabled(),
        "Custom endpoints require the native Codex app-server.");
    let provider = if was_custom {
        CustomProvider::for_session(state, session)?.ok_or_else(|| anyhow!(MISSING))?
    } else {
        let provider = CustomProvider::current(state).ok_or_else(|| anyhow!("Configure a custom Codex endpoint first."))?;
        if !revision_path(state, &provider.credential_id)?.is_file() { provider.save_revision(state)?; }
        provider
    };
    if session.model.is_some() || provider.model.is_some() || !provider.discovered_models.is_empty() {
        let model = provider.selection(session.model.as_deref(), session.effort.as_deref())?;
        session.model = Some(model.id);
    }
    session.codex_provider = Some("custom".into());
    session.extra.insert("codex_provider_revision".into(), json!(provider.credential_id));
    session.codex_provider_catalog = Some(provider.catalog());
    Ok(())
}

pub(crate) fn set_discovered_models(provider: &mut CustomProvider, rows: &[Value]) {
    let mut seen = HashSet::new();
    provider.discovered_models.clear();
    provider.model_capabilities.clear();
    for row in rows.iter().take(512) {
        let Some(id) = row["id"].as_str().filter(|id| valid_model(id)) else { continue };
        let kind = ["type","task","kind"].map(|key| row[key].as_str().unwrap_or("").to_ascii_lowercase().replace('_', "-"));
        let chat = kind.iter().any(|s| matches!(s.as_str(), "chat" | "responses" | "chat-completion" | "chat-completions" | "llm" | "text-generation"));
        let name = id.rsplit('/').next().unwrap_or(id);
        if !chat && (kind.iter().any(|s| matches!(s.as_str(), "embedding" | "embeddings" | "image" | "image-generation"
            | "moderation" | "rerank" | "reranking" | "text-to-speech" | "speech-to-text" | "video-generation" | "tts"))
            || ["text-embedding-", "gpt-image-", "dall-e-", "tts-", "whisper-", "sora-"].iter().any(|p| name.starts_with(p))) {
            continue;
        }
        if !seen.insert(id) { continue; }
        let supported = row.get("reasoning_supported").or_else(|| row.get("supports_reasoning"))
            .or_else(|| row.pointer("/capabilities/reasoning")).or_else(|| row.pointer("/reasoning/supported")).and_then(Value::as_bool);
        let mut levels = Vec::new();
        if supported != Some(false) {
            let options = [row, &row["capabilities"]].into_iter().find_map(|source|
                ["supported_reasoning_efforts", "reasoning_efforts", "supported_reasoning_levels"].iter().find_map(|key| source.get(key)))
                .or_else(|| row.pointer("/reasoning/efforts"));
            for level in options.and_then(Value::as_array).into_iter().flatten() {
                if let Some(v @ ("none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra")) =
                    level.as_str().or_else(|| level["effort"].as_str()) {
                    if !levels.contains(&v) { levels.push(v); }
                }
            }
        }
        let summary = row.get("reasoning_summary_supported").or_else(|| row.get("supports_reasoning_summary_parameter"))
            .or_else(|| row.pointer("/capabilities/reasoning_summary")).or_else(|| row.pointer("/reasoning/summary_supported")).and_then(Value::as_bool);
        provider.discovered_models.push(json!({"id":id,"value":id,"label":id}));
        provider.model_capabilities.insert(id.to_owned(), json!({"reasoning_efforts":levels,
            "reasoning_supported": if levels.is_empty() { supported } else { Some(true) },
            "reasoning_summary_supported":summary,"kind": if chat { "chat" } else { "unknown" }}));
    }
}

#[cfg(test)]
mod tests {
    use super::validate_provider_url;

    #[test]
    fn only_literal_loopback_can_use_http() {
        for url in ["http://127.0.0.1:456/v1", "http://localhost", "http://[::1]:456/v1", "https://provider.invalid/api"] {
            assert_eq!(validate_provider_url(url).unwrap(), url);
        }
        for url in ["http://127.1", "http://provider.invalid", "http://localhost:0", "https://user@provider.invalid",
                    "https://provider.invalid/Responses/", "https://provider.invalid/CHAT/completions"] {
            assert!(validate_provider_url(url).is_err(), "{url}");
        }
    }
}
