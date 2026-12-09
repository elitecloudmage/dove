//! Model discovery. Local servers: Ollama and LM Studio are probed
//! implicitly; `models.yml` `discovery` blocks add more. Every probe lists
//! `{base}/v1/models`, then
//! reads the server's native metadata where it has some (Ollama
//! `/api/show`, LM Studio `/api/v0/models`) for context windows and
//! image/thinking support.
//!
//! Catalog providers ([`super::spec`]) with a `discovery` rule are listed
//! with the credential the user signed in with ([`catalog_servers`]); what
//! they list joins the provider's bundled rows.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::Context as _;

use super::{default_compat, models_yml::ModelsConfig, spec};
use crate::{
    auth::CredentialSource,
    types::{Api, AuthKind, Effort, Json, Model, Pricing, ThinkingMode, ThinkingSpec},
};

pub const OLLAMA: &str = "ollama";
pub const LM_STUDIO: &str = "lm-studio";

/// Fallbacks when a server reports no limits (the generic chat defaults,
/// and the Ollama output cap).
const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
const DEFAULT_MAX_TOKENS: u32 = 32_768;
const OLLAMA_MAX_TOKENS: u32 = 8_192;
/// Loopback servers answer at once or aren't running; remote ones get longer.
const LOOPBACK_TIMEOUT: Duration = Duration::from_millis(750);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ollama,
    LmStudio,
    LlamaCpp,
    /// Any OpenAI-compatible `/v1/models`.
    ModelsList,
    /// Anthropic-compatible `GET /v1/models`.
    AnthropicModels,
    /// Gemini's `GET /models` (`models/<id>` names).
    GoogleModels,
    /// The provider's own protocol ([`CUSTOM`]).
    Custom,
}

/// Lists a provider's models over its own protocol, given the signed-in
/// token and the credential's host (if it has its own).
pub type CustomDiscovery = fn(&str, Option<&str>) -> anyhow::Result<Vec<Model>>;

/// Discovery `custom` providers, by id (implemented beside their wires).
const CUSTOM: &[(&str, CustomDiscovery)] = &[("cursor", crate::providers::cursor::models::discover)];

/// One server to probe.
#[derive(Clone, Debug)]
pub struct Server {
    pub provider: String,
    pub kind: Kind,
    /// The API root models are served from (`…/v1` for local servers).
    pub api_root: String,
    pub api: Api,
    pub api_key: Option<String>,
    pub timeout: Duration,
    /// The model list, when it isn't `{api_root}/models`.
    pub models_url: Option<String>,
    /// Request headers; when empty, `api_key` goes as a bearer token.
    pub headers: Vec<(String, String)>,
}

impl Server {
    fn new(provider: &str, kind: Kind, base_url: &str, api: Api, api_key: Option<String>, timeout: Option<Duration>) -> Self {
        let api_root = api_root(base_url);
        let timeout = timeout.unwrap_or(if is_loopback(&api_root) { LOOPBACK_TIMEOUT } else { REMOTE_TIMEOUT });
        Self { provider: provider.to_owned(), kind, api_root, api, api_key, timeout, models_url: None, headers: Vec::new() }
    }

    /// The server root without `/v1`, for native endpoints.
    fn native_root(&self) -> &str {
        self.api_root.strip_suffix("/v1").unwrap_or(&self.api_root)
    }
}

/// `{base}` → `{base}/v1` unless it already ends in `/v1`.
fn api_root(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.contains("://") { base.to_owned() } else { format!("http://{base}") };
    if base.ends_with("/v1") { base } else { format!("{base}/v1") }
}

fn is_loopback(url: &str) -> bool {
    let host = url.split("://").nth(1).unwrap_or(url);
    ["localhost", "127.0.0.1", "[::1]"].iter().any(|loopback| {
        host.strip_prefix(loopback).is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
    })
}

/// The servers to probe: `models.yml` `discovery` providers, plus Ollama and
/// LM Studio unless `models.yml` configures those ids with their own models
/// or discovery. `env` reads environment variables.
pub fn servers(config: &ModelsConfig, env: &dyn Fn(&str) -> Option<String>) -> Vec<Server> {
    let mut servers = Vec::new();
    for (id, provider) in &config.providers {
        let Some(discovery) = &provider.discovery else { continue };
        let kind = match discovery.kind.as_str() {
            "ollama" => Kind::Ollama,
            "lm-studio" => Kind::LmStudio,
            "llama.cpp" => Kind::LlamaCpp,
            "openai-models-list" => Kind::ModelsList,
            other => {
                log::warn!("models.yml: provider {id}: discovery type {other:?} is not supported by dove");
                continue;
            }
        };
        let Some(base_url) = provider.base_url.as_deref().or(match kind {
            Kind::Ollama => Some("http://127.0.0.1:11434"),
            Kind::LmStudio => Some("http://127.0.0.1:1234/v1"),
            Kind::LlamaCpp => Some("http://127.0.0.1:8080"),
            Kind::ModelsList | Kind::AnthropicModels | Kind::GoogleModels | Kind::Custom => None,
        }) else {
            log::warn!("models.yml: provider {id}: discovery needs a baseUrl");
            continue;
        };
        let api = provider
            .api
            .as_deref()
            .and_then(|api| super::models_yml::parse_api(api, id))
            .unwrap_or(match kind {
                Kind::Ollama | Kind::LlamaCpp => Api::OpenAiResponses,
                Kind::LmStudio | Kind::ModelsList | Kind::Custom => Api::OpenAiChat,
                Kind::AnthropicModels => Api::AnthropicMessages,
                Kind::GoogleModels => Api::GoogleGenerativeAi,
            });
        let timeout = discovery.timeout_ms.filter(|ms| *ms > 0).map(Duration::from_millis);
        let key = config.resolve_api_key(id, |name| env(name));
        servers.push(Server::new(id, kind, base_url, api, key, timeout));
    }
    let implicit = |id: &str| {
        config.providers.get(id).is_none_or(|provider| provider.discovery.is_none() && provider.models.is_empty())
    };
    let configured_base = |id: &str| config.providers.get(id).and_then(|provider| provider.base_url.clone());
    if implicit(OLLAMA) {
        let base = configured_base(OLLAMA)
            .or_else(|| env("OLLAMA_BASE_URL"))
            .or_else(|| env("OLLAMA_HOST"))
            .unwrap_or_else(|| "http://127.0.0.1:11434".to_owned());
        let key = env("OLLAMA_API_KEY");
        servers.push(Server::new(OLLAMA, Kind::Ollama, &base, Api::OpenAiResponses, key, None));
    }
    if implicit(LM_STUDIO) {
        let base = configured_base(LM_STUDIO)
            .or_else(|| env("LM_STUDIO_BASE_URL"))
            .unwrap_or_else(|| "http://127.0.0.1:1234/v1".to_owned());
        let key = env("LM_STUDIO_API_KEY");
        servers.push(Server::new(LM_STUDIO, Kind::LmStudio, &base, Api::OpenAiChat, key, None));
    }
    servers
}

/// Catalog providers with a `discovery` rule that `creds` signs in to:
/// their model lists, asked with that credential at its host, the
/// `models.yml` `baseUrl`, the provider's base-URL variable, or the
/// catalog's. Providers `models.yml` lists models for or probes itself,
/// the implicit local probes and wires dove doesn't speak are left out.
/// Resolving may refresh a login (network).
pub fn catalog_servers(config: &ModelsConfig, env: &dyn Fn(&str) -> Option<String>, creds: &dyn CredentialSource) -> Vec<Server> {
    let mut servers = Vec::new();
    for spec in &spec::providers().providers {
        let Some(discovery) = &spec.discovery else { continue };
        // A provider models.yml lists or probes itself is the file's.
        let configured = config.providers.get(&spec.id);
        if spec.id == OLLAMA
            || spec.id == LM_STUDIO
            || configured.is_some_and(|provider| provider.discovery.is_some() || !provider.models.is_empty())
        {
            continue;
        }
        let kind = match discovery.kind.as_str() {
            "models" => Kind::ModelsList,
            "anthropic-models" => Kind::AnthropicModels,
            "google-models" => Kind::GoogleModels,
            "llama.cpp" => Kind::LlamaCpp,
            "custom" if CUSTOM.iter().any(|(id, _)| *id == spec.id) => Kind::Custom,
            _ => continue,
        };
        let Some(api) = spec.wire() else { continue };
        if !creds.has_credential(&spec.id) {
            continue;
        }
        let auth = match creds.resolve(&spec.id) {
            Ok(Some(auth)) => auth,
            Ok(None) => continue,
            Err(err) => {
                log::debug!("{} discovery: {err:#}", spec.id);
                continue;
            }
        };
        // A credential with its own host lists models there; a base URL set
        // in models.yml or the environment (a self-hosted gateway) too.
        let catalog_base = spec.base_url.as_deref().map(|base| base.trim_end_matches('/'));
        let base = auth
            .base_url
            .clone()
            .or_else(|| configured.and_then(|provider| provider.base_url.clone()))
            .or_else(|| spec.resolved_base_url(env));
        let Some(base) = base.map(|base| base.trim_end_matches('/').to_owned()) else { continue };
        let models_url = if Some(base.as_str()) == catalog_base { discovery.url.clone() } else { None };
        let token = Some(auth.token.clone()).filter(|token| !token.is_empty());
        let mut headers: Vec<(String, String)> =
            spec.headers.iter().map(|(name, value)| (name.clone(), value.clone())).chain(auth.headers.clone()).collect();
        if let Some(token) = &token {
            match kind {
                Kind::AnthropicModels if auth.kind == AuthKind::ApiKey => headers.push(("x-api-key".into(), token.clone())),
                Kind::GoogleModels => headers.push(("x-goog-api-key".into(), token.clone())),
                _ => headers.push(("Authorization".into(), format!("Bearer {token}"))),
            }
        }
        if kind == Kind::AnthropicModels {
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
        }
        let mut server = match kind {
            Kind::LlamaCpp => Server::new(&spec.id, kind, &base, api, token, None),
            _ => {
                let timeout = if is_loopback(&base) { LOOPBACK_TIMEOUT } else { REMOTE_TIMEOUT };
                Server { provider: spec.id.clone(), kind, api_root: base, api, api_key: token, timeout, models_url, headers: Vec::new() }
            }
        };
        server.headers = headers;
        servers.push(server);
    }
    servers
}

/// Probe `server`. `Err` when it can't be reached or doesn't list models.
/// `env` supplies `OLLAMA_CONTEXT_LENGTH`. A catalog provider's bundled
/// rows come first; listed ids it doesn't bundle follow with generic limits.
pub fn discover(server: &Server, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Vec<Model>> {
    if server.kind == Kind::Custom {
        let Some((_, list)) = CUSTOM.iter().find(|(id, _)| *id == server.provider) else {
            anyhow::bail!("no discovery for {}", server.provider);
        };
        let base = server.models_url.is_none().then_some(server.api_root.as_str());
        return list(server.api_key.as_deref().unwrap_or_default(), base);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(server.timeout)).build().into();
    let url = server.models_url.clone().unwrap_or_else(|| format!("{}/models", server.api_root));
    let list = get_json(&agent, server, &url)?;
    let field = if server.kind == Kind::GoogleModels { "models" } else { "data" };
    let entries = list.get(field).and_then(Json::as_array).with_context(|| format!("no `{field}` array in the model list"))?;
    let native = match server.kind {
        Kind::LmStudio => get_json(&agent, server, &format!("{}/api/v0/models", server.native_root())).ok(),
        _ => None,
    };
    let ollama_context = env("OLLAMA_CONTEXT_LENGTH").and_then(|value| value.trim().parse::<u32>().ok()).filter(|n| *n > 0);
    let provider: Arc<str> = server.provider.as_str().into();
    let base_url: Arc<str> = server.api_root.as_str().into();
    let compat = default_compat(&server.provider, server.api, &base_url);
    let mut models = spec::provider(&server.provider).map(spec::ProviderSpec::chat_models).unwrap_or_default();
    let bundled: HashSet<Arc<str>> = models.iter().map(|model| model.id.clone()).collect();
    for entry in entries {
        let id = match server.kind {
            // `models/gemini-3-pro`, chat models only.
            Kind::GoogleModels => {
                let generates = entry
                    .get("supportedGenerationMethods")
                    .and_then(Json::as_array)
                    .is_some_and(|methods| methods.iter().any(|method| method == "generateContent"));
                if !generates {
                    continue;
                }
                entry.get("name").and_then(Json::as_str).map(|name| name.strip_prefix("models/").unwrap_or(name))
            }
            _ => entry.get("id").and_then(Json::as_str),
        };
        let Some(id) = id.filter(|id| !id.is_empty()) else { continue };
        if bundled.contains(id) {
            continue;
        }
        let mut found = Found::from_list_entry(entry);
        match server.kind {
            Kind::Ollama => {
                if let Some(show) = ollama_show(&agent, server, id) {
                    if !show.chat {
                        continue;
                    }
                    found.merge(show.found);
                }
                found.context_window = ollama_context.or(found.context_window);
                found.max_tokens = found.max_tokens.or(Some(OLLAMA_MAX_TOKENS));
            }
            Kind::LmStudio => {
                if let Some(meta) = native.as_ref().and_then(|native| lm_studio_entry(native, id)) {
                    if matches!(meta.get("type").and_then(Json::as_str), Some("embeddings" | "embedding" | "decision")) {
                        continue;
                    }
                    found.merge(Found::from_lm_studio(meta));
                }
            }
            Kind::GoogleModels => {
                found.context_window = positive(entry.get("inputTokenLimit")).or(found.context_window);
                found.max_tokens = positive(entry.get("outputTokenLimit")).or(found.max_tokens);
                found.reasoning |= entry.get("thinking").and_then(Json::as_bool).unwrap_or(false);
            }
            Kind::LlamaCpp | Kind::ModelsList | Kind::AnthropicModels | Kind::Custom => {}
        }
        let context_window = found.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW);
        models.push(Model {
            provider: provider.clone(),
            id: id.into(),
            name: entry.get("display_name").or_else(|| entry.get("displayName")).and_then(Json::as_str).unwrap_or(id).into(),
            api: server.api,
            base_url: base_url.clone(),
            context_window,
            max_tokens: found.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).min(context_window),
            images: found.images,
            thinking: found.reasoning.then(|| ThinkingSpec {
                mode: ThinkingMode::Effort,
                efforts: vec![Effort::Low, Effort::Medium, Effort::High],
                budgets: None,
            }),
            pricing: found.pricing.unwrap_or_default(),
            compat: compat.clone(),
            headers: Vec::new(),
        });
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

fn get_json(agent: &ureq::Agent, server: &Server, url: &str) -> anyhow::Result<Json> {
    let mut request = agent.get(url).header("Accept", "application/json");
    if server.headers.is_empty() {
        if let Some(key) = &server.api_key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
    } else {
        for (name, value) in &server.headers {
            request = request.header(name.as_str(), value.as_str());
        }
    }
    let mut response = request.call().with_context(|| format!("GET {url}"))?;
    anyhow::ensure!(response.status().as_u16() == 200, "GET {url}: {}", response.status());
    let text = response.body_mut().read_to_string().with_context(|| format!("GET {url}"))?;
    serde_json::from_str(&text).with_context(|| format!("GET {url}: not JSON"))
}

/// What a server reports about one model.
#[derive(Default)]
struct Found {
    context_window: Option<u32>,
    max_tokens: Option<u32>,
    images: bool,
    reasoning: bool,
    /// The price the list gives it, if any.
    pricing: Option<Pricing>,
}

/// A model list's `pricing` in US dollars per 1M tokens, as CoralBricks
/// lists it: `{"currency": "USD", "unit": "per_1m_tokens", "input": "0.19",
/// "output": "0.60", "cached_input": "0.008", "cache_write": "0.00"}`
/// (numbers or strings). A cache write of 0 means written tokens pay the
/// input price ("There is no cache write"). Another unit or currency, or no
/// input and output price, is no price.
fn list_pricing(entry: &Json) -> Option<Pricing> {
    let pricing = entry.get("pricing")?;
    let text = |key: &str| pricing.get(key).and_then(Json::as_str);
    if text("unit") != Some("per_1m_tokens") || text("currency").is_some_and(|currency| !currency.eq_ignore_ascii_case("usd")) {
        return None;
    }
    let rate = |key: &str| {
        let value = pricing.get(key)?;
        value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()).filter(|rate: &f64| rate.is_finite() && *rate >= 0.)
    };
    let (input, output) = (rate("input")?, rate("output")?);
    let cache_read = rate("cached_input").or_else(|| rate("cache_read")).unwrap_or(input);
    let cache_write = rate("cache_write").filter(|rate| *rate > 0.).unwrap_or(input);
    Some(Pricing { input, output, cache_read, cache_write })
}

fn positive(value: Option<&Json>) -> Option<u32> {
    value.and_then(Json::as_f64).filter(|n| *n >= 1.0).map(|n| n.min(u32::MAX as f64) as u32)
}

impl Found {
    /// The generic `/v1/models` rules: `max_model_len` over
    /// `context_length`, else `limits.max_input_tokens + max_output_tokens`;
    /// the output cap from `limits.max_output_tokens`, then the top-level
    /// spellings.
    fn from_list_entry(entry: &Json) -> Self {
        let limits = entry.get("limits");
        let limit_in = positive(limits.and_then(|limits| limits.get("max_input_tokens")));
        let limit_out = positive(limits.and_then(|limits| limits.get("max_output_tokens")));
        let context_window = positive(entry.get("max_model_len"))
            .or_else(|| positive(entry.get("context_length")))
            .or_else(|| limit_in?.checked_add(limit_out?));
        let max_tokens = limit_out
            .or_else(|| positive(entry.get("max_output_tokens")))
            .or_else(|| positive(entry.get("max_completion_tokens")))
            .or_else(|| positive(entry.get("top_provider").and_then(|top| top.get("max_completion_tokens"))))
            .or_else(|| positive(entry.get("max_tokens")));
        Self { context_window, max_tokens, images: false, reasoning: false, pricing: list_pricing(entry) }
    }

    fn from_lm_studio(entry: &Json) -> Self {
        let loaded = (entry.get("state").and_then(Json::as_str) == Some("loaded"))
            .then(|| positive(entry.get("loaded_context_length")))
            .flatten();
        let context_window = loaded
            .or_else(|| positive(entry.get("max_context_length")))
            .or_else(|| positive(entry.get("context_length")));
        let capabilities = strings(entry.get("capabilities"));
        let images = entry.get("type").and_then(Json::as_str) == Some("vlm")
            || capabilities.iter().any(|cap| cap == "vision" || cap == "image");
        Self { context_window, max_tokens: None, images, reasoning: capabilities.iter().any(|cap| cap == "reasoning"), pricing: None }
    }

    fn merge(&mut self, other: Found) {
        self.context_window = other.context_window.or(self.context_window);
        self.max_tokens = other.max_tokens.or(self.max_tokens);
        self.images |= other.images;
        self.reasoning |= other.reasoning;
        if other.pricing.is_some() {
            self.pricing = other.pricing;
        }
    }
}

fn strings(value: Option<&Json>) -> Vec<String> {
    value
        .and_then(Json::as_array)
        .map(|items| items.iter().filter_map(Json::as_str).map(str::to_ascii_lowercase).collect())
        .unwrap_or_default()
}

struct OllamaShow {
    /// Generates text (not an embedding-only model).
    chat: bool,
    found: Found,
}

/// `POST /api/show`: `model_info.<arch>.context_length` and `capabilities`
/// (`completion`, `tools`, `vision`, `thinking`, `embedding`).
fn ollama_show(agent: &ureq::Agent, server: &Server, id: &str) -> Option<OllamaShow> {
    let url = format!("{}/api/show", server.native_root());
    let mut request = agent.post(&url).header("Content-Type", "application/json").header("Accept", "application/json");
    if let Some(key) = &server.api_key {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let mut response = request.send(serde_json::json!({ "model": id }).to_string()).ok()?;
    if response.status().as_u16() != 200 {
        return None;
    }
    let body: Json = serde_json::from_str(&response.body_mut().read_to_string().ok()?).ok()?;
    let context_window = body.get("model_info").and_then(Json::as_object).and_then(|info| {
        info.iter()
            .filter(|(key, _)| key.ends_with(".context_length") || key.ends_with(".num_ctx") || key.ends_with(".context_window"))
            .find_map(|(_, value)| positive(Some(value)))
    });
    let capabilities = strings(body.get("capabilities"));
    let chat = capabilities.is_empty() || capabilities.iter().any(|cap| cap == "completion");
    Some(OllamaShow {
        chat,
        found: Found {
            context_window,
            max_tokens: None,
            images: capabilities.iter().any(|cap| cap == "vision"),
            reasoning: capabilities.iter().any(|cap| cap == "thinking"),
            pricing: None,
        },
    })
}

fn lm_studio_entry<'a>(native: &'a Json, id: &str) -> Option<&'a Json> {
    native.get("data")?.as_array()?.iter().find(|entry| entry.get("id").and_then(Json::as_str) == Some(id))
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    use super::*;

    /// A one-thread HTTP server answering `routes` (`"GET /v1/models"` →
    /// body) until the test ends.
    pub(in crate::catalog) fn serve(routes: Vec<(&'static str, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut parts = line.split_whitespace();
                let key = format!("{} {}", parts.next().unwrap(), parts.next().unwrap());
                let body = String::from_utf8(body).unwrap();
                let key = if key == "POST /api/show" { format!("{key} {body}") } else { key };
                let (status, reply) = match routes.iter().find(|(route, _)| *route == key) {
                    Some((_, reply)) => ("200 OK", reply.clone()),
                    None => ("404 Not Found", String::from("{}")),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        base
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn ollama_models_use_api_show() {
        let base = serve(vec![
            ("GET /v1/models", r#"{"data":[{"id":"qwen3:8b"},{"id":"nomic-embed-text"},{"id":"llava"}]}"#.into()),
            (
                r#"POST /api/show {"model":"qwen3:8b"}"#,
                r#"{"capabilities":["completion","tools","thinking"],"model_info":{"general.architecture":"qwen3","qwen3.context_length":40960}}"#.into(),
            ),
            (r#"POST /api/show {"model":"nomic-embed-text"}"#, r#"{"capabilities":["embedding"]}"#.into()),
            (r#"POST /api/show {"model":"llava"}"#, r#"{"capabilities":["completion","vision"],"model_info":{}}"#.into()),
        ]);
        let server = Server::new(OLLAMA, Kind::Ollama, &base, Api::OpenAiResponses, None, Some(Duration::from_secs(5)));
        let models = discover(&server, &no_env).unwrap();
        let ids: Vec<_> = models.iter().map(|model| model.id.as_ref()).collect();
        assert_eq!(ids, vec!["llava", "qwen3:8b"]);
        let qwen = &models[1];
        assert_eq!(qwen.base_url.as_ref(), format!("{base}/v1"));
        assert_eq!(qwen.api, Api::OpenAiResponses);
        assert_eq!((qwen.context_window, qwen.max_tokens), (40_960, OLLAMA_MAX_TOKENS));
        assert!(qwen.thinking.is_some() && !qwen.images);
        assert!(models[0].images);
        assert_eq!(models[0].context_window, DEFAULT_CONTEXT_WINDOW);

        let pinned = |name: &str| (name == "OLLAMA_CONTEXT_LENGTH").then(|| "8192".to_owned());
        assert!(discover(&server, &pinned).unwrap().iter().all(|model| model.context_window == 8_192));
    }

    #[test]
    fn lm_studio_models_use_native_metadata() {
        let base = serve(vec![
            ("GET /v1/models", r#"{"data":[{"id":"gemma-3-12b"},{"id":"text-embedding-nomic"},{"id":"qwen2.5-coder"}]}"#.into()),
            (
                "GET /api/v0/models",
                r#"{"data":[{"id":"gemma-3-12b","type":"vlm","state":"loaded","loaded_context_length":8192,"max_context_length":131072},
                    {"id":"text-embedding-nomic","type":"embeddings"},
                    {"id":"qwen2.5-coder","type":"llm","state":"not-loaded","max_context_length":32768}]}"#
                    .into(),
            ),
        ]);
        let server = Server::new(LM_STUDIO, Kind::LmStudio, &format!("{base}/v1"), Api::OpenAiChat, None, None);
        let models = discover(&server, &no_env).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!((models[0].id.as_ref(), models[0].context_window, models[0].images), ("gemma-3-12b", 8_192, true));
        assert_eq!(models[0].max_tokens, 8_192);
        assert_eq!((models[1].id.as_ref(), models[1].context_window), ("qwen2.5-coder", 32_768));
        assert_eq!(models[1].compat.max_tokens_field, crate::types::MaxTokensField::MaxTokens);
    }

    /// A server that refuses the connection. Its port stays bound, but not
    /// listening, for the whole test: freed, another test's server could
    /// take it and answer.
    #[test]
    fn unreachable_server_is_an_error() {
        let held = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP)).unwrap();
        held.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
        let base = format!("http://{}", held.local_addr().unwrap().as_socket().unwrap());
        let server = Server::new(OLLAMA, Kind::Ollama, &base, Api::OpenAiResponses, None, None);
        assert!(discover(&server, &no_env).is_err());
        drop(held);
    }

    #[test]
    fn implicit_servers_follow_env_and_config() {
        let env = |name: &str| (name == "OLLAMA_HOST").then(|| "127.0.0.1:11500".to_owned());
        let implicit = servers(&ModelsConfig::default(), &env);
        assert_eq!(implicit.len(), 2);
        assert_eq!(implicit[0].api_root, "http://127.0.0.1:11500/v1");
        assert_eq!(implicit[1].api_root, "http://127.0.0.1:1234/v1");
        assert_eq!(implicit[0].timeout, LOOPBACK_TIMEOUT);

        let config = ModelsConfig::parse(
            "providers:\n  ollama:\n    models:\n      - id: fixed\n  box:\n    baseUrl: http://10.0.0.2:8000\n    discovery: { type: openai-models-list }\n",
        )
        .unwrap();
        let configured = servers(&config, &no_env);
        assert_eq!(configured.iter().map(|server| server.provider.as_str()).collect::<Vec<_>>(), vec!["box", LM_STUDIO]);
        assert_eq!(configured[0].api_root, "http://10.0.0.2:8000/v1");
        assert_eq!(configured[0].timeout, REMOTE_TIMEOUT);
    }

    /// Keys for the listed providers only.
    struct Keys(&'static [&'static str]);

    impl CredentialSource for Keys {
        fn resolve(&self, provider: &str) -> anyhow::Result<Option<crate::types::ResolvedAuth>> {
            Ok(self.0.contains(&provider).then(|| crate::types::ResolvedAuth {
                kind: AuthKind::ApiKey,
                token: format!("{provider}-key"),
                ..Default::default()
            }))
        }
        fn report_failure(&self, _: i64, _: crate::types::ErrorClass) {}
    }

    #[test]
    fn signed_in_catalog_providers_list_their_models() {
        let config = ModelsConfig::default();
        let env = |name: &str| (name == "LITELLM_BASE_URL").then(|| "http://gpu-box:4000/v1/".to_owned());
        let servers = catalog_servers(&config, &env, &Keys(&["deepseek", "umans", "ollama", "litellm"]));
        let ids: Vec<&str> = servers.iter().map(|server| server.provider.as_str()).collect();
        assert_eq!(ids, ["umans", "deepseek", "litellm"], "signed-in providers with a discovery rule, ollama probed implicitly");
        let litellm = &servers[2];
        assert_eq!((litellm.api_root.as_str(), litellm.models_url.as_deref()), ("http://gpu-box:4000/v1", None));
        let deepseek = &servers[1];
        assert_eq!(deepseek.models_url.as_deref(), Some("https://api.deepseek.com/v1/models"));
        assert!(deepseek.headers.contains(&("Authorization".to_owned(), "Bearer deepseek-key".to_owned())));
        let umans = &servers[0];
        assert_eq!(umans.kind, Kind::AnthropicModels);
        assert!(umans.headers.contains(&("x-api-key".to_owned(), "umans-key".to_owned())));

        // Listed ids join the bundled rows; bundled metadata wins.
        let base = serve(vec![("GET /v1/models", r#"{"data":[{"id":"deepseek-v4-pro"},{"id":"deepseek-v9"}]}"#.to_owned())]);
        let server = Server {
            models_url: Some(format!("{base}/v1/models")),
            api_root: "https://api.deepseek.com".into(),
            ..deepseek.clone()
        };
        let models = discover(&server, &|_| None).unwrap();
        let bundled = spec::provider("deepseek").unwrap().models.len();
        assert_eq!(models.len(), bundled + 1);
        let pro = models.iter().find(|model| model.id.as_ref() == "deepseek-v4-pro").unwrap();
        assert!(pro.pricing.input > 0.0);
        let new = models.iter().find(|model| model.id.as_ref() == "deepseek-v9").unwrap();
        assert_eq!((new.api, new.base_url.as_ref()), (Api::OpenAiChat, "https://api.deepseek.com"));
    }

    /// A list that gives its models' prices (CoralBricks' `/v1/models`)
    /// prices them: a model it lists is never counted as $0 for want of a
    /// bundled row. Other shapes give no price.
    #[test]
    fn a_model_list_with_prices_prices_its_models() {
        let list = r#"{"data":[
            {"id":"flash","pricing":{"currency":"USD","unit":"per_1m_tokens","input":"0.19","output":"0.60","cached_input":"0.008","cache_write":"0.00"}},
            {"id":"numbers","pricing":{"unit":"per_1m_tokens","input":1,"output":2,"cache_write":1.25}},
            {"id":"per-token","pricing":{"prompt":"0.0000003","completion":"0.0000012"}},
            {"id":"euros","pricing":{"currency":"EUR","unit":"per_1m_tokens","input":"1","output":"2"}},
            {"id":"bare"}
        ]}"#;
        let base = serve(vec![("GET /v1/models", list.to_owned())]);
        let server = Server::new("scratch-list", Kind::ModelsList, &base, Api::OpenAiChat, None, None);
        let models = discover(&server, &|_| None).unwrap();
        let price = |id: &str| models.iter().find(|model| model.id.as_ref() == id).unwrap().pricing.clone();
        assert_eq!(price("flash"), Pricing { input: 0.19, output: 0.6, cache_read: 0.008, cache_write: 0.19 }, "no cache write: written tokens pay the input price");
        assert_eq!(price("numbers"), Pricing { input: 1., output: 2., cache_read: 1., cache_write: 1.25 });
        for unpriced in ["per-token", "euros", "bare"] {
            assert_eq!(price(unpriced), Pricing::default(), "{unpriced}");
        }
    }
}
