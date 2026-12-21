//! What matara-docker reads from Matara and from Docker, and what it reports. Plain data, no I/O.

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A credential. Never printed: `Debug` shows `Secret(..)`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Floor {
    pub id: String,
}

/// A Work Item that should have a runner, or whose runner is not yet reported stopped: a line of
/// `GET /floors/{id}/runs` with its Station's name and its Revision's image read alongside.
#[derive(Debug, Clone)]
pub struct Run {
    pub work_item_id: String,
    pub supplying_station_id: String,
    pub station_name: String,
    pub desired_state: DesiredState,
    pub state: Option<RunState>,
    pub image: Option<String>,
}

impl Run {
    pub fn last_run(&self) -> i64 {
        self.state.as_ref().map_or(0, |actual| actual.run)
    }

    /// The launch generation is one past the last, and at least the lowest run Matara wants.
    pub fn next_run(&self) -> i64 {
        (self.last_run() + 1).max(self.desired_state.run)
    }
}

/// What Matara wants of the item's runner: `running`, `idle` or `stopped`.
#[derive(Debug, Clone, Deserialize)]
pub struct DesiredState {
    pub value: String,
    /// With `idle`: why. `held_gave_up`, `held_crashes` and `held_not_responding` are Matara's holds.
    pub reason: Option<String>,
    /// The lowest run Matara wants. A runner whose `actual.run` is below it is replaced: Matara found it not
    /// responding and asks for a new run.
    #[serde(default)]
    pub run: i64,
}

/// What the infrastructure last reported, as Matara has it.
#[derive(Debug, Clone, Deserialize)]
pub struct RunState {
    pub value: String,
    pub waiting_for: Option<String>,
    pub reason: Option<String>,
    /// RFC 3339: when the report last changed.
    pub since: String,
    pub crashes: i64,
    pub run: i64,
}

/// A report of `actual` (`PUT /items/{id}/actual`). `crashes` and `run` are left as Matara has them when absent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crashes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<i64>,
}

impl Report {
    fn of(value: &str) -> Self {
        Report {
            value: value.into(),
            waiting_for: None,
            reason: None,
            crashes: None,
            run: None,
        }
    }
    pub fn running() -> Self {
        Report::of("running")
    }
    pub fn stopped() -> Self {
        Report::of("stopped")
    }
    /// DesiredState running and cannot start yet, for `what`.
    pub fn waiting(what: &str, reason: String) -> Self {
        Report {
            waiting_for: Some(what.into()),
            reason: Some(reason),
            ..Report::of("waiting")
        }
    }
    pub fn crashed(reason: String, crashes: i64) -> Self {
        Report {
            reason: Some(reason),
            crashes: Some(crashes),
            ..Report::of("crashed")
        }
    }

    pub fn image_incompatible(run: i64, reason: String) -> Self {
        Self {
            run: Some(run),
            reason: Some(reason),
            ..Self::of("image_incompatible")
        }
    }

    pub fn start_failed(error: &str, crashes: i64) -> Self {
        let reason = format!("the runner container could not be started: {error}");
        Self::crashed(reason.chars().take(2000).collect(), crashes)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Running,
    /// Exited or dead.
    Exited {
        code: i64,
        oom: bool,
    },
    /// Made and not started: a start that did not finish.
    Created,
    /// Frozen by `docker pause`: up, but its processes do not run.
    Paused,
    /// Restarting, being removed.
    Other(String),
}

/// A container matara-docker made, read back from its labels.
#[derive(Debug, Clone)]
pub struct Container {
    pub name: String,
    pub is_runner: bool,
    pub floor: String,
    pub item: Option<String>,
    pub state: State,
}

/// Whether an image is in the local Docker daemon.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageInfo {
    pub id: String,
    pub os: String,
    pub architecture: String,
    pub shadows_payload: bool,
    pub has_configured_shell: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Image {
    /// Present, with its id.
    Present(ImageInfo),
    /// Unavailable, without a failed pull to report.
    Missing(String),
    /// Missing after a pull failed: why.
    PullFailed(String),
}

/// A volume matara-docker made.
#[derive(Debug, Clone)]
pub struct Volume {
    pub name: String,
    pub floor: String,
    pub item: Option<String>,
}

/// Everything a container is started with. Its `hash` goes on the container as a label.
#[derive(Debug, Clone)]
pub struct Spec {
    /// For users only (identity is in the labels).
    pub name: String,
    /// The compose service it is listed under, when a compose project is configured.
    pub service: String,
    pub floor: String,
    pub item: String,
    pub generation: i64,
    pub image: String,
    /// The id of the local image it is started from; empty until Docker has said.
    pub image_id: String,
    pub donor_image: String,
    pub donor_id: String,
    pub user: Option<String>,
    pub env: Vec<(String, String)>,
    /// Named volumes: (volume, path in the container).
    pub volumes: Vec<(String, String)>,
    pub network: String,
    pub memory_bytes: i64,
    pub nano_cpus: i64,
}

impl Spec {
    /// A short hash of the container spec.
    pub fn hash(&self) -> String {
        let mut h = Sha256::new();
        let mut put = |s: &str| {
            h.update(s.len().to_le_bytes());
            h.update(s.as_bytes());
        };
        put(&self.name);
        put(&self.service);
        put("runner");
        put(&self.floor);
        put(&self.item);
        put(&self.image);
        put(&self.image_id);
        put(&self.donor_id);
        put(self.user.as_deref().unwrap_or(""));
        for (k, v) in &self.env {
            put(k);
            put(v);
        }
        for (v, p) in &self.volumes {
            put(v);
            put(p);
        }
        put(&self.network);
        put(&self.memory_bytes.to_string());
        put(&self.nano_cpus.to_string());
        h.finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}
