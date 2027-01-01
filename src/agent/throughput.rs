//! Recorded model throughput and how long it says a call may take.

use super::Provider;
use crate::project_io::ProjectFiles;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

const DEFAULT_THROUGHPUT_TPS: f64 = 1.0;
pub(super) const MODEL_PROGRESS_WARMUP_SECONDS: f64 = 60.0;
pub(super) const MODEL_PROGRESS_TOOL_JSON_SLACK_SECONDS: f64 = 120.0;
pub(super) const MODEL_PROGRESS_VARIANCE_MULTIPLIER: f64 = 2.0;

#[derive(Debug, Clone, Serialize)]
pub(super) struct ModelProgressProjection {
    pub(super) conservative_tokens_per_second: f64,
    pub(super) sample_count: usize,
    pub(super) expected_max_seconds: f64,
    pub(super) allowed_seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ThroughputSample {
    #[serde(serialize_with = "crate::timestamps::serialize")]
    pub(super) timestamp: jiff::Timestamp,
    pub(super) model: String,
    pub(super) provider: String,
    pub(super) host_signature: String,
    pub(super) context_band: String,
    pub(super) packet_type: String,
    pub(super) expected_output_tokens: usize,
    pub(super) turn: usize,
    pub(super) llm_call_depth: usize,
    pub(super) prompt_eval_count: Option<u64>,
    pub(super) prompt_eval_duration_ns: Option<u64>,
    pub(super) eval_count: u64,
    pub(super) eval_duration_ns: u64,
    pub(super) tokens_per_second: f64,
}

/// How long a call may take, from samples that already match it.
pub(super) fn model_progress_projection(
    samples: &[ThroughputSample],
    expected_output_tokens: usize,
) -> ModelProgressProjection {
    let conservative_tokens_per_second = percentile(
        samples
            .iter()
            .map(|sample| sample.tokens_per_second)
            .collect::<Vec<_>>(),
        0.05,
    )
    .unwrap_or(DEFAULT_THROUGHPUT_TPS);
    let expected_max_seconds = MODEL_PROGRESS_WARMUP_SECONDS
        + (expected_output_tokens as f64 / conservative_tokens_per_second)
        + MODEL_PROGRESS_TOOL_JSON_SLACK_SECONDS;
    let allowed_seconds = expected_max_seconds * MODEL_PROGRESS_VARIANCE_MULTIPLIER;
    ModelProgressProjection {
        conservative_tokens_per_second,
        sample_count: samples.len(),
        expected_max_seconds,
        allowed_seconds,
    }
}

pub(super) fn append_throughput_sample(
    files: &dyn ProjectFiles,
    path: &Path,
    sample: &ThroughputSample,
) -> Result<()> {
    let mut line = serde_json::to_vec(sample)?;
    line.push(b'\n');
    files
        .append(path, &line)
        .with_context(|| format!("opening throughput registry {}", path.display()))
}

pub(super) fn read_throughput_samples(
    files: &dyn ProjectFiles,
    path: &Path,
) -> Vec<ThroughputSample> {
    files
        .read_to_string(path)
        .map(|content| parse_throughput_samples(&content))
        .unwrap_or_default()
}

/// The samples in registry text, skipping lines that do not parse.
fn parse_throughput_samples(content: &str) -> Vec<ThroughputSample> {
    content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

pub(super) fn matching_throughput_samples(
    samples: Vec<ThroughputSample>,
    provider: Provider,
    model: &str,
    context_band: &str,
    host_signature: &str,
) -> Vec<ThroughputSample> {
    samples
        .into_iter()
        .filter(|sample| {
            sample.model == model
                && sample.provider == provider.as_str()
                && sample.host_signature == host_signature
                && sample.context_band == context_band
        })
        .collect()
}

fn percentile(mut values: Vec<f64>, quantile: f64) -> Option<f64> {
    values.retain(|value| value.is_finite() && *value > 0.0);
    if values.is_empty() {
        return None;
    }
    values.sort_by(|left, right| left.total_cmp(right));
    let index = ((values.len() - 1) as f64 * quantile.clamp(0.0, 1.0)).floor() as usize;
    values.get(index).copied()
}

pub(super) fn host_signature() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A `same-model` sample from the `green` band of a host named `host`.
#[cfg(test)]
pub(super) fn throughput_record(provider: &str, tokens_per_second: f64) -> ThroughputSample {
    ThroughputSample {
        timestamp: jiff::Timestamp::UNIX_EPOCH,
        model: "same-model".into(),
        provider: provider.into(),
        host_signature: "host".into(),
        context_band: "green".into(),
        packet_type: "narrow-patch".into(),
        expected_output_tokens: 128,
        turn: 1,
        llm_call_depth: 1,
        prompt_eval_count: None,
        prompt_eval_duration_ns: None,
        eval_count: 20,
        eval_duration_ns: 1_000_000_000,
        tokens_per_second,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throughput_lookup_isolates_providers_even_for_the_same_model() {
        let registry = format!(
            "{}\nnot a sample\n{}\n",
            serde_json::to_string(&throughput_record("omlx", 10.0)).unwrap(),
            serde_json::to_string(&throughput_record("ollama", 20.0)).unwrap(),
        );
        for (provider, speed) in [(Provider::Omlx, 10.0), (Provider::Ollama, 20.0)] {
            let samples = matching_throughput_samples(
                parse_throughput_samples(&registry),
                provider,
                "same-model",
                "green",
                "host",
            );
            assert_eq!(samples.len(), 1);
            assert_eq!(samples[0].tokens_per_second, speed);
        }
        for (model, band, host) in [
            ("other-model", "green", "host"),
            ("same-model", "red", "host"),
            ("same-model", "green", "other-host"),
        ] {
            assert!(
                matching_throughput_samples(
                    parse_throughput_samples(&registry),
                    Provider::Omlx,
                    model,
                    band,
                    host,
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn projection_uses_the_slow_end_of_matching_samples_or_the_default_rate() {
        let samples = [
            throughput_record("omlx", 40.0),
            throughput_record("omlx", 20.0),
        ];
        let known = model_progress_projection(&samples, 200);
        assert_eq!(known.conservative_tokens_per_second, 20.0);
        assert_eq!(known.sample_count, 2);
        assert_eq!(known.expected_max_seconds, 190.0);
        assert_eq!(known.allowed_seconds, 380.0);

        let unknown = model_progress_projection(&[], 200);
        assert_eq!(unknown.conservative_tokens_per_second, 1.0);
        assert_eq!(unknown.allowed_seconds, 760.0);
    }
}
