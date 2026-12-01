//! The Docker Engine API on the socket, through bollard.

mod launch;
#[cfg(test)]
pub(crate) use launch::runner_body;

use std::collections::{BTreeSet, HashMap, HashSet};

use bollard::errors::Error as BollardError;
use std::sync::{Arc, Mutex};

use bollard::models::{ContainerSummary, ContainerSummaryStateEnum};
use bollard::query_parameters::{
    CreateImageOptionsBuilder, ListContainersOptionsBuilder, ListVolumesOptionsBuilder,
    LogsOptionsBuilder, RemoveContainerOptionsBuilder, RemoveVolumeOptionsBuilder,
};
use futures_util::StreamExt;
use tokio::sync::OnceCell;

use crate::cache::{PayloadCache, PayloadVolume};
use crate::decide::FromDocker;
use crate::model::{Container, ImageInfo, Secret, Spec, State, Volume};
use crate::ports::{Docker, LaunchError, Pull};
use crate::spec::{HOME, PAYLOAD_ROOT, RUNNER_TOKEN_PATH, RUNNER_UID, WORK};

/// The install a thing belongs to (`MATARA_DOCKER_INSTANCE`).
pub const INSTANCE: &str = "matara.instance";
pub const ROLE: &str = "matara.role";
pub const FLOOR: &str = "matara.floor";
pub const ITEM: &str = "matara.work-item";
pub const SPEC: &str = "matara.spec";
pub const IMAGE: &str = "matara.image";
pub const IMAGE_ID: &str = "matara.image-id";

pub struct DockerClient {
    docker: OnceCell<bollard::Docker>,
    /// Pulls under way or finished and not yet told, by image name.
    pulls: Arc<Mutex<HashMap<String, Pull>>>,
    compose_project: Option<String>,
    cache: PayloadCache,
    probes: Mutex<HashSet<(String, String)>>,
    /// The value of `matara.instance` on everything this instance makes.
    name: String,
}

fn status(e: &BollardError) -> Option<u16> {
    match e {
        BollardError::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
}

fn unused_payload_caches(
    mut caches: BTreeSet<String>,
    current: &str,
    containers: &[ContainerSummary],
) -> BTreeSet<String> {
    caches.remove(current);
    for mount in containers.iter().flat_map(|c| c.mounts.iter().flatten()) {
        if mount.typ.as_deref() == Some("volume")
            && let Some(name) = &mount.name
        {
            caches.remove(name);
        }
    }
    caches
}

// Docker merges image VOLUME declarations into the create config, then cleans their
// destinations. A child mount could replace the Runner inside the read-only parent.
fn shadows_payload(path: &str) -> bool {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let destination = format!("/{}", parts.join("/"));
    destination
        .strip_prefix(PAYLOAD_ROOT)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The labels of a container made from `spec` by the install `instance`.
pub fn container_labels(
    instance: &str,
    compose_project: Option<&str>,
    spec: &Spec,
) -> HashMap<String, String> {
    let hash = spec.hash();
    let mut l = HashMap::from([
        (INSTANCE.to_owned(), instance.to_owned()),
        (ROLE.to_owned(), "runner".into()),
        (FLOOR.to_owned(), spec.floor.clone()),
        (ITEM.to_owned(), spec.item.clone()),
        (SPEC.to_owned(), hash.clone()),
        (IMAGE.to_owned(), spec.image.clone()),
        (IMAGE_ID.to_owned(), spec.image_id.clone()),
    ]);
    // Listed under the install's compose project, as services compose's file does not declare: compose and
    // Docker Desktop group them, `compose up` and `down` leave them (orphans, with a warning), and only
    // `--remove-orphans` removes them.
    if let Some(p) = compose_project {
        l.extend([
            ("com.docker.compose.project".to_owned(), p.to_owned()),
            (
                "com.docker.compose.service".to_owned(),
                spec.service.clone(),
            ),
            (
                "com.docker.compose.container-number".to_owned(),
                "1".to_owned(),
            ),
            ("com.docker.compose.oneoff".to_owned(), "False".to_owned()),
            // `compose ps` lists only containers with a config hash; for a service compose's file does not
            // declare, `compose up` never compares it.
            ("com.docker.compose.config-hash".to_owned(), hash),
        ]);
    }
    l
}

/// The labels of the volume `volume` of `spec`.
pub fn volume_labels(
    instance: &str,
    compose_project: Option<&str>,
    spec: &Spec,
    volume: &str,
) -> HashMap<String, String> {
    let mut labels = HashMap::from([
        (INSTANCE.to_owned(), instance.to_owned()),
        (FLOOR.to_owned(), spec.floor.clone()),
        (ITEM.to_owned(), spec.item.clone()),
    ]);
    if let Some(p) = compose_project {
        labels.insert("com.docker.compose.project".into(), p.to_owned());
        labels.insert("com.docker.compose.volume".into(), volume.to_owned());
    }
    labels
}

impl DockerClient {
    pub fn new(name: &str, compose_project: Option<String>) -> Self {
        DockerClient {
            docker: OnceCell::new(),
            pulls: Arc::default(),
            compose_project,
            cache: PayloadCache::default(),
            probes: Mutex::default(),
            name: name.into(),
        }
    }

    fn client(&self) -> &bollard::Docker {
        self.docker
            .get()
            .expect("Docker was initialized by the snapshot")
    }

    fn filter(&self) -> HashMap<String, Vec<String>> {
        HashMap::from([(
            "label".to_owned(),
            vec![format!("{INSTANCE}={}", self.name)],
        )])
    }

    async fn delete_volume(&self, name: &str) -> Result<(), BollardError> {
        let opts = RemoveVolumeOptionsBuilder::default().force(false).build();
        self.client().remove_volume(name, Some(opts)).await
    }

    /// Docker extracts in the created container's mount namespace. Directory entries merge
    /// into the existing named mount roots and apply their metadata without replacing contents.
    /// An omitted /run parent is created only if missing.
    pub(crate) fn launch_archive(token: &Secret) -> Result<Vec<u8>, String> {
        let mut archive = tar::Builder::new(Vec::new());
        let path = RUNNER_TOKEN_PATH.trim_start_matches('/');
        let (token_dir, _) = path.rsplit_once('/').expect("runner token has a directory");
        for (dir, mode) in [(WORK, 0o755), (HOME, 0o755), (token_dir, 0o500)] {
            let mut folder = tar::Header::new_gnu();
            folder.set_entry_type(tar::EntryType::Directory);
            folder.set_mode(mode);
            folder.set_uid(RUNNER_UID);
            folder.set_gid(RUNNER_UID);
            folder.set_size(0);
            archive
                .append_data(&mut folder, dir.trim_start_matches('/'), std::io::empty())
                .map_err(|e| e.to_string())?;
        }

        let data = token.expose().as_bytes();
        let mut file = tar::Header::new_gnu();
        file.set_entry_type(tar::EntryType::Regular);
        file.set_mode(0o400);
        file.set_uid(RUNNER_UID);
        file.set_gid(RUNNER_UID);
        file.set_size(data.len() as u64);
        archive
            .append_data(&mut file, path, data)
            .map_err(|e| e.to_string())?;
        archive.into_inner().map_err(|e| e.to_string())
    }
}

impl Docker for DockerClient {
    async fn seen(&self) -> Result<FromDocker, String> {
        // Bollard checks for the local socket during initialization. Retry in the next pass if it is absent.
        let docker = self
            .docker
            .get_or_try_init(|| async { bollard::Docker::connect_with_local_defaults() })
            .await
            .map_err(|e| e.to_string())?;
        let opts = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&self.filter())
            .build();
        let list = docker
            .list_containers(Some(opts))
            .await
            .map_err(|e| e.to_string())?;
        let mut containers = Vec::new();
        for c in list {
            let labels = c.labels.unwrap_or_default();
            if labels
                .get(ROLE)
                .is_some_and(|role| role == launch::HELPER_ROLE)
            {
                self.reap_helper(c.id.as_deref(), &labels).await;
                continue;
            }
            let name = c
                .names
                .unwrap_or_default()
                .first()
                .map(|n| n.trim_start_matches('/').to_owned())
                .unwrap_or_default();
            let state = match c.state {
                Some(ContainerSummaryStateEnum::RUNNING) => State::Running,
                Some(ContainerSummaryStateEnum::CREATED) => State::Created,
                Some(ContainerSummaryStateEnum::PAUSED) => State::Paused,
                Some(ContainerSummaryStateEnum::EXITED | ContainerSummaryStateEnum::DEAD) => {
                    let i = docker
                        .inspect_container(&name, None)
                        .await
                        .map_err(|e| e.to_string())?;
                    let s = i.state.unwrap_or_default();
                    State::Exited {
                        code: s.exit_code.unwrap_or(-1),
                        oom: s.oom_killed.unwrap_or(false),
                    }
                }
                other => State::Other(format!("{other:?}").to_lowercase()),
            };
            containers.push(Container {
                name,
                is_runner: labels.get(ROLE).is_some_and(|role| role == "runner"),
                floor: labels.get(FLOOR).cloned().unwrap_or_default(),
                item: labels.get(ITEM).cloned(),
                state,
            });
        }
        let opts = ListVolumesOptionsBuilder::default()
            .filters(&self.filter())
            .build();
        let vols = docker
            .list_volumes(Some(opts))
            .await
            .map_err(|e| e.to_string())?;
        let mut volumes = Vec::new();
        let mut payload_caches = BTreeSet::new();
        for v in vols.volumes.unwrap_or_default() {
            if v.labels.get(INSTANCE) != Some(&self.name) {
                continue;
            }
            if v.labels
                .get(ROLE)
                .is_some_and(|role| role == launch::CACHE_ROLE)
            {
                payload_caches.insert(v.name);
            } else {
                volumes.push(Volume {
                    floor: v.labels.get(FLOOR).cloned().unwrap_or_default(),
                    item: v.labels.get(ITEM).cloned(),
                    name: v.name,
                });
            }
        }
        Ok(FromDocker {
            containers,
            volumes,
            payload_caches,
            images: Default::default(),
        })
    }

    async fn collect_payload_caches(&self, caches: BTreeSet<String>, current: &str) {
        if caches.iter().all(|name| name == current) {
            return;
        }
        // Stopped and unrelated containers can still hold Docker volume references.
        let opts = ListContainersOptionsBuilder::default().all(true).build();
        let Ok(containers) = self.client().list_containers(Some(opts)).await else {
            return;
        };
        for name in unused_payload_caches(caches, current, &containers) {
            // Docker rejects a non-forced removal if a reference appeared since the list.
            if self.delete_volume(&name).await.is_ok() {
                tracing::info!(volume = %name, "removed superseded payload cache");
            }
        }
    }

    async fn image(&self, name: &str) -> Result<Option<ImageInfo>, String> {
        match self.client().inspect_image(name).await {
            Ok(i) => match (i.id, i.os, i.architecture) {
                (Some(id), Some(os), Some(architecture))
                    if !id.is_empty() && !os.is_empty() && !architecture.is_empty() =>
                {
                    let config = i.config.unwrap_or_default();
                    Ok(Some(ImageInfo {
                        id,
                        os,
                        architecture,
                        shadows_payload: config
                            .volumes
                            .unwrap_or_default()
                            .iter()
                            .any(|path| shadows_payload(path)),
                        has_configured_shell: config
                            .env
                            .unwrap_or_default()
                            .iter()
                            .any(|assignment| assignment.starts_with("SHELL=/")),
                    }))
                }
                _ => Err(format!("image {name} has no ID or platform")),
            },
            Err(e) if status(&e) == Some(404) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn pull(&self, name: &str) {
        let mut pulls = self.pulls.lock().unwrap();
        if pulls.get(name) == Some(&Pull::Pulling) {
            return;
        }
        pulls.insert(name.into(), Pull::Pulling);
        let (docker, all, name) = (self.client().clone(), self.pulls.clone(), name.to_owned());
        tokio::spawn(async move {
            let mut opts = CreateImageOptionsBuilder::default().from_image(&name);
            // The Docker Engine API pulls all tags for a bare repository. Match `docker pull` instead.
            let repository = name.rsplit('/').next().unwrap_or(&name);
            if !repository.contains([':', '@']) {
                opts = opts.tag("latest");
            }
            let mut s = docker.create_image(Some(opts.build()), None, None);
            let mut done = Ok(());
            while let Some(r) = s.next().await {
                if let Err(e) = r {
                    let message = match e {
                        BollardError::DockerStreamError { error } => error,
                        BollardError::DockerResponseServerError { message, .. } => message,
                        other => other.to_string(),
                    };
                    done = Err(message);
                    break;
                }
            }
            all.lock().unwrap().insert(name, Pull::Done(done));
        });
    }

    fn pull_state(&self, name: &str) -> Pull {
        let mut pulls = self.pulls.lock().unwrap();
        match pulls.get(name) {
            None => Pull::None,
            Some(Pull::Pulling) => Pull::Pulling,
            Some(_) => pulls.remove(name).unwrap_or(Pull::None),
        }
    }

    async fn logs(&self, name: &str) -> Result<String, String> {
        let opts = LogsOptionsBuilder::default()
            .stdout(true)
            .stderr(true)
            .tail("200")
            .build();
        let mut s = self.client().logs(name, Some(opts));
        let mut out = String::new();
        while let Some(line) = s.next().await {
            out += &line.map_err(|e| e.to_string())?.to_string();
        }
        Ok(out)
    }

    async fn prepare(&self, spec: &Spec) -> Result<PayloadVolume, LaunchError> {
        self.prepare_launch(spec).await
    }

    async fn start(
        &self,
        spec: &Spec,
        payload: &PayloadVolume,
        token: &Secret,
    ) -> Result<(), LaunchError> {
        self.start_runner(spec, payload, token).await
    }

    async fn remove_container(&self, name: &str) -> Result<(), String> {
        let opts = RemoveContainerOptionsBuilder::default()
            .force(true)
            .v(true)
            .build();
        match self.client().remove_container(name, Some(opts)).await {
            Err(e) if status(&e) != Some(404) => Err(e.to_string()),
            _ => Ok(()),
        }
    }

    async fn remove_volume(&self, name: &str) -> Result<(), String> {
        match self.delete_volume(name).await {
            Err(e) if status(&e) != Some(404) => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use bollard::models::MountPoint;

    use super::*;

    #[test]
    fn only_unused_superseded_payload_caches_are_selected() {
        let caches = BTreeSet::from(["current", "running", "stopped", "unused"].map(String::from));
        let container = |state, volume: &str| ContainerSummary {
            state: Some(state),
            mounts: Some(vec![MountPoint {
                typ: Some("volume".into()),
                name: Some(volume.into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let containers = [
            container(ContainerSummaryStateEnum::RUNNING, "running"),
            container(ContainerSummaryStateEnum::EXITED, "stopped"),
        ];

        assert_eq!(
            unused_payload_caches(caches, "current", &containers),
            BTreeSet::from(["unused".into()])
        );
    }

    #[test]
    fn a_child_image_volume_cannot_shadow_the_readonly_payload() {
        assert!(shadows_payload("/opt/matara/v1"));
        assert!(shadows_payload("/opt//tmp/../matara/./v1/bin"));
        assert!(!shadows_payload("/opt/matara"));
        assert!(!shadows_payload("/opt/matara-other/v1"));
    }

    #[test]
    fn the_launch_archive_owns_writable_roots_and_keeps_the_token_private() {
        let token = Secret::new("runner-secret");
        let tar = DockerClient::launch_archive(&token).unwrap();
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut entries = archive.entries().unwrap();
        for path in ["work", "home/matarunner"] {
            let root = entries.next().unwrap().unwrap();
            assert_eq!(root.path().unwrap().to_str(), Some(path));
            assert!(root.header().entry_type().is_dir());
            assert_eq!(root.header().mode().unwrap(), 0o755);
            assert_eq!(root.header().uid().unwrap(), 1000);
            assert_eq!(root.header().gid().unwrap(), 1000);
            assert_eq!(root.size(), 0);
        }
        let folder = entries.next().unwrap().unwrap();
        assert_eq!(folder.path().unwrap().to_str(), Some("run/matara"));
        assert!(folder.header().entry_type().is_dir());
        assert_eq!(folder.header().mode().unwrap(), 0o500);
        assert_eq!(folder.header().uid().unwrap(), 1000);
        assert_eq!(folder.header().gid().unwrap(), 1000);
        let mut file = entries.next().unwrap().unwrap();
        assert_eq!(file.path().unwrap().to_str(), Some("run/matara/token"));
        assert_eq!(file.header().mode().unwrap(), 0o400);
        assert_eq!(file.header().uid().unwrap(), 1000);
        assert_eq!(file.header().gid().unwrap(), 1000);
        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, token.expose());
        assert!(entries.next().is_none());
    }
}
