//! The Docker Engine API on the socket, through bollard.

use std::collections::HashMap;

use bollard::errors::Error as BollardError;
use std::sync::{Arc, Mutex};

use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, EndpointSettings, HostConfig, Mount, MountType,
    NetworkingConfig, RestartPolicy, RestartPolicyNameEnum, VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ListContainersOptionsBuilder,
    ListVolumesOptionsBuilder, LogsOptionsBuilder, RemoveContainerOptionsBuilder,
    RemoveVolumeOptionsBuilder, UploadToContainerOptionsBuilder,
};
use futures_util::StreamExt;

use crate::decide::FromDocker;
use crate::model::{Container, Role, Spec, State, Volume};
use crate::ports::{Docker, Pull};

/// The install a thing belongs to (`MATARA_DOCKER_INSTANCE`). Nothing without this instance's value is ever
/// listed, changed or removed.
pub const INSTANCE: &str = "matara.instance";
pub const ROLE: &str = "matara.role";
pub const FLOOR: &str = "matara.floor";
pub const ITEM: &str = "matara.work-item";
pub const SPEC: &str = "matara.spec";
pub const IMAGE: &str = "matara.image";
pub const IMAGE_ID: &str = "matara.image-id";

pub struct Engine {
    docker: bollard::Docker,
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
    let mut l = HashMap::from([
        (INSTANCE.to_owned(), instance.to_owned()),
        (ROLE.to_owned(), spec.role.label().to_owned()),
        (FLOOR.to_owned(), spec.floor.clone()),
        (SPEC.to_owned(), spec.hash()),
        (IMAGE.to_owned(), spec.image.clone()),
        (IMAGE_ID.to_owned(), spec.image_id.clone()),
    ]);
    if let Some(i) = &spec.item {
        l.insert(ITEM.into(), i.clone());
    }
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
            ("com.docker.compose.config-hash".to_owned(), spec.hash()),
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
    ]);
    if let Some(i) = &spec.item {
        labels.insert(ITEM.into(), i.clone());
    }
    if let Some(p) = compose_project {
        labels.insert("com.docker.compose.project".into(), p.to_owned());
        labels.insert("com.docker.compose.volume".into(), volume.to_owned());
    }
    labels
}

impl Engine {
    pub fn connect(name: &str, compose_project: Option<String>) -> Result<Self, String> {
        let docker = bollard::Docker::connect_with_local_defaults().map_err(|e| e.to_string())?;
        Ok(Engine {
            docker,
            pulls: Arc::default(),
            compose_project,
            name: name.into(),
        })
    }

    fn filter(&self) -> HashMap<String, Vec<String>> {
        HashMap::from([(
            "label".to_owned(),
            vec![format!("{INSTANCE}={}", self.name)],
        )])
    }

    /// A tar of the spec's files, with their directories (0500), owner and mode.
    fn archive(spec: &Spec) -> Result<Vec<u8>, String> {
        let mut b = tar::Builder::new(Vec::new());
        let mut dirs = std::collections::BTreeSet::new();
        for f in &spec.files {
            let path = f.path.trim_start_matches('/');
            if let Some((dir, _)) = path.rsplit_once('/') {
                // Only the file's own folder: the image's folders above it are left as they are.
                if dirs.insert(dir.to_owned()) {
                    let mut h = tar::Header::new_gnu();
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_mode(0o500);
                    h.set_uid(f.uid);
                    h.set_gid(f.uid);
                    h.set_size(0);
                    b.append_data(&mut h, format!("{dir}/"), std::io::empty())
                        .map_err(|e| e.to_string())?;
                }
            }
            let data = f.content.expose().as_bytes();
            let mut h = tar::Header::new_gnu();
            h.set_mode(f.mode);
            h.set_uid(f.uid);
            h.set_gid(f.uid);
            h.set_size(data.len() as u64);
            b.append_data(&mut h, path, data)
                .map_err(|e| e.to_string())?;
        }
        b.into_inner().map_err(|e| e.to_string())
    }
}

impl Docker for Engine {
    async fn seen(&self) -> Result<FromDocker, String> {
        let opts = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&self.filter())
            .build();
        let list = self
            .docker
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
                    let i = self
                        .docker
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
                role: match labels.get(ROLE).map(String::as_str) {
                    Some("floor-services") => Some(Role::FloorServices),
                    Some("runner") => Some(Role::Runner),
                    _ => None,
                },
                floor: labels.get(FLOOR).cloned().unwrap_or_default(),
                item: labels.get(ITEM).cloned(),
                spec: labels.get(SPEC).cloned().unwrap_or_default(),
                state,
            });
        }
        let opts = ListVolumesOptionsBuilder::default()
            .filters(&self.filter())
            .build();
        let vols = self
            .docker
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
        match self.docker.inspect_image(name).await {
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
        let (docker, all, name) = (self.docker.clone(), self.pulls.clone(), name.to_owned());
        tokio::spawn(async move {
            let opts = CreateImageOptionsBuilder::default()
                .from_image(&name)
                .build();
            let mut s = docker.create_image(Some(opts), None, None);
            let mut done = Ok(());
            while let Some(r) = s.next().await {
                if let Err(e) = r {
                    done = Err(e.to_string());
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
            .tail("40")
            .build();
        let mut s = self.docker.logs(name, Some(opts));
        let mut out = String::new();
        while let Some(line) = s.next().await {
            out += &line.map_err(|e| e.to_string())?.to_string();
        }
        Ok(out)
    }

    async fn start(&self, spec: &Spec) -> Result<(), String> {
        for (v, _) in &spec.volumes {
            let labels = volume_labels(&self.name, self.compose_project.as_deref(), spec, v);
            let req = VolumeCreateRequest {
                name: Some(v.clone()),
                labels: Some(labels),
                ..Default::default()
            };
            self.docker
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
            restart_policy: spec.restart_on_failure.then_some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::ON_FAILURE),
                maximum_retry_count: None,
            }),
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
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    spec.network.clone(),
                    EndpointSettings {
                        aliases: Some(spec.aliases.clone()),
                        ..Default::default()
                    },
                )])),
            }),
            ..Default::default()
        };
        let opts = CreateContainerOptionsBuilder::default()
            .name(&spec.name)
            .build();
        self.docker
            .create_container(Some(opts), body)
            .await
            .map_err(|e| format!("create {}: {e}", spec.name))?;
        if !spec.files.is_empty() {
            let tar = Engine::archive(spec)?;
            let opts = UploadToContainerOptionsBuilder::default().path("/").build();
            self.docker
                .upload_to_container(&spec.name, Some(opts), bollard::body_full(tar.into()))
                .await
                .map_err(|e| format!("files of {}: {e}", spec.name))?;
        }
        self.docker
            .start_container(&spec.name, None)
            .await
            .map_err(|e| format!("start {}: {e}", spec.name))
    }

    async fn unpause(&self, name: &str) -> Result<(), String> {
        self.docker
            .unpause_container(name)
            .await
            .map_err(|e| e.to_string())
    }

    async fn remove_container(&self, name: &str) -> Result<(), String> {
        let opts = RemoveContainerOptionsBuilder::default().force(true).build();
        match self.docker.remove_container(name, Some(opts)).await {
            Err(e) if status(&e) != Some(404) => Err(e.to_string()),
            _ => Ok(()),
        }
    }

    async fn remove_volume(&self, name: &str) -> Result<(), String> {
        let opts = RemoveVolumeOptionsBuilder::default().build();
        match self.docker.remove_volume(name, Some(opts)).await {
            Err(e) if status(&e) != Some(404) => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}
