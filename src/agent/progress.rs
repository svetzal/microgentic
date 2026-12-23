//! The outside world a model stream consults to judge progress: recorded
//! throughput, runner activity, the check interval and the time of day.

use super::{
    Provider, RunnerActivitySample, ThroughputSample, append_throughput_sample,
    progress_status_interval, read_throughput_samples, sample_runner_activity,
};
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
    pub(super) provider: Provider,
    pub(super) throughput_registry_path: PathBuf,
}

#[async_trait]
impl ProgressSource for SystemProgress {
    fn throughput_samples(&self) -> Vec<ThroughputSample> {
        read_throughput_samples(&self.throughput_registry_path)
    }

    fn append_throughput_sample(&self, sample: &ThroughputSample) -> Result<()> {
        append_throughput_sample(&self.throughput_registry_path, sample)
    }

    async fn runner_activity(&self) -> RunnerActivitySample {
        sample_runner_activity(self.provider).await
    }

    fn status_interval(&self) -> Duration {
        progress_status_interval()
    }

    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
