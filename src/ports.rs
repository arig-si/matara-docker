//! The edges: Matara, Docker and the clock. Real adapters in `matara.rs` and `docker.rs`.

use std::collections::BTreeSet;

use time::OffsetDateTime;

use crate::cache::PayloadVolume;
use crate::decide::FromDocker;
use crate::model::{Floor, ImageInfo, Report, Run, Secret, Spec};

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// 401: the token is not (or no longer) valid.
    Unauthorized,
    NotFound,
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unauthorized => f.write_str("401 unauthorized"),
            Error::NotFound => f.write_str("404 not found"),
            Error::Other(s) => f.write_str(s),
        }
    }
}

/// Matara's runtime REST API.
#[allow(async_fn_in_trait)]
pub trait Matara {
    async fn floors(&self, token: &Secret) -> Result<Vec<Floor>, Error>;
    async fn runs(&self, token: &Secret, floor: &str) -> Result<Vec<Run>, Error>;
    async fn runner_token(&self, token: &Secret, item: &str, run: i64) -> Result<Secret, Error>;
    async fn report(&self, token: &Secret, item: &str, report: &Report) -> Result<(), Error>;
}

/// The Docker Engine. Only resources with this instance's label are managed.
#[allow(async_fn_in_trait)]
pub trait Docker {
    /// Every container and volume with the label; `images` is left empty.
    async fn seen(&self) -> Result<FromDocker, String>;
    /// Best-effort retirement of this installation's unused superseded payload caches.
    async fn collect_payload_caches(&self, caches: BTreeSet<String>, current: &str);
    /// The local image's id, `None` when it is not in the local daemon.
    async fn image(&self, name: &str) -> Result<Option<ImageInfo>, String>;
    /// Start pulling an image that is not local, in the background; nothing when a pull of it is under way.
    fn pull(&self, name: &str);
    /// How the pull of `name` stands. A finished pull is told once.
    fn pull_state(&self, name: &str) -> Pull;
    /// The last lines a container wrote, to keep them in matara-docker's log before it is removed.
    async fn logs(&self, name: &str) -> Result<String, String>;
    /// Prepare the payload, check the Station, and make its persistent volumes.
    async fn prepare(&self, spec: &Spec) -> Result<PayloadVolume, LaunchError>;
    /// Create the runner, initialize its mount roots and token in one upload, and start it.
    async fn start(
        &self,
        spec: &Spec,
        payload: &PayloadVolume,
        token: &Secret,
    ) -> Result<(), LaunchError>;
    async fn remove_container(&self, name: &str) -> Result<(), String>;
    async fn remove_volume(&self, name: &str) -> Result<(), String>;
}

#[derive(Debug)]
pub enum LaunchError {
    Incompatible(&'static str),
    Infrastructure(String),
}

impl From<String> for LaunchError {
    fn from(error: String) -> Self {
        Self::Infrastructure(error)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pull {
    /// No pull of it is under way or unreported.
    None,
    Pulling,
    Done(Result<(), String>),
}

pub trait Clock {
    fn now(&self) -> OffsetDateTime;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}
