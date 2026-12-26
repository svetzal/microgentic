//! Where a run's model gateways come from.
//!
//! Callers take [`ModelGateways`] from their `RunIo`. The shipped
//! [`ProviderGateways`] builds the provider clients; the suite that runs on
//! every build passes in scripted ones and follows the same path.
use crate::agent::Provider;
use crate::openai_compatible::{Dialect, OpenAiCompatibleGateway};
use crate::recovery::{Evidence, RecoverySettings, WorkerGateway};
use anyhow::Result;
use async_trait::async_trait;
use mojentic::llm::LlmGateway;
use mojentic::llm::gateways::{OllamaGateway, OmlxGateway};
use mojentic::llm::recovery::RecoveryCall;
use std::ffi::OsString;
use std::fmt::Debug;
use std::sync::Arc;

#[async_trait]
pub(crate) trait ModelGateways: Debug + Send + Sync {
    /// The provider's gateway for calls outside the worker's recovery path:
    /// model listing, context-window discovery and session intent summaries.
    fn direct(&self, provider: Provider) -> mojentic::error::Result<Arc<dyn LlmGateway>>;

    /// The gateway an agent run works through, which records its requests in
    /// `evidence` and stops when `call` is cancelled.
    async fn worker(
        &self,
        provider: Provider,
        settings: &RecoverySettings,
        call: RecoveryCall,
        evidence: Arc<Evidence>,
    ) -> Result<Arc<dyn LlmGateway>>;
}

/// The model providers. Both kinds of gateway read the same host and key
/// environment variables.
#[derive(Debug)]
pub(crate) struct ProviderGateways {
    /// Look up one environment variable.
    pub(crate) variable: fn(&str) -> Option<OsString>,
}

impl ProviderGateways {
    fn compatible(&self, dialect: Dialect) -> OpenAiCompatibleGateway {
        OpenAiCompatibleGateway::from_variables(dialect, self.variable)
    }
}

#[async_trait]
impl ModelGateways for ProviderGateways {
    fn direct(&self, provider: Provider) -> mojentic::error::Result<Arc<dyn LlmGateway>> {
        #[cfg(all(
            feature = "termination-test-provider",
            microgentic_termination_test_build,
            unix
        ))]
        if let Some(gateway) = crate::tui_test_provider::gateway(self.variable, Default::default())
        {
            return Ok(Arc::from(gateway));
        }
        Ok(match provider {
            Provider::Omlx => Arc::new(OmlxGateway::new()),
            Provider::Ollama => Arc::new(OllamaGateway::new()),
            Provider::Vllm => Arc::new(self.compatible(Dialect::Vllm).direct()?),
            Provider::Lmstudio => Arc::new(self.compatible(Dialect::Lmstudio).direct()?),
        })
    }

    async fn worker(
        &self,
        provider: Provider,
        settings: &RecoverySettings,
        call: RecoveryCall,
        evidence: Arc<Evidence>,
    ) -> Result<Arc<dyn LlmGateway>> {
        #[cfg(all(
            feature = "termination-test-provider",
            microgentic_termination_test_build,
            unix
        ))]
        let cancellation = call.cancellation.clone();
        let gateway: Box<dyn LlmGateway> = match provider {
            Provider::Omlx => Box::new(WorkerGateway::recovering(
                OmlxGateway::new(),
                settings,
                call,
                evidence,
            )?),
            Provider::Ollama => Box::new(WorkerGateway::recovering(
                OllamaGateway::new(),
                settings,
                call,
                evidence,
            )?),
            Provider::Vllm => Box::new(WorkerGateway::recovering(
                self.compatible(Dialect::Vllm),
                settings,
                call,
                evidence,
            )?),
            Provider::Lmstudio => Box::new(WorkerGateway::recovering(
                self.compatible(Dialect::Lmstudio),
                settings,
                call,
                evidence,
            )?),
        };
        #[cfg(all(
            feature = "termination-test-provider",
            microgentic_termination_test_build,
            unix
        ))]
        let gateway = {
            let gateway = crate::termination_test_provider::override_gateway(
                self.variable,
                gateway,
                cancellation.clone(),
            )
            .await?;
            crate::tui_test_provider::gateway(self.variable, cancellation).unwrap_or(gateway)
        };
        Ok(Arc::from(gateway))
    }
}
