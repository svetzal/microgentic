//! The context window Microgentic accounts against, and where it came from.
//!
//! The accounting window feeds measurement: the ledger's known-window
//! utilization and pressure band, the guidance budget, the context panel and
//! the status gauge. It never sets Ollama's `num_ctx`: that stays the explicit
//! `--context-window-tokens` value or the model table entry, exactly as
//! before, so a discovered window cannot make Ollama allocate a larger cache.
//! Run policies that read the window (compaction, file observation budgets,
//! stall projections, conversation trimming) also keep the configured value.
use crate::agent::Provider;
use mojentic::llm::gateway::ModelContextWindow;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::time::{Duration, Instant};

/// How long discovery may take before the run falls back.
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Where the accounting window came from, in order of precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource {
    /// `--context-window-tokens`.
    Explicit,
    /// The provider's model metadata.
    Provider,
    /// Microgentic's table of known models.
    FallbackTable,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextWindow {
    pub tokens: Option<usize>,
    pub source: WindowSource,
    /// The provider field, when the provider gave the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Why discovery did not give the window, when it was tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_error: Option<String>,
    /// How long discovery took, when it was tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_ms: Option<u64>,
    /// Reused from an earlier exchange of the same conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    /// The larger window the source gave, when the `num_ctx` that Ollama
    /// receives is smaller and so sets the real limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_tokens: Option<usize>,
}

impl ContextWindow {
    /// The window known without asking the provider.
    pub fn configured(explicit: Option<usize>, table: Option<usize>) -> Self {
        let (tokens, source) = match (explicit, table) {
            (Some(tokens), _) => (Some(tokens), WindowSource::Explicit),
            (None, Some(tokens)) => (Some(tokens), WindowSource::FallbackTable),
            (None, None) => (None, WindowSource::Unknown),
        };
        Self {
            tokens,
            source,
            field: None,
            discovery_error: None,
            discovery_ms: None,
            cached: false,
            advertised_tokens: None,
        }
    }

    /// Ollama runs a request with the `num_ctx` it sends, so a larger
    /// advertised window is not usable. Keep the advertised size for the
    /// record and account against `num_ctx`.
    pub fn within_num_ctx(self, num_ctx: usize) -> Self {
        match self.tokens {
            Some(tokens) if num_ctx > 0 && tokens > num_ctx => Self {
                tokens: Some(num_ctx),
                advertised_tokens: Some(tokens),
                ..self
            },
            _ => self,
        }
    }

    /// Ask the provider unless an explicit window was given. A provider
    /// answer beats the table; a failure keeps the configured window and
    /// records why.
    ///
    /// ```no_run
    /// use adaptive_agent_harness::{agent::Provider, context_window::ContextWindow};
    ///
    /// # async fn example() {
    /// let window = ContextWindow::configured(None, Some(32_768))
    ///     .discover(Provider::Ollama, "qwen3.8:27b-mxfp8")
    ///     .await;
    /// # }
    /// ```
    pub async fn discover(self, provider: Provider, model: &str) -> Self {
        #[cfg(test)]
        if let Ok(io) = crate::outcome_test_io::ACTIVE.try_with(std::sync::Arc::clone) {
            use mojentic::llm::gateway::LlmGateway;
            return crate::test_clock::ACTIVE
                .scope(
                    io.discovery_clock.clone(),
                    self.discover_within(io.get_model_context_window(model), DISCOVERY_TIMEOUT),
                )
                .await;
        }
        #[cfg(all(
            feature = "termination-test-provider",
            microgentic_termination_test_build,
            unix
        ))]
        if let Some(gateway) =
            crate::tui_test_provider::gateway(tokio_util::sync::CancellationToken::new())
        {
            return self
                .discover_within(gateway.get_model_context_window(model), DISCOVERY_TIMEOUT)
                .await;
        }
        let lookup = async { provider.gateway()?.get_model_context_window(model).await };
        self.discover_within(lookup, DISCOVERY_TIMEOUT).await
    }

    async fn discover_within(
        self,
        lookup: impl Future<Output = mojentic::error::Result<Option<ModelContextWindow>>>,
        limit: Duration,
    ) -> Self {
        if self.source == WindowSource::Explicit {
            return self;
        }
        let (answer, elapsed) = timed_lookup(limit, lookup).await;
        let discovery_ms = Some(elapsed.as_millis() as u64);
        match answer {
            Some(Ok(Some(found))) => {
                let (tokens, field) = accounted(found);
                Self {
                    tokens: Some(tokens),
                    source: WindowSource::Provider,
                    field: Some(field),
                    discovery_error: None,
                    discovery_ms,
                    cached: false,
                    advertised_tokens: None,
                }
            }
            Some(Ok(None)) => Self {
                discovery_error: Some(
                    "the provider does not advertise a window for this model".into(),
                ),
                discovery_ms,
                ..self
            },
            Some(Err(error)) => Self {
                discovery_error: Some(error.to_string()),
                discovery_ms,
                ..self
            },
            None => Self {
                discovery_error: Some(format!("no answer within {} ms", limit.as_millis())),
                discovery_ms,
                ..self
            },
        }
    }
}

async fn timed_lookup<F: Future>(limit: Duration, lookup: F) -> (Option<F::Output>, Duration) {
    #[cfg(test)]
    if let Ok(clock) = crate::test_clock::ACTIVE.try_with(std::sync::Arc::clone) {
        let started = clock.now();
        let answer = crate::test_clock::timeout(limit, lookup).await;
        return (answer.ok(), clock.now() - started);
    }
    let started = Instant::now();
    let answer = tokio::time::timeout(limit, lookup).await;
    (answer.ok(), started.elapsed())
}

/// The window Microgentic accounts against and the provider field it came
/// from. An Ollama model's configured `num_ctx` parameter wins over its
/// advertised maximum, because Ollama runs the model with it when a request
/// does not set `num_ctx`; otherwise the advertised maximum stands, from
/// oMLX's `max_model_len` or Ollama's `model_info.<arch>.context_length`.
fn accounted(window: ModelContextWindow) -> (usize, String) {
    match window.model_num_ctx {
        Some(num_ctx) => (num_ctx, "parameters.num_ctx".into()),
        None => (window.max_context_tokens.get(), window.field),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome_test_io::{ACTIVE, OutcomeIo};
    use crate::project_io::memory::MemoryProject;
    use mojentic::error::MojenticError;
    use std::num::NonZeroUsize;
    use std::sync::{Arc, Mutex};

    fn advertised(tokens: usize, field: &str) -> ModelContextWindow {
        ModelContextWindow {
            max_context_tokens: NonZeroUsize::new(tokens).unwrap(),
            field: field.into(),
            model_num_ctx: None,
        }
    }

    fn gateway(
        lookup: impl Future<Output = mojentic::Result<Option<ModelContextWindow>>> + Send + 'static,
    ) -> Arc<OutcomeIo> {
        let lookup = Mutex::new(Some(lookup));
        Arc::new(OutcomeIo {
            run_io: MemoryProject::new().run_io(),
            state: Default::default(),
            tool_root: Default::default(),
            streams: Default::default(),
            calls: Default::default(),
            discoveries: Default::default(),
            discovery_clock: Arc::default(),
            stdin: None,
            metadata: Box::new(move || {
                Box::pin(lookup.lock().unwrap().take().expect("one metadata lookup"))
            }),
            requests: Default::default(),
            metadata_models: Default::default(),
        })
    }

    async fn discover(
        window: ContextWindow,
        answer: mojentic::Result<Option<ModelContextWindow>>,
    ) -> ContextWindow {
        ACTIVE
            .scope(
                gateway(std::future::ready(answer)),
                window.discover(Provider::Omlx, "m"),
            )
            .await
    }

    #[tokio::test]
    async fn an_explicit_window_skips_lookup_and_timing() {
        let configured = ContextWindow::configured(Some(8_192), Some(262_144));
        let io = gateway(async { panic!("an explicit window must skip metadata lookup") });
        let discovered = ACTIVE
            .scope(io.clone(), configured.clone().discover(Provider::Omlx, "m"))
            .await;
        assert_eq!(discovered, configured);
        assert!(io.metadata_models.lock().unwrap().is_empty());
        assert!(io.discovery_clock.requested().is_empty());
    }

    #[tokio::test]
    async fn a_provider_window_keeps_the_field_and_exact_elapsed_time() {
        let (respond, response) = tokio::sync::oneshot::channel();
        let io = gateway(async { Ok(Some(response.await.unwrap())) });
        io.discovery_clock.advance(Duration::from_secs(8));
        let discovery = ACTIVE.scope(
            io.clone(),
            ContextWindow::configured(None, Some(262_144)).discover(Provider::Omlx, "m"),
        );
        tokio::pin!(discovery);
        assert!(futures::poll!(&mut discovery).is_pending());
        io.discovery_clock.advance(Duration::from_millis(37));
        respond.send(advertised(131_072, "max_model_len")).unwrap();
        let std::task::Poll::Ready(discovered) = futures::poll!(&mut discovery) else {
            panic!("discovery must finish when the provider responds");
        };
        assert_eq!(
            discovered,
            ContextWindow {
                tokens: Some(131_072),
                source: WindowSource::Provider,
                field: Some("max_model_len".into()),
                discovery_ms: Some(37),
                ..ContextWindow::configured(None, None)
            }
        );
    }

    #[tokio::test]
    async fn missing_or_failed_metadata_keeps_the_configured_window() {
        let table = discover(ContextWindow::configured(None, Some(262_144)), Ok(None)).await;
        assert_eq!(
            (table.tokens, table.source),
            (Some(262_144), WindowSource::FallbackTable)
        );
        assert!(
            table
                .discovery_error
                .unwrap()
                .contains("does not advertise")
        );

        let unknown = discover(
            ContextWindow::configured(None, None),
            Err(MojenticError::GatewayError(
                "Failed to show model m: 404 Not Found".into(),
            )),
        )
        .await;
        assert_eq!(
            (unknown.tokens, unknown.source),
            (None, WindowSource::Unknown)
        );
        assert!(
            unknown
                .discovery_error
                .as_deref()
                .unwrap()
                .contains("404 Not Found")
        );
    }

    #[tokio::test]
    async fn an_ollama_num_ctx_parameter_wins_because_the_model_runs_with_it() {
        let both = discover(
            ContextWindow::configured(None, None),
            Ok(Some(ModelContextWindow {
                model_num_ctx: Some(32_768),
                ..advertised(262_144, "model_info.qwen4_exp.context_length")
            })),
        )
        .await;
        assert_eq!(
            (both.tokens, both.field.as_deref()),
            (Some(32_768), Some("parameters.num_ctx"))
        );

        let only_num_ctx = discover(
            ContextWindow::configured(None, None),
            Ok(Some(ModelContextWindow {
                model_num_ctx: Some(8_192),
                ..advertised(8_192, "parameters.num_ctx")
            })),
        )
        .await;
        assert_eq!(
            (only_num_ctx.tokens, only_num_ctx.field.as_deref()),
            (Some(8_192), Some("parameters.num_ctx"))
        );

        let length_only = discover(
            ContextWindow::configured(None, None),
            Ok(Some(advertised(
                262_144,
                "model_info.qwen4_exp.context_length",
            ))),
        )
        .await;
        assert_eq!(
            (length_only.tokens, length_only.field.as_deref()),
            (Some(262_144), Some("model_info.qwen4_exp.context_length"))
        );
    }

    #[test]
    fn ollama_accounts_against_the_num_ctx_it_sends() {
        let advertised = ContextWindow {
            tokens: Some(262_144),
            source: WindowSource::Provider,
            ..ContextWindow::configured(None, None)
        };
        let capped = advertised.clone().within_num_ctx(32_768);
        assert_eq!(capped.tokens, Some(32_768));
        assert_eq!(capped.advertised_tokens, Some(262_144));
        assert_eq!(capped.source, WindowSource::Provider);
        assert_eq!(advertised.clone().within_num_ctx(524_288), advertised);
        let unknown = ContextWindow::configured(None, None);
        assert_eq!(unknown.clone().within_num_ctx(32_768), unknown);
    }

    #[tokio::test]
    async fn a_silent_provider_times_out_and_falls_back() {
        let io = gateway(std::future::pending());
        let discovery = ACTIVE.scope(
            io.clone(),
            ContextWindow::configured(None, Some(262_144)).discover(Provider::Omlx, "m"),
        );
        tokio::pin!(discovery);

        assert!(futures::poll!(&mut discovery).is_pending());
        assert_eq!(*io.metadata_models.lock().unwrap(), ["m"]);
        io.discovery_clock.advance(Duration::from_millis(1_999));
        assert!(
            futures::poll!(&mut discovery).is_pending(),
            "discovery must stay pending one millisecond before the deadline"
        );
        io.discovery_clock.advance(Duration::from_millis(1));
        let std::task::Poll::Ready(window) = futures::poll!(&mut discovery) else {
            panic!("discovery must finish at the deadline");
        };

        assert_eq!(window.tokens, Some(262_144));
        assert_eq!(window.source, WindowSource::FallbackTable);
        assert_eq!(window.discovery_ms, Some(2_000));
        assert_eq!(
            window.discovery_error.as_deref(),
            Some("no answer within 2000 ms")
        );
    }
}
