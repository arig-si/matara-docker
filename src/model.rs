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
    pub name: String,
}

/// One line of `GET /floors/{id}/runs`: a Work Item that should have a runner, or whose runner is not yet
/// reported stopped.
#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub work_item_id: String,
    pub floor_revision_id: String,
    pub supplying_station_id: String,
    pub station_name: String,
    pub wanted: Wanted,
    pub actual: Option<Actual>,
}

/// What Matara wants of the item's runner: `running`, `idle` or `stopped`.
#[derive(Debug, Clone, Deserialize)]
pub struct Wanted {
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
pub struct Actual {
    pub value: String,
    pub waiting_for: Option<String>,
    pub reason: Option<String>,
    /// RFC 3339: when the report last changed.
    pub since: String,
    pub crashes: i64,
    pub run: i64,
}

/// A report of `actual` (`PUT /work_items/{id}/actual`). `crashes` and `run` are left as Matara has them when absent.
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
    /// Wanted running and cannot start yet, for `what`.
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
}

/// What a container of matara-docker is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    FloorServices,
    Runner,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::FloorServices => "floor-services",
            Role::Runner => "runner",
        }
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
    /// `None` when the labels do not say: a stray.
    pub role: Option<Role>,
    pub floor: String,
    pub item: Option<String>,
    /// The hash of the spec it was started with.
    pub spec: String,
    pub state: State,
}

/// Whether an image is in the local Docker daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Image {
    /// Present, with its id.
    Present(String),
    /// Not present, and a pull did not bring it: why.
    Missing(String),
}

/// A volume matara-docker made.
#[derive(Debug, Clone)]
pub struct Volume {
    pub name: String,
    pub floor: String,
    pub item: Option<String>,
}

/// A file put into a container before it starts.
#[derive(Debug, Clone)]
pub struct File {
    pub path: String,
    pub content: Secret,
    pub uid: u64,
    pub mode: u32,
}

/// Everything a container is started with. Its `hash` goes on the container as a label.
#[derive(Debug, Clone)]
pub struct Spec {
    /// For people only (identity is in the labels).
    pub name: String,
    /// The compose service it is listed under, when a compose project is configured.
    pub service: String,
    /// More names on the network.
    pub aliases: Vec<String>,
    pub role: Role,
    pub floor: String,
    pub item: Option<String>,
    pub image: String,
    /// The id of the local image it is started from; empty until Docker has said.
    pub image_id: String,
    pub user: Option<String>,
    pub env: Vec<(String, String)>,
    /// Named volumes: (volume, path in the container).
    pub volumes: Vec<(String, String)>,
    pub files: Vec<File>,
    pub network: String,
    pub memory_bytes: i64,
    pub nano_cpus: i64,
    /// Docker restarts it when it fails (floor-services); never for a runner.
    pub restart_on_failure: bool,
}

impl Spec {
    /// A short hash of everything the container is started with, secrets included (hashed, never shown).
    pub fn hash(&self) -> String {
        let mut h = Sha256::new();
        let mut put = |s: &str| {
            h.update(s.len().to_le_bytes());
            h.update(s.as_bytes());
        };
        put(&self.name);
        put(&self.service);
        for a in &self.aliases {
            put(a);
        }
        put(self.role.label());
        put(&self.floor);
        put(self.item.as_deref().unwrap_or(""));
        put(&self.image);
        put(&self.image_id);
        put(self.user.as_deref().unwrap_or(""));
        for (k, v) in &self.env {
            put(k);
            put(v);
        }
        for (v, p) in &self.volumes {
            put(v);
            put(p);
        }
        for f in &self.files {
            put(&f.path);
            put(f.content.expose());
            put(&f.uid.to_string());
            put(&f.mode.to_string());
        }
        put(&self.network);
        put(&self.memory_bytes.to_string());
        put(&self.nano_cpus.to_string());
        put(&self.restart_on_failure.to_string());
        h.finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}
