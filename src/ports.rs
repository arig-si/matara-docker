//! The edges: Matara, Docker, the clock and the token store. Real adapters in `matara.rs`, `docker.rs` and
//! `store.rs`; fakes in the scenarios.

use time::OffsetDateTime;

use crate::decide::FromDocker;
use crate::model::{Floor, Report, Run, Secret, Spec};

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

#[derive(Debug, Clone)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub role: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct TokenInfo {
    pub id: String,
    pub revoked_at: Option<String>,
}

/// A token just made: its id, and its secret (given once).
#[derive(Debug, Clone)]
pub struct Minted {
    pub id: String,
    pub secret: Secret,
}

/// Matara's REST API. Every call names the token it is made with.
#[allow(async_fn_in_trait)]
pub trait Matara {
    async fn floors(&self, token: &Secret) -> Result<Vec<Floor>, Error>;
    async fn accounts(&self, token: &Secret) -> Result<Vec<Account>, Error>;
    /// A Service Account with role `viewer`.
    async fn create_account(&self, token: &Secret, name: &str) -> Result<Account, Error>;
    /// The purpose of the account's grant of the Floor; `NotFound` when it has none.
    async fn grant(&self, token: &Secret, account: &str, floor: &str) -> Result<String, Error>;
    async fn put_grant(
        &self,
        token: &Secret,
        account: &str,
        floor: &str,
        purpose: &str,
    ) -> Result<(), Error>;
    async fn tokens(&self, token: &Secret, account: &str) -> Result<Vec<TokenInfo>, Error>;
    async fn create_token(
        &self,
        token: &Secret,
        account: &str,
        name: &str,
        scopes: &[&str],
    ) -> Result<Minted, Error>;
    async fn revoke_token(&self, token: &Secret, id: &str) -> Result<(), Error>;
    async fn runs(&self, token: &Secret, floor: &str) -> Result<Vec<Run>, Error>;
    /// The `runtime` object of a Floor Revision.
    async fn runtime(&self, token: &Secret, revision: &str) -> Result<serde_json::Value, Error>;
    async fn report(&self, token: &Secret, item: &str, report: &Report) -> Result<(), Error>;
}

/// The Docker Engine. Only what carries this instance's label is listed or touched.
#[allow(async_fn_in_trait)]
pub trait Docker {
    /// Every container and volume with the label; `images` is left empty.
    async fn seen(&self) -> Result<FromDocker, String>;
    /// The local image's id, `None` when it is not in the local daemon.
    async fn image(&self, name: &str) -> Result<Option<String>, String>;
    /// Start pulling an image that is not local, in the background; nothing when a pull of it is under way.
    fn pull(&self, name: &str);
    /// How the pull of `name` stands. A finished pull is told once.
    fn pull_state(&self, name: &str) -> Pull;
    /// The last lines a container wrote, to keep them in matara-docker's log before it is removed.
    async fn logs(&self, name: &str) -> Result<String, String>;
    /// Make the volumes (when missing) and the container, put the files in, start it.
    async fn start(&self, spec: &Spec) -> Result<(), String>;
    async fn unpause(&self, name: &str) -> Result<(), String>;
    async fn remove_container(&self, name: &str) -> Result<(), String>;
    async fn remove_volume(&self, name: &str) -> Result<(), String>;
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

/// Where minted tokens are kept, by key, with their ids. Losing it costs a new mint, nothing else: the old ones
/// are revoked then.
pub trait Store {
    fn get(&self, key: &str) -> Option<Minted>;
    fn put(&self, key: &str, token: &Minted) -> Result<(), String>;
    fn forget(&self, key: &str);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}
