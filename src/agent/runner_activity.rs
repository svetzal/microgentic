//! Evidence that a model runner on this host is busy: its processes and the
//! accelerator's utilization, read through [`ProjectCommands`].

use super::Provider;
use crate::project_io::{CommandRequest, ProjectCommands};
use serde::Serialize;
use std::time::Duration;

const RUNNER_SAMPLE_TIMEOUT_SECONDS: u64 = 3;
const MACMON_SAMPLE_TIMEOUT_SECONDS: u64 = 5;

#[derive(Debug, Clone, Serialize)]
pub(super) struct RunnerActivitySample {
    pub(super) source: String,
    pub(super) process_active: Option<bool>,
    pub(super) model_loaded: Option<bool>,
    pub(super) accelerator_resident: Option<bool>,
    pub(super) accelerator_label: Option<String>,
    pub(super) gpu_utilization_percent: Option<f64>,
    pub(super) raw_summary: Option<String>,
    pub(super) error: Option<String>,
}

impl RunnerActivitySample {
    // Missing telemetry cannot establish inactivity, especially across containers.
    // Require every activity channel to be affirmative, error-free negative evidence.
    pub(super) fn has_inactivity_evidence(&self) -> bool {
        self.error.is_none()
            && self.process_active == Some(false)
            && self.model_loaded == Some(false)
            && self.accelerator_resident == Some(false)
            && self.gpu_utilization_percent == Some(0.0)
    }

    pub(super) fn has_activity_evidence(&self) -> bool {
        self.process_active == Some(true)
            || self.model_loaded == Some(true)
            || self.accelerator_resident == Some(true)
            || self
                .gpu_utilization_percent
                .is_some_and(|utilization| utilization > 0.0)
    }
}

pub(super) async fn sample_runner_activity(
    commands: &dyn ProjectCommands,
    provider: Provider,
) -> RunnerActivitySample {
    let mut sample = RunnerActivitySample {
        source: format!("{} process", provider.as_str()),
        process_active: sample_process_active(commands, provider).await,
        model_loaded: None,
        accelerator_resident: None,
        accelerator_label: None,
        gpu_utilization_percent: None,
        raw_summary: None,
        error: None,
    };
    if sample.gpu_utilization_percent.is_none() {
        if let Some(utilization) = sample_nvidia_gpu_utilization(commands).await {
            sample.source.push_str("+nvidia-smi");
            sample.gpu_utilization_percent = Some(utilization);
        } else if let Some(utilization) = sample_rocm_gpu_utilization(commands).await {
            sample.source.push_str("+rocm-smi");
            sample.gpu_utilization_percent = Some(utilization);
        } else if let Some(utilization) = sample_macmon_gpu_utilization(commands).await {
            sample.source.push_str("+macmon");
            sample.gpu_utilization_percent = Some(utilization);
        } else if let Some(utilization) = sample_powermetrics_gpu_utilization(commands).await {
            sample.source.push_str("+powermetrics");
            sample.gpu_utilization_percent = Some(utilization);
        }
    }
    sample
}

async fn sample_process_active(commands: &dyn ProjectCommands, provider: Provider) -> Option<bool> {
    command_output(
        commands,
        "pgrep",
        &[
            "-fl",
            match provider {
                Provider::Omlx => "omlx",
                Provider::Ollama => "ollama runner",
                Provider::Vllm => "vllm",
                Provider::Lmstudio => "LM Studio|lmstudio|llmster",
            },
        ],
    )
    .await
    .ok()
    .map(|output| !output.trim().is_empty())
}

async fn sample_nvidia_gpu_utilization(commands: &dyn ProjectCommands) -> Option<f64> {
    command_output(
        commands,
        "nvidia-smi",
        &[
            "--query-gpu=utilization.gpu",
            "--format=csv,noheader,nounits",
        ],
    )
    .await
    .ok()
    .and_then(|output| parse_max_number(&output))
}

async fn sample_rocm_gpu_utilization(commands: &dyn ProjectCommands) -> Option<f64> {
    command_output(commands, "rocm-smi", &["--showuse"])
        .await
        .ok()
        .and_then(|output| parse_first_percent_for_keyword(&output, "GPU"))
}

async fn sample_macmon_gpu_utilization(commands: &dyn ProjectCommands) -> Option<f64> {
    if std::env::consts::OS != "macos" {
        return None;
    }
    command_output_with_timeout(
        commands,
        "macmon",
        &["pipe", "-s", "1"],
        MACMON_SAMPLE_TIMEOUT_SECONDS,
    )
    .await
    .ok()
    .and_then(|output| parse_macmon_gpu_utilization(&output))
}

async fn sample_powermetrics_gpu_utilization(commands: &dyn ProjectCommands) -> Option<f64> {
    if std::env::consts::OS != "macos"
        || command_output(commands, "id", &["-u"]).await.ok()?.trim() != "0"
    {
        return None;
    }
    command_output(
        commands,
        "powermetrics",
        &["--samplers", "gpu_power", "-n", "1", "-i", "1000"],
    )
    .await
    .ok()
    .and_then(|output| parse_first_percent_for_keyword(&output, "GPU"))
}

async fn command_output(
    commands: &dyn ProjectCommands,
    program: &str,
    args: &[&str],
) -> std::result::Result<String, String> {
    command_output_with_timeout(commands, program, args, RUNNER_SAMPLE_TIMEOUT_SECONDS).await
}

async fn command_output_with_timeout(
    commands: &dyn ProjectCommands,
    program: &str,
    args: &[&str],
    timeout_seconds: u64,
) -> std::result::Result<String, String> {
    let running = commands.run(CommandRequest::new(program, args));
    match tokio::time::timeout(Duration::from_secs(timeout_seconds), running).await {
        Ok(Ok(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        }
        Ok(Ok(output)) => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Ok(Err(error)) => Err(error.into_io().to_string()),
        Err(_) => Err(format!("{program} timed out after {timeout_seconds}s")),
    }
}

fn parse_first_percent_for_keyword(output: &str, keyword: &str) -> Option<f64> {
    output
        .lines()
        .filter(|line| {
            line.to_ascii_uppercase()
                .contains(&keyword.to_ascii_uppercase())
        })
        .find_map(parse_percent_from_line)
}

fn parse_percent_from_line(line: &str) -> Option<f64> {
    line.split(|character: char| {
        character.is_whitespace() || matches!(character, ':' | ',' | '(' | ')')
    })
    .find_map(|token| token.strip_suffix('%').unwrap_or(token).parse::<f64>().ok())
}

fn parse_max_number(output: &str) -> Option<f64> {
    output
        .split(|character: char| {
            character.is_whitespace() || matches!(character, '%' | ',' | ':' | '(' | ')')
        })
        .filter_map(|token| token.parse::<f64>().ok())
        .max_by(f64::total_cmp)
}

fn parse_macmon_gpu_utilization(output: &str) -> Option<f64> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|sample| {
            let raw = sample
                .get("gpu_usage")
                .and_then(|value| value.as_array())
                .and_then(|values| values.get(1))
                .and_then(|value| value.as_f64())
                .or_else(|| sample.get("gpu_usage_pct").and_then(|value| value.as_f64()))?;
            normalize_utilization_percent(raw)
        })
}

fn normalize_utilization_percent(value: f64) -> Option<f64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    if value <= 1.0 {
        Some(value * 100.0)
    } else {
        Some(value.min(100.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macmon_gpu_usage_fraction_as_percent() {
        let output = r#"{"gpu_usage":[338,0.08696959912776947],"gpu_power":0.4}"#;

        let utilization = parse_macmon_gpu_utilization(output);

        assert!(matches!(utilization, Some(value) if (value - 8.696959912776947).abs() < 0.0001));
    }

    #[test]
    fn parses_macmon_gpu_usage_percent_without_scaling() {
        let output = r#"{"gpu_usage":[338,42.5],"gpu_power":0.4}"#;

        let utilization = parse_macmon_gpu_utilization(output);

        assert_eq!(utilization, Some(42.5));
    }
}
