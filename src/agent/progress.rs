//! The outside world a model stream consults to judge progress: recorded
//! throughput, runner activity, the check interval and the time of day.

use super::Provider;
use super::runner_activity::{RunnerActivitySample, sample_runner_activity};
use super::stream_policy::DEFAULT_PROGRESS_STATUS_INTERVAL_SECONDS;
use super::throughput::{ThroughputSample, append_throughput_sample, read_throughput_samples};
use crate::project_io::RunIo;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::path::PathBuf;
use std::time::Duration;

#[async_trait]
pub(super) trait ProgressSource: Send + Sync {
    /// Every readable sample recorded so far, for any model.
    fn throughput_samples(&self) -> Vec<ThroughputSample>;
    fn append_throughput_sample(&self, sample: &ThroughputSample) -> Result<()>;
    async fn runner_activity(&self) -> RunnerActivitySample;
    /// How often to check a quiet stream.
    fn status_interval(&self) -> Duration;
    fn now(&self) -> DateTime<Utc>;
}

/// The throughput registry file, this host's processes and the system clock.
pub(super) struct SystemProgress {
    pub(super) io: RunIo,
    pub(super) provider: Provider,
    pub(super) throughput_registry_path: PathBuf,
}

#[async_trait]
impl ProgressSource for SystemProgress {
    fn throughput_samples(&self) -> Vec<ThroughputSample> {
        read_throughput_samples(self.io.files(), &self.throughput_registry_path)
    }

    fn append_throughput_sample(&self, sample: &ThroughputSample) -> Result<()> {
        append_throughput_sample(self.io.files(), &self.throughput_registry_path, sample)
    }

    async fn runner_activity(&self) -> RunnerActivitySample {
        sample_runner_activity(self.io.project.commands.as_ref(), self.provider).await
    }

    fn status_interval(&self) -> Duration {
        progress_status_interval(
            (self.io.variable)("HARNESS_PROGRESS_STATUS_INTERVAL_SECONDS").as_deref(),
        )
    }

    fn now(&self) -> DateTime<Utc> {
        self.io.clock.utc_now()
    }
}

/// The interval between checks of a quiet stream, given the value of
/// `HARNESS_PROGRESS_STATUS_INTERVAL_SECONDS`.
fn progress_status_interval(configured: Option<&std::ffi::OsStr>) -> Duration {
    configured
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_PROGRESS_STATUS_INTERVAL_SECONDS))
}
