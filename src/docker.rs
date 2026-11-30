//! The Docker Engine API on the socket, through bollard.

use std::collections::HashMap;

use bollard::errors::Error as BollardError;
use std::sync::{Arc, Mutex};

use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, HostConfig, Mount, MountType,
    VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ListContainersOptionsBuilder,
    ListVolumesOptionsBuilder, LogsOptionsBuilder, RemoveContainerOptionsBuilder,
    RemoveVolumeOptionsBuilder, UploadToContainerOptionsBuilder,
};
use futures_util::StreamExt;
use tokio::sync::OnceCell;

use crate::decide::FromDocker;
use crate::model::{Container, Secret, Spec, State, Volume};
use crate::ports::{Docker, Pull};
use crate::spec::{RUNNER_TOKEN_PATH, RUNNER_UID};

/// The install a thing belongs to (`MATARA_DOCKER_INSTANCE`). Nothing without this instance's value is ever
/// listed, changed or removed.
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
    /// The value of `matara.instance` on everything this instance makes.
    name: String,
}

fn status(e: &BollardError) -> Option<u16> {
    match e {
        BollardError::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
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

    /// Docker extracts the tar as root, with the runner's UID and private modes in the headers.
    fn archive(token: &Secret) -> Result<Vec<u8>, String> {
        let mut archive = tar::Builder::new(Vec::new());
        let path = RUNNER_TOKEN_PATH.trim_start_matches('/');
        let (dir, _) = path.rsplit_once('/').expect("runner token has a directory");
        let mut folder = tar::Header::new_gnu();
        folder.set_entry_type(tar::EntryType::Directory);
        folder.set_mode(0o500);
        folder.set_uid(RUNNER_UID);
        folder.set_gid(RUNNER_UID);
        folder.set_size(0);
        archive
            .append_data(&mut folder, dir, std::io::empty())
            .map_err(|e| e.to_string())?;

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
        let volumes = vols
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(|v| Volume {
                floor: v.labels.get(FLOOR).cloned().unwrap_or_default(),
                item: v.labels.get(ITEM).cloned(),
                name: v.name,
            })
            .collect();
        Ok(FromDocker {
            containers,
            volumes,
            images: Default::default(),
        })
    }

    async fn image(&self, name: &str) -> Result<Option<String>, String> {
        match self.client().inspect_image(name).await {
            Ok(i) => Ok(i.id),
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

    async fn start(&self, spec: &Spec, token: &Secret) -> Result<(), String> {
        for (v, _) in &spec.volumes {
            let labels = volume_labels(&self.name, self.compose_project.as_deref(), spec, v);
            let req = VolumeCreateRequest {
                name: Some(v.clone()),
                labels: Some(labels),
                ..Default::default()
            };
            self.client()
                .create_volume(req)
                .await
                .map_err(|e| format!("volume {v}: {e}"))?;
        }
        let host = HostConfig {
            mounts: Some(
                spec.volumes
                    .iter()
                    .map(|(v, p)| Mount {
                        source: Some(v.clone()),
                        target: Some(p.clone()),
                        typ: Some(MountType::VOLUME),
                        ..Default::default()
                    })
                    .collect(),
            ),
            network_mode: Some(spec.network.clone()),
            cap_drop: Some(vec!["ALL".into()]),
            security_opt: Some(vec!["no-new-privileges".into()]),
            memory: Some(spec.memory_bytes),
            nano_cpus: Some(spec.nano_cpus),
            ..Default::default()
        };
        let body = ContainerCreateBody {
            // Started from the image id it was checked against, so the container is what its label says.
            image: Some(if spec.image_id.is_empty() {
                spec.image.clone()
            } else {
                spec.image_id.clone()
            }),
            user: spec.user.clone(),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(container_labels(
                &self.name,
                self.compose_project.as_deref(),
                spec,
            )),
            host_config: Some(host),
            ..Default::default()
        };
        let opts = CreateContainerOptionsBuilder::default()
            .name(&spec.name)
            .build();
        self.client()
            .create_container(Some(opts), body)
            .await
            .map_err(|e| format!("create {}: {e}", spec.name))?;
        let tar = DockerClient::archive(token)?;
        let opts = UploadToContainerOptionsBuilder::default().path("/").build();
        self.client()
            .upload_to_container(&spec.name, Some(opts), bollard::body_full(tar.into()))
            .await
            .map_err(|e| format!("runner token file for {}: {e}", spec.name))?;
        self.client()
            .start_container(&spec.name, None)
            .await
            .map_err(|e| format!("start {}: {e}", spec.name))
    }

    async fn remove_container(&self, name: &str) -> Result<(), String> {
        let opts = RemoveContainerOptionsBuilder::default().force(true).build();
        match self.client().remove_container(name, Some(opts)).await {
            Err(e) if status(&e) != Some(404) => Err(e.to_string()),
            _ => Ok(()),
        }
    }

    async fn remove_volume(&self, name: &str) -> Result<(), String> {
        let opts = RemoveVolumeOptionsBuilder::default().build();
        match self.client().remove_volume(name, Some(opts)).await {
            Err(e) if status(&e) != Some(404) => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn the_runner_token_archive_has_private_modes_and_runner_ownership() {
        let token = Secret::new("runner-secret");
        let tar = DockerClient::archive(&token).unwrap();
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut entries = archive.entries().unwrap();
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
