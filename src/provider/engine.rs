//! Engine fingerprint and per-engine wire capabilities.
//!
//! The OpenAI-compatible API is a family, not one server. Sampler names,
//! structured-output dialects, and the ability to combine tools with a strict
//! response format differ by engine. Detection is metadata-only and best
//! effort; `[model] engine` pins it when a gateway hides the real server.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::probe;
use super::{Provider, endpoint_urls};

/// How long one metadata probe may take while resolving the engine. The
/// probes run concurrently, so the cost is one timeout, not one per engine.
const DETECT_TIMEOUT: Duration = Duration::from_millis(900);

/// The inference engine behind an OpenAI-compatible endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    LlamaCpp,
    Vllm,
    Sglang,
    Ollama,
    LmStudio,
    KoboldCpp,
    TabbyApi,
    Mlx,
    #[default]
    Generic,
}

impl Engine {
    /// Stable label used in config, diagnostics, and request bodies.
    pub fn label(self) -> &'static str {
        match self {
            Engine::LlamaCpp => "llama.cpp",
            Engine::Vllm => "vllm",
            Engine::Sglang => "sglang",
            Engine::Ollama => "ollama",
            Engine::LmStudio => "lmstudio",
            Engine::KoboldCpp => "koboldcpp",
            Engine::TabbyApi => "tabbyapi",
            Engine::Mlx => "mlx",
            Engine::Generic => "generic",
        }
    }

    /// Parse a configured engine name. `auto` and the empty string mean
    /// detect from server metadata.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => None,
            "llama.cpp" | "llama-cpp" | "llamacpp" | "llama" | "llama-server" => {
                Some(Engine::LlamaCpp)
            }
            "vllm" | "v-llm" => Some(Engine::Vllm),
            "sglang" | "sg-lang" => Some(Engine::Sglang),
            "ollama" => Some(Engine::Ollama),
            "lmstudio" | "lm-studio" | "lm_studio" => Some(Engine::LmStudio),
            "koboldcpp" | "kobold" => Some(Engine::KoboldCpp),
            "tabbyapi" | "tabby" => Some(Engine::TabbyApi),
            "mlx" | "mlx-lm" | "mlx_lm" => Some(Engine::Mlx),
            "generic" | "openai" | "unknown" => Some(Engine::Generic),
            _ => None,
        }
    }

    /// Resolve the engine from `[model] engine`, falling back to metadata
    /// detection when the value is empty or `auto`.
    pub async fn resolve(provider: &dyn Provider, configured: &str) -> Self {
        if let Some(engine) = Engine::parse(configured) {
            return engine;
        }
        Engine::detect(provider).await
    }

    /// Poll metadata concurrently, but consume results in `tot doctor`
    /// priority order. Dropping the stream cancels lower-priority reads.
    pub async fn detect(provider: &dyn Provider) -> Self {
        use futures_util::stream::{FuturesOrdered, StreamExt};

        let model = provider.model().trim();
        let mut mlx = model.to_ascii_lowercase().contains("mlx");
        let urls = endpoint_urls(provider.endpoint());
        let candidates = [
            Self::LlamaCpp,
            Self::Ollama,
            Self::Vllm,
            Self::Sglang,
            Self::LmStudio,
            Self::KoboldCpp,
            Self::TabbyApi,
        ];
        let mut probes: FuturesOrdered<_> = candidates
            .into_iter()
            .map(|engine| engine.fingerprint(provider, model, &urls))
            .collect();
        while let Some(result) = probes.next().await {
            match result {
                Some(Self::Mlx) => mlx = true,
                Some(engine) => return engine,
                None => {}
            }
        }
        if mlx { Self::Mlx } else { Self::Generic }
    }

    async fn fingerprint(
        self,
        provider: &dyn Provider,
        model: &str,
        urls: &super::EndpointUrls,
    ) -> Option<Self> {
        let get = async |url: String| {
            probe::get_json_with_timeout(provider, &url, DETECT_TIMEOUT)
                .await
                .ok()
        };
        let matched = match self {
            Self::LlamaCpp => tokio::time::timeout(DETECT_TIMEOUT, probe::llama_props(provider))
                .await
                .ok()?
                .is_ok(),
            Self::Ollama if !model.is_empty() => {
                tokio::time::timeout(DETECT_TIMEOUT, probe::ollama_show(provider, model))
                    .await
                    .ok()?
                    .is_ok()
            }
            Self::Vllm => {
                let models = get(format!("{}/models", urls.api)).await?;
                if has_vllm_signature(&models)
                    && probe::get_ok_with_timeout(
                        provider,
                        &format!("{}/health", urls.root),
                        DETECT_TIMEOUT,
                    )
                    .await
                {
                    return Some(self);
                }
                // MLX is a last resort, not a higher-priority vLLM match.
                return entries_name_mlx(Some(&models)).then_some(Self::Mlx);
            }
            Self::Sglang => {
                let value = get(format!("{}/server_info", urls.root)).await?;
                ["max_context_length", "context_length", "version"]
                    .iter()
                    .any(|key| value.get(*key).is_some())
            }
            Self::LmStudio => {
                let value = get(format!("{}/api/v1/models", urls.root)).await?;
                value["data"]
                    .as_array()
                    .or_else(|| value["models"].as_array())?
                    .iter()
                    .any(|entry| {
                        entry.get("max_context_length").is_some()
                            || entry.get("loaded_context_length").is_some()
                    })
            }
            Self::KoboldCpp => {
                let value = get(format!("{}/api/extra/version", urls.root)).await?;
                value["result"]
                    .as_str()?
                    .to_ascii_lowercase()
                    .contains("kobold")
            }
            Self::TabbyApi => {
                let value = get(format!("{}/model", urls.api)).await?;
                value["parameters"].is_object()
            }
            _ => return None,
        };
        matched.then_some(self)
    }

    /// Fields the engine maps with a known wire name. `None` means the field
    /// is not sent (and `tot doctor` warns). `repeat_penalty` is renamed per
    /// engine; vLLM and SGLang call it `repetition_penalty`.
    pub fn sampler_key(self, field: super::sampler::SamplerField) -> Option<&'static str> {
        use super::sampler::SamplerField as F;
        use Engine::*;
        match field {
            F::Temperature => Some("temperature"),
            F::TopP => Some("top_p"),
            F::TopK if matches!(self, LlamaCpp | Vllm | Sglang) => Some("top_k"),
            F::MinP if !matches!(self, Ollama | Mlx | Generic) => Some("min_p"),
            F::RepeatPenalty if matches!(self, Vllm | Sglang | TabbyApi) => {
                Some("repetition_penalty")
            }
            F::RepeatPenalty if matches!(self, LlamaCpp | Ollama | LmStudio | KoboldCpp) => {
                Some("repeat_penalty")
            }
            F::DryMultiplier | F::DryBase | F::XtcProbability
                if matches!(self, LlamaCpp | KoboldCpp) =>
            {
                Some(match field {
                    F::DryBase => "dry_base",
                    F::XtcProbability => "xtc_probability",
                    _ => "dry_multiplier",
                })
            }
            F::Seed if !matches!(self, Generic) => Some("seed"),
            _ => None,
        }
    }

    /// Structured-output dialect this engine understands. `None` means no
    /// grammar backend: the harness falls back to the repair loop.
    pub fn structured_output(self) -> StructuredOutput {
        match self {
            Engine::LlamaCpp => StructuredOutput::Grammar,
            Engine::Vllm | Engine::Sglang => StructuredOutput::JsonSchema,
            Engine::KoboldCpp => StructuredOutput::KoboldGrammar,
            Engine::Ollama | Engine::LmStudio => StructuredOutput::JsonSchema,
            Engine::TabbyApi | Engine::Mlx => StructuredOutput::None,
            Engine::Generic => StructuredOutput::Unknown,
        }
    }

    /// Whether a strict response format can ride on the same request as
    /// `tools[]`. llama.cpp rejects a custom grammar with tools (issue #30377
    /// documents the reasoning loop), and the other engines that only proxy
    /// `response_format` do not document both together.
    pub fn supports_tools_with_strict_output(self) -> bool {
        matches!(self, Engine::Vllm | Engine::Sglang | Engine::KoboldCpp)
    }
}

fn has_vllm_signature(value: &serde_json::Value) -> bool {
    value["data"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["max_model_len"].as_u64().is_some_and(|n| n > 0))
    })
}

/// Structured-output capability recorded in the `tot doctor` manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructuredOutput {
    /// JSON Schema (`response_format` / `structured_outputs`).
    JsonSchema,
    /// GBNF grammar.
    Grammar,
    /// KoboldCpp's `/api/extra/json_to_grammar` endpoint.
    KoboldGrammar,
    /// No grammar backend.
    None,
    /// The server did not identify itself.
    Unknown,
}

impl StructuredOutput {
    pub fn label(self) -> &'static str {
        match self {
            StructuredOutput::JsonSchema => "json_schema",
            StructuredOutput::Grammar | StructuredOutput::KoboldGrammar => "grammar",
            StructuredOutput::None => "none",
            StructuredOutput::Unknown => "unknown",
        }
    }

    pub fn usable(self) -> bool {
        !matches!(self, StructuredOutput::None | StructuredOutput::Unknown)
    }
}

pub(crate) fn entries_name_mlx(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(|value| value["data"].as_array())
        .is_some_and(|items| {
            items.iter().any(|item| {
                item["id"]
                    .as_str()
                    .is_some_and(|id| id.to_ascii_lowercase().contains("mlx"))
                    || item["owned_by"]
                        .as_str()
                        .is_some_and(|owner| owner.eq_ignore_ascii_case("mlx"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_names_parse_with_aliases_and_auto() {
        assert_eq!(Engine::parse("auto"), None);
        assert_eq!(Engine::parse(""), None);
        assert_eq!(Engine::parse("llama.cpp"), Some(Engine::LlamaCpp));
        assert_eq!(Engine::parse("llama-server"), Some(Engine::LlamaCpp));
        assert_eq!(Engine::parse("vLLM"), Some(Engine::Vllm));
        assert_eq!(Engine::parse("sglang"), Some(Engine::Sglang));
        assert_eq!(Engine::parse("lm-studio"), Some(Engine::LmStudio));
        assert_eq!(Engine::parse("mlx-lm"), Some(Engine::Mlx));
        assert_eq!(Engine::parse("unknown-name"), None);
    }

    #[test]
    fn sampler_and_structured_capabilities_match_the_documented_engines() {
        use super::super::sampler::SamplerField;
        assert_eq!(
            Engine::LlamaCpp.sampler_key(SamplerField::RepeatPenalty),
            Some("repeat_penalty")
        );
        assert_eq!(
            Engine::Vllm.sampler_key(SamplerField::RepeatPenalty),
            Some("repetition_penalty")
        );
        assert_eq!(Engine::Vllm.sampler_key(SamplerField::MinP), Some("min_p"));
        assert_eq!(Engine::Ollama.sampler_key(SamplerField::MinP), None);
        assert_eq!(Engine::Mlx.sampler_key(SamplerField::DryMultiplier), None);
        assert_eq!(Engine::Mlx.structured_output(), StructuredOutput::None);
        assert_eq!(Engine::LlamaCpp.structured_output().label(), "grammar");
        assert_eq!(Engine::Vllm.structured_output().label(), "json_schema");
        assert!(!Engine::LlamaCpp.supports_tools_with_strict_output());
        assert!(Engine::Vllm.supports_tools_with_strict_output());
    }

    async fn provider_for(app: axum::Router) -> super::super::OpenAiCompatProvider {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = crate::config::ModelConfig {
            endpoint,
            ..Default::default()
        };
        super::super::OpenAiCompatProvider::new(&config, "served-model").unwrap()
    }

    #[tokio::test]
    async fn detection_preserves_precedence_when_lower_priority_answers_first() {
        use axum::routing::get;
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let wait = started.clone();
        let app = axum::Router::new()
            .route(
                "/props",
                get(move || async move {
                    wait.notified().await;
                    axum::Json(serde_json::json!({"total_slots": 2}))
                }),
            )
            .route(
                "/server_info",
                get(move || async move {
                    started.notify_one();
                    axum::Json(serde_json::json!({"version":"1"}))
                }),
            );
        let provider = provider_for(app).await;
        assert_eq!(Engine::detect(&provider).await, Engine::LlamaCpp);
    }

    #[tokio::test]
    async fn detection_skips_unneeded_health_and_reuses_metadata_cache() {
        use std::sync::{Arc, Mutex};
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
            use axum::response::IntoResponse;
            seen.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/v1/models" => {
                    axum::Json(serde_json::json!({"data":[{"id":"mlx-example"}]})).into_response()
                }
                _ => axum::http::StatusCode::NOT_FOUND.into_response(),
            }
        });
        let provider = provider_for(app).await;
        probe::metadata_cycle(async {
            assert_eq!(Engine::detect(&provider).await, Engine::Mlx);
            assert_eq!(Engine::detect(&provider).await, Engine::Mlx);
        })
        .await;
        let requests = requests.lock().unwrap();
        assert_eq!(requests.iter().filter(|p| *p == "/v1/models").count(), 1);
        assert!(!requests.iter().any(|p| p == "/health"));
    }
}
