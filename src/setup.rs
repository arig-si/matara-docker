//! The identities of ADR-0024, made with the admin credential and nothing else made with it.
//!
//! - `<name> runs`: one Service Account (viewer) for matara-docker itself, granted every Floor to `runs`; its token
//!   (`read`, `runs:report`) reads the runs lists and reports `actual`.
//! - `<name> floor-services <floor>`: one Service Account (viewer) per Floor, granted that Floor to `serves`; its
//!   token (`read`, `stations:serve`) goes to that Floor's floor-services container, which gets Station Worker
//!   tokens with it. matara-docker never calls Matara with it.
//!
//! The admin token is used for these acts only, and for listing the Floors before the first grant exists (there is
//! no runs token before then).
//!
//! Idempotent: accounts are found by name, grants read before they are put, and a token is minted only when the
//! store has none that works; before a mint the account's other tokens are revoked, so restarts never pile them up.
//! What it remembers in memory is only what saves calls; all of it is read again after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use time::OffsetDateTime;

use crate::model::Secret;
use crate::ports::{Error, Matara, Store};

const RUNS_SCOPES: [&str; 2] = ["read", "runs:report"];
const SERVES_SCOPES: [&str; 2] = ["read", "stations:serve"];

#[derive(Default)]
pub struct Setup {
    accounts: BTreeMap<String, String>,
    granted: BTreeSet<(String, String)>,
    /// When each stored token was last seen live in Matara.
    checked: BTreeMap<String, OffsetDateTime>,
}

/// A stored token is checked against Matara's list of the account's tokens this often (and at every start), so a
/// token an admin revoked is replaced, and floor-services restarted on the new one, within this time.
pub const TOKEN_CHECK: Duration = Duration::from_secs(600);

pub struct Identity {
    pub runs: Secret,
    pub floor_services: Secret,
}

pub fn runs_account(name: &str) -> String {
    format!("{name} runs")
}

pub fn floor_services_account(name: &str, floor: &str) -> String {
    format!("{name} floor-services {floor}")
}

const RUNS_KEY: &str = "runs";

fn floor_services_key(floor: &str) -> String {
    format!("floor-services-{floor}")
}

impl Setup {
    /// Make sure matara-docker runs `floor` and the Floor's floor-services serves it, each as itself.
    pub async fn floor(
        &mut self,
        m: &impl Matara,
        store: &impl Store,
        admin: &Secret,
        name: &str,
        floor: &str,
        now: OffsetDateTime,
    ) -> Result<Identity, Error> {
        let runs_name = runs_account(name);
        let runs_id = self.account(m, admin, &runs_name).await?;
        self.grant(m, admin, &runs_id, floor, "runs").await?;
        let runs = self
            .token(
                m,
                store,
                admin,
                &runs_id,
                &runs_name,
                RUNS_KEY,
                &RUNS_SCOPES,
                now,
            )
            .await?;
        let fs_name = floor_services_account(name, floor);
        let fs_id = self.account(m, admin, &fs_name).await?;
        self.grant(m, admin, &fs_id, floor, "serves").await?;
        let floor_services = self
            .token(
                m,
                store,
                admin,
                &fs_id,
                &fs_name,
                &floor_services_key(floor),
                &SERVES_SCOPES,
                now,
            )
            .await?;
        Ok(Identity {
            runs,
            floor_services,
        })
    }

    /// The stored runs token, if any: matara-docker's own identity, for reading Floors and runs.
    pub fn runs_token(&self, store: &impl Store) -> Option<Secret> {
        store.get(RUNS_KEY).map(|t| t.secret)
    }

    /// Matara refused the runs token: forget it, so the next pass mints another.
    pub fn runs_token_refused(&mut self, store: &impl Store) {
        store.forget(RUNS_KEY);
        self.checked.remove(RUNS_KEY);
    }

    async fn account(
        &mut self,
        m: &impl Matara,
        admin: &Secret,
        name: &str,
    ) -> Result<String, Error> {
        if let Some(id) = self.accounts.get(name) {
            return Ok(id.clone());
        }
        let found = m
            .accounts(admin)
            .await?
            .into_iter()
            .find(|a| a.name == name && a.role.is_some() && a.status == "active");
        let a = match found {
            Some(a) => a,
            None => {
                let a = m.create_account(admin, name).await?;
                tracing::info!(account = %a.id, name, "made a Service Account");
                a
            }
        };
        self.accounts.insert(name.into(), a.id.clone());
        Ok(a.id)
    }

    async fn grant(
        &mut self,
        m: &impl Matara,
        admin: &Secret,
        account: &str,
        floor: &str,
        purpose: &str,
    ) -> Result<(), Error> {
        let key = (account.to_owned(), floor.to_owned());
        if self.granted.contains(&key) {
            return Ok(());
        }
        match m.grant(admin, account, floor).await {
            Ok(p) if p == purpose => {}
            Ok(_) | Err(Error::NotFound) => {
                m.put_grant(admin, account, floor, purpose).await?;
                tracing::info!(account, floor, purpose, "granted the Floor");
            }
            Err(e) => return Err(e),
        }
        self.granted.insert(key);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn token(
        &mut self,
        m: &impl Matara,
        store: &impl Store,
        admin: &Secret,
        account: &str,
        name: &str,
        key: &str,
        scopes: &[&str],
        now: OffsetDateTime,
    ) -> Result<Secret, Error> {
        if let Some(t) = store.get(key) {
            if self
                .checked
                .get(key)
                .is_some_and(|at| now - *at < TOKEN_CHECK)
            {
                return Ok(t.secret);
            }
            // Asked of Matara with the admin token: the stored token is never used to check itself, so the
            // floor-services token is never used by matara-docker.
            let live = m
                .tokens(admin, account)
                .await?
                .iter()
                .any(|o| o.id == t.id && o.revoked_at.is_none());
            if live {
                self.checked.insert(key.into(), now);
                return Ok(t.secret);
            }
            tracing::warn!(
                account,
                key,
                "the stored token was revoked; minting another"
            );
            store.forget(key);
        }
        for old in m.tokens(admin, account).await? {
            if old.revoked_at.is_none() {
                m.revoke_token(admin, &old.id).await?;
            }
        }
        let t = m.create_token(admin, account, name, scopes).await?;
        store.put(key, &t).map_err(Error::Other)?;
        self.checked.insert(key.into(), now);
        tracing::info!(account, key, "minted a token");
        Ok(t.secret)
    }
}
