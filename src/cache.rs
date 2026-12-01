//! The persistent daemon cache and the Runtime's record of which publications it verified.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::spec::{PAYLOAD_LAYOUT, slug};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadVolume {
    pub name: String,
    /// Distinguishes a new Docker volume from a pruned one of the same name.
    pub stamp: String,
}

pub enum CacheCheck {
    Valid,
    Corrupt,
}

pub trait CacheStore {
    /// An empty stamp denotes an unlabelled local volume that Docker auto-created at this reserved name.
    async fn lookup(&self, name: &str, donor: &str) -> Result<Option<PayloadVolume>, String>;
    async fn create(&self, name: &str, donor: &str) -> Result<PayloadVolume, String>;
    async fn verify(
        &self,
        volume: &PayloadVolume,
        donor: &str,
        publish: bool,
    ) -> Result<CacheCheck, String>;
    async fn discard(&self, volume: &PayloadVolume, donor: &str) -> Result<(), String>;
}

type VerifiedVolume = Arc<tokio::sync::Mutex<Option<PayloadVolume>>>;

#[derive(Default)]
pub struct PayloadCache {
    keys: Mutex<HashMap<String, VerifiedVolume>>,
}

impl PayloadCache {
    pub async fn prepare(
        &self,
        store: &impl CacheStore,
        instance: &str,
        donor: &str,
    ) -> Result<PayloadVolume, String> {
        let name = volume_name(instance, donor);
        let entry = self
            .keys
            .lock()
            .unwrap()
            .entry(name.clone())
            .or_default()
            .clone();
        let mut verified = entry.lock().await;
        for _ in 0..2 {
            let existing = store.lookup(&name, donor).await?;
            if let Some(volume) = existing.as_ref()
                && verified.as_ref() == Some(volume)
            {
                return Ok(volume.clone());
            }
            *verified = None;
            let volume = match existing {
                Some(volume) => volume,
                None => store.create(&name, donor).await?,
            };
            if !volume.stamp.is_empty()
                && matches!(store.verify(&volume, donor, true).await?, CacheCheck::Valid)
            {
                *verified = Some(volume.clone());
                return Ok(volume);
            }
            // Docker rejects removal while any Station (including a created container) references it.
            store.discard(&volume, donor).await?;
        }
        Err(format!("could not publish payload cache {name}"))
    }

    pub async fn revalidate(
        &self,
        store: &impl CacheStore,
        volume: &PayloadVolume,
        donor: &str,
    ) -> Result<(), String> {
        let entry = self
            .keys
            .lock()
            .unwrap()
            .entry(volume.name.clone())
            .or_default()
            .clone();
        let mut verified = entry.lock().await;
        *verified = None;
        if matches!(store.verify(volume, donor, false).await?, CacheCheck::Valid) {
            *verified = Some(volume.clone());
            Ok(())
        } else {
            Err(format!("corrupt payload cache {}", volume.name))
        }
    }
}

pub fn volume_name(instance: &str, donor: &str) -> String {
    let digest = Sha256::digest(instance.as_bytes());
    let install = u128::from_be_bytes(digest[..16].try_into().unwrap());
    let donor = donor.strip_prefix("sha256:").unwrap_or(donor);
    format!(
        "matara-payload-{}-{install:032x}-{PAYLOAD_LAYOUT}-{donor}",
        slug(instance, 24)
    )
}

pub fn nonce() -> Result<String, String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("cannot generate a Docker resource ID: {e}"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
