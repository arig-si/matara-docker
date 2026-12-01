//! Create the daemon-side payload and start disposable checks and real runners.

use std::collections::HashMap;
use std::time::Duration;

use bollard::container::LogOutput;
use bollard::models::{
    ContainerCreateBody, HealthConfig, HostConfig, HostConfigLogConfig, Mount, MountTmpfsOptions,
    MountType, MountVolumeOptions, VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, LogsOptionsBuilder, UploadToContainerOptionsBuilder,
};
use futures_util::StreamExt;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::time::timeout;

use super::{
    BollardError, DockerClient, INSTANCE, ITEM, ROLE, container_labels, status, volume_labels,
};
use crate::cache::{CacheCheck, CacheStore, PayloadVolume, nonce};
use crate::model::{Secret, Spec};
use crate::ports::{Docker, LaunchError};
use crate::spec::{
    HOME, PAYLOAD_LAYOUT, PAYLOAD_ROOT, RUNNER_PATH, RUNNER_USER, STATION_ENV, WORK,
};

pub(super) const CACHE_ROLE: &str = "payload-cache";
pub(super) const HELPER_ROLE: &str = "launch-helper";
const CACHE_DONOR: &str = "matara.payload-donor";
const CACHE_LAYOUT: &str = "matara.payload-layout";
const CACHE_STAMP: &str = "matara.payload-stamp";
const HELPER_EXPIRES: &str = "matara.expires";
const CACHE_TARGET: &str = "/mnt/matara-cache";
const HELPER_PATH: &str = "PATH=/usr/sbin:/usr/bin:/sbin:/bin";

const PROBE_DEADLINE: Duration = Duration::from_secs(30);
const CACHE_DEADLINE: Duration = Duration::from_secs(180);
const CLEANUP_DEADLINE: Duration = Duration::from_secs(10);
const ABI_REJECTION: &str =
    "The Station image needs a Debian-compatible glibc loader, libstdc++ and libgcc.";
const EXEC_REJECTION: &str = "The Station image cannot execute the Matara Runner.";

fn volume_mount(name: &str, path: &str, read_only: bool) -> Mount {
    Mount {
        source: Some(name.into()),
        target: Some(path.into()),
        typ: Some(MountType::VOLUME),
        read_only: Some(read_only),
        volume_options: Some(MountVolumeOptions {
            no_copy: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn disposable_mount(path: &str) -> Mount {
    Mount {
        target: Some(path.into()),
        typ: Some(MountType::TMPFS),
        tmpfs_options: Some(MountTmpfsOptions {
            mode: Some(0o1777),
            size_bytes: Some(16 << 20),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn item_mounts(spec: &Spec) -> Vec<Mount> {
    spec.volumes
        .iter()
        .map(|(name, path)| volume_mount(name, path, false))
        .collect()
}

fn container(
    image: &str,
    user: &str,
    cwd: &str,
    argv: Vec<String>,
    host: HostConfig,
) -> ContainerCreateBody {
    ContainerCreateBody {
        image: Some(image.into()),
        entrypoint: Some(argv),
        cmd: Some(Vec::new()),
        user: Some(user.into()),
        working_dir: Some(cwd.into()),
        healthcheck: Some(HealthConfig {
            test: Some(vec!["NONE".into()]),
            ..Default::default()
        }),
        host_config: Some(host),
        ..Default::default()
    }
}

fn station_host(spec: &Spec, mounts: Vec<Mount>, network: &str) -> HostConfig {
    HostConfig {
        mounts: Some(mounts),
        network_mode: Some(network.into()),
        cap_drop: Some(vec!["ALL".into()]),
        security_opt: Some(vec!["no-new-privileges".into()]),
        memory: Some(spec.memory_bytes),
        nano_cpus: Some(spec.nano_cpus),
        ..Default::default()
    }
}

pub(crate) fn runner_body(
    spec: &Spec,
    payload: &PayloadVolume,
    labels: HashMap<String, String>,
) -> ContainerCreateBody {
    let mut mounts = item_mounts(spec);
    mounts.push(volume_mount(&payload.name, PAYLOAD_ROOT, true));
    let host = station_host(spec, mounts, &spec.network);
    let mut body = container(
        &spec.image_id,
        RUNNER_USER,
        WORK,
        vec![RUNNER_PATH.into()],
        host,
    );
    body.env = Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect());
    body.labels = Some(labels);
    body
}

fn probe_body(spec: &Spec, image: &str, payload: &PayloadVolume) -> ContainerCreateBody {
    let mounts = vec![
        volume_mount(&payload.name, PAYLOAD_ROOT, true),
        disposable_mount(WORK),
        disposable_mount(HOME),
    ];
    let mut host = station_host(spec, mounts, "none");
    // The probe's protocol is read from stdout even when the daemon's default driver does not keep logs.
    host.log_config = Some(HostConfigLogConfig {
        typ: Some("json-file".into()),
        config: Some(HashMap::from([
            ("max-size".into(), "16k".into()),
            ("max-file".into(), "1".into()),
        ])),
    });
    let mut body = container(
        image,
        RUNNER_USER,
        WORK,
        vec![RUNNER_PATH.into(), "--check-image".into()],
        host,
    );
    body.tty = Some(false);
    body.env = Some(
        spec.env
            .iter()
            .filter(|(key, _)| STATION_ENV.iter().any(|(safe, _)| key == safe))
            .map(|(k, v)| format!("{k}={v}"))
            .collect(),
    );
    body
}

fn payload_helper(donor: &str, payload: &PayloadVolume, publish: bool) -> ContainerCreateBody {
    // Bound the process inside Docker if the Runtime disappears while it is running.
    let argv = vec![
        "/usr/bin/timeout".into(),
        "--kill-after=2s".into(),
        CACHE_DEADLINE.as_secs().to_string(),
        "/bin/bash".into(),
        "-c".into(),
        include_str!("../prepare-payload.sh").into(),
        "matara".into(),
        format!("{PAYLOAD_ROOT}/{PAYLOAD_LAYOUT}"),
        CACHE_TARGET.into(),
        PAYLOAD_LAYOUT.into(),
        if publish { "prepare" } else { "check" }.into(),
    ];
    let host = HostConfig {
        mounts: Some(vec![volume_mount(&payload.name, CACHE_TARGET, false)]),
        network_mode: Some("none".into()),
        security_opt: Some(vec!["no-new-privileges".into()]),
        ..Default::default()
    };
    let mut body = container(donor, "0:0", "/", argv, host);
    body.env = Some(vec![HELPER_PATH.into()]);
    body
}

#[derive(Debug)]
enum JobError {
    Start(BollardError),
    Other(String),
}

impl From<String> for JobError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl JobError {
    fn message(self) -> String {
        match self {
            Self::Start(error) => format!("start disposable container: {error}"),
            Self::Other(error) => error,
        }
    }
}

struct JobOutput {
    code: i64,
    stdout: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeReport {
    version: u32,
    result: ProbeResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ProbeResult {
    Ok,
    Shell,
    Git,
    Abi,
    Tmp,
}

fn probe_result(output: &JobOutput) -> Result<(), LaunchError> {
    use ProbeResult::{Abi, Git, Ok as Compatible, Shell, Tmp};
    match (
        output.code,
        serde_json::from_slice::<ProbeReport>(&output.stdout),
    ) {
        (
            0,
            Ok(ProbeReport {
                version: 1,
                result: Compatible,
            }),
        ) => Ok(()),
        (78, Ok(ProbeReport { version: 1, result })) => {
            let reason = match result {
                Shell => "The Station image cannot execute /bin/sh.",
                Git => "The Station image needs working Git on its PATH.",
                Abi => ABI_REJECTION,
                Tmp => "The Station image needs a writable /tmp.",
                Compatible => {
                    return Err(LaunchError::Infrastructure(
                        "invalid image preflight status".into(),
                    ));
                }
            };
            Err(LaunchError::Incompatible(reason))
        }
        (code, _) => Err(LaunchError::Infrastructure(format!(
            "invalid image preflight result (exit {code})"
        ))),
    }
}

fn runner_exec_error(error: &BollardError) -> bool {
    let BollardError::DockerResponseServerError {
        status_code: 400 | 500,
        message,
    } = error
    else {
        return false;
    };
    let message = message.strip_suffix(": unknown").unwrap_or(message);
    let prefixes = [
        format!("exec {RUNNER_PATH}: "),
        format!("exec: \"{RUNNER_PATH}\": "),
    ];
    prefixes.iter().any(|exec| {
        let Some((context, detail)) = message.rsplit_once(exec) else {
            return false;
        };
        let engine_exec = context.is_empty()
            || [
                "OCI runtime create failed: ",
                "unable to start container process: ",
                "container init caused: ",
            ]
            .iter()
            .any(|prefix| context.ends_with(prefix));
        let stat = format!("stat {RUNNER_PATH}: ");
        engine_exec
            && matches!(
                detail.strip_prefix(&stat).unwrap_or(detail),
                "exec format error"
                    | "no such file or directory"
                    | "permission denied"
                    | "operation not permitted"
            )
    })
}

impl DockerClient {
    async fn confirm_payload(&self, payload: &PayloadVolume, donor: &str) -> Result<(), String> {
        if self.lookup(&payload.name, donor).await?.as_ref() == Some(payload) {
            Ok(())
        } else {
            Err(format!(
                "payload cache {} was replaced before use",
                payload.name
            ))
        }
    }

    pub(super) async fn reap_helper(&self, id: Option<&str>, labels: &HashMap<String, String>) {
        if let Some(id) = id
            && labels
                .get(HELPER_EXPIRES)
                .and_then(|expiry| expiry.parse::<i64>().ok())
                .is_some_and(|expiry| OffsetDateTime::now_utc().unix_timestamp() >= expiry)
            && let Err(error) = self.remove_container(id).await
        {
            tracing::warn!(container = %id, %error, "cannot remove an expired launch helper");
        }
    }

    async fn job(
        &self,
        mut body: ContainerCreateBody,
        (payload, donor): (&PayloadVolume, &str),
        deadline: Duration,
        capture_stdout: bool,
    ) -> Result<JobOutput, JobError> {
        let name = format!("matara-launch-{}", nonce()?);
        let expires = OffsetDateTime::now_utc().unix_timestamp() + deadline.as_secs() as i64 + 60;
        body.labels = Some(HashMap::from([
            (INSTANCE.into(), self.name.clone()),
            (ROLE.into(), HELPER_ROLE.into()),
            (HELPER_EXPIRES.into(), expires.to_string()),
        ]));
        let opts = CreateContainerOptionsBuilder::default().name(&name).build();
        let docker = self.client();
        let mut id = None;
        let operation = async {
            let created = docker
                .create_container(Some(opts), body)
                .await
                .map_err(|e| format!("create disposable container: {e}"))?;
            let id = id.insert(created.id);
            self.confirm_payload(payload, donor).await?;
            docker
                .start_container(id, None)
                .await
                .map_err(JobError::Start)?;
            let mut wait = docker.wait_container(id, None);
            let code = match wait.next().await {
                Some(Ok(w))
                    if w.error
                        .as_ref()
                        .and_then(|err| err.message.as_deref())
                        .unwrap_or("")
                        .is_empty() =>
                {
                    w.status_code
                }
                // Bollard represents nonzero process exits as an error even when the daemon supplied no error.
                Some(Err(BollardError::DockerContainerWaitError { code, error }))
                    if error.is_empty() =>
                {
                    code
                }
                Some(Err(e)) => {
                    return Err(JobError::Other(format!(
                        "wait for disposable container: {e}"
                    )));
                }
                _ => {
                    return Err(JobError::Other(
                        "no disposable container exit status".into(),
                    ));
                }
            };
            let mut stdout = Vec::new();
            if capture_stdout {
                let inspected = docker
                    .inspect_container(id, None)
                    .await
                    .map_err(|e| e.to_string())?;
                if !inspected.state.is_some_and(|state| {
                    state.oom_killed == Some(false) && state.exit_code == Some(code)
                }) {
                    return Err(JobError::Other(
                        "image preflight was OOM-killed or its exit was unconfirmed".into(),
                    ));
                }
                let opts = LogsOptionsBuilder::default().stdout(true).build();
                let mut logs = docker.logs(id, Some(opts));
                while let Some(line) = logs.next().await {
                    if let LogOutput::StdOut { message } = line.map_err(|e| e.to_string())? {
                        if stdout.len() + message.len() > 4096 {
                            return Err(JobError::Other(
                                "image preflight output exceeded 4096 bytes".into(),
                            ));
                        }
                        stdout.extend_from_slice(&message);
                    }
                }
            }
            Ok(JobOutput { code, stdout })
        };
        let result = timeout(deadline, operation)
            .await
            .unwrap_or_else(|_| Err(JobError::Other("disposable container timed out".into())));
        // A create that timed out may still have made the container. Its unique name and expiry cover both races.
        timeout(
            CLEANUP_DEADLINE,
            self.remove_container(id.as_deref().unwrap_or(&name)),
        )
        .await
        .map_err(|_| String::from("disposable container cleanup timed out"))??;
        result
    }

    async fn check_image(&self, spec: &Spec, payload: &PayloadVolume) -> Result<(), LaunchError> {
        let key = (payload.stamp.clone(), spec.image_id.clone());
        if self.probes.lock().unwrap().contains(&key) {
            return Ok(());
        }
        let body = probe_body(spec, &spec.image_id, payload);
        match self
            .job(body, (payload, &spec.donor_id), PROBE_DEADLINE, true)
            .await
        {
            Ok(output) => {
                let result = probe_result(&output);
                if matches!(result, Err(LaunchError::Incompatible(ABI_REJECTION))) {
                    self.cache.revalidate(self, payload, &spec.donor_id).await?;
                }
                result?;
            }
            Err(JobError::Start(error)) => {
                return Err(self.classify_start(spec, payload, error).await);
            }
            Err(error) => return Err(error.message().into()),
        }
        self.probes.lock().unwrap().insert(key);
        Ok(())
    }

    async fn classify_start(
        &self,
        spec: &Spec,
        payload: &PayloadVolume,
        error: BollardError,
    ) -> LaunchError {
        if runner_exec_error(&error) {
            self.probes
                .lock()
                .unwrap()
                .remove(&(payload.stamp.clone(), spec.image_id.clone()));
            if let Err(error) = self.cache.revalidate(self, payload, &spec.donor_id).await {
                return LaunchError::Infrastructure(error);
            }
            let control = probe_body(spec, &spec.donor_id, payload);
            match self
                .job(control, (payload, &spec.donor_id), PROBE_DEADLINE, true)
                .await
            {
                Ok(output) if probe_result(&output).is_ok() => {
                    return LaunchError::Incompatible(EXEC_REJECTION);
                }
                Ok(_) => {
                    return LaunchError::Infrastructure(
                        "donor control preflight did not pass".into(),
                    );
                }
                Err(error) => return LaunchError::Infrastructure(error.message()),
            }
        }
        LaunchError::Infrastructure(format!("start runner process: {error}"))
    }

    pub(super) async fn prepare_launch(&self, spec: &Spec) -> Result<PayloadVolume, LaunchError> {
        let payload = self.cache.prepare(self, &self.name, &spec.donor_id).await?;
        self.check_image(spec, &payload).await?;
        for (name, _) in &spec.volumes {
            let labels = volume_labels(&self.name, self.compose_project.as_deref(), spec, name);
            let req = VolumeCreateRequest {
                name: Some(name.clone()),
                labels: Some(labels),
                driver: Some("local".into()),
                ..Default::default()
            };
            let volume = self
                .client()
                .create_volume(req)
                .await
                .map_err(|e| format!("volume {name}: {e}"))?;
            self.check_item_volume(spec, &volume)?;
        }
        Ok(payload)
    }

    fn check_item_volume(
        &self,
        spec: &Spec,
        volume: &bollard::models::Volume,
    ) -> Result<(), String> {
        if volume.labels.get(INSTANCE) == Some(&self.name)
            && volume.labels.get(ITEM) == Some(&spec.item)
        {
            Ok(())
        } else {
            Err(format!(
                "volume {} is not owned by Work Item {}",
                volume.name, spec.item
            ))
        }
    }

    pub(super) async fn start_runner(
        &self,
        spec: &Spec,
        payload: &PayloadVolume,
        token: &Secret,
    ) -> Result<(), LaunchError> {
        let labels = container_labels(&self.name, self.compose_project.as_deref(), spec);
        let body = runner_body(spec, payload, labels);
        let opts = CreateContainerOptionsBuilder::default()
            .name(&spec.name)
            .build();
        let docker = self.client();
        let created = docker
            .create_container(Some(opts), body)
            .await
            .map_err(|e| format!("create {}: {e}", spec.name))?;
        let result = self.launch_created(spec, payload, token, &created.id).await;
        if result.is_err() {
            self.remove_container(&created.id).await?;
        }
        result
    }

    async fn launch_created(
        &self,
        spec: &Spec,
        payload: &PayloadVolume,
        token: &Secret,
        id: &str,
    ) -> Result<(), LaunchError> {
        // The container now holds references. Docker can silently create empty volumes during create.
        self.confirm_payload(payload, &spec.donor_id).await?;
        let docker = self.client();
        for (name, _) in &spec.volumes {
            let volume = docker
                .inspect_volume(name)
                .await
                .map_err(|e| format!("inspect volume {name}: {e}"))?;
            self.check_item_volume(spec, &volume)?;
        }
        let tar = DockerClient::launch_archive(token)?;
        let opts = UploadToContainerOptionsBuilder::default()
            .path("/")
            .no_overwrite_dir_non_dir("true")
            .build();
        docker
            .upload_to_container(id, Some(opts), bollard::body_full(tar.into()))
            .await
            .map_err(|e| format!("initialize mount roots and upload runner token: {e}"))?;
        match docker.start_container(id, None).await {
            Ok(()) => Ok(()),
            Err(error) => Err(self.classify_start(spec, payload, error).await),
        }
    }

    fn cache_volume(
        &self,
        volume: bollard::models::Volume,
        donor: &str,
    ) -> Result<PayloadVolume, String> {
        let labels = &volume.labels;
        let label = |key| labels.get(key).map(String::as_str);
        let stamp = if volume.driver != "local" || !volume.options.is_empty() {
            None
        } else if labels.is_empty() {
            Some("")
        } else if label(INSTANCE) == Some(&self.name)
            && label(ROLE) == Some(CACHE_ROLE)
            && label(CACHE_LAYOUT) == Some(PAYLOAD_LAYOUT)
            && label(CACHE_DONOR) == Some(donor)
        {
            label(CACHE_STAMP).filter(|stamp| !stamp.is_empty())
        } else {
            None
        };
        match stamp {
            Some(stamp) => Ok(PayloadVolume {
                name: volume.name,
                stamp: stamp.into(),
            }),
            None => Err(format!(
                "unexpected identity for payload cache {}",
                volume.name
            )),
        }
    }
}

impl CacheStore for DockerClient {
    async fn lookup(&self, name: &str, donor: &str) -> Result<Option<PayloadVolume>, String> {
        match self.client().inspect_volume(name).await {
            Ok(volume) => self.cache_volume(volume, donor).map(Some),
            Err(error) if status(&error) == Some(404) => Ok(None),
            Err(error) => Err(format!("inspect payload cache {name}: {error}")),
        }
    }

    async fn create(&self, name: &str, donor: &str) -> Result<PayloadVolume, String> {
        let labels = HashMap::from([
            (INSTANCE.into(), self.name.clone()),
            (ROLE.into(), CACHE_ROLE.into()),
            (CACHE_LAYOUT.into(), PAYLOAD_LAYOUT.into()),
            (CACHE_DONOR.into(), donor.into()),
            (CACHE_STAMP.into(), nonce()?),
        ]);
        let req = VolumeCreateRequest {
            name: Some(name.into()),
            driver: Some("local".into()),
            labels: Some(labels),
            ..Default::default()
        };
        let volume = self
            .client()
            .create_volume(req)
            .await
            .map_err(|e| format!("create payload cache {name}: {e}"))?;
        self.cache_volume(volume, donor)
    }

    async fn verify(
        &self,
        payload: &PayloadVolume,
        donor: &str,
        publish: bool,
    ) -> Result<CacheCheck, String> {
        let helper = payload_helper(donor, payload, publish);
        let output = self
            .job(helper, (payload, donor), CACHE_DEADLINE, false)
            .await
            .map_err(JobError::message)?;
        match output.code {
            0 => Ok(CacheCheck::Valid),
            65 => Ok(CacheCheck::Corrupt),
            code => Err(format!(
                "cannot verify payload cache {} (exit {code})",
                payload.name
            )),
        }
    }

    async fn discard(&self, payload: &PayloadVolume, donor: &str) -> Result<(), String> {
        if self.lookup(&payload.name, donor).await?.as_ref() == Some(payload) {
            self.remove_volume(&payload.name).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_exec_errors_for_the_exact_runner_qualify_for_a_donor_control() {
        let engine = |message: &str| BollardError::DockerResponseServerError {
            status_code: 500,
            message: message.into(),
        };
        assert!(runner_exec_error(&engine(&format!(
            "failed to create task for container: OCI runtime create failed: unable to start container process: exec {RUNNER_PATH}: exec format error: unknown"
        ))));
        assert!(runner_exec_error(&engine(&format!(
            "exec: \"{RUNNER_PATH}\": stat {RUNNER_PATH}: no such file or directory"
        ))));
        for message in [
            "failed to join network: no such file or directory".into(),
            format!("error mounting {RUNNER_PATH}: permission denied"),
            format!("exec {RUNNER_PATH}.old: exec format error"),
            format!("exec {RUNNER_PATH}: resource temporarily unavailable"),
            format!("exec: \"{RUNNER_PATH}\": stat /work: no such file or directory"),
        ] {
            assert!(!runner_exec_error(&engine(&message)), "{message}");
        }
    }

    #[test]
    fn preflight_requires_the_v1_json_object_and_its_matching_exit_status() {
        let result = |code, bytes: &str| {
            probe_result(&JobOutput {
                code,
                stdout: bytes.as_bytes().to_vec(),
            })
        };
        assert!(result(0, r#"{"version":1,"result":"ok"}"#).is_ok());
        assert!(matches!(
            result(78, r#"{"version":1,"result":"shell"}"#),
            Err(LaunchError::Incompatible(
                "The Station image cannot execute /bin/sh."
            ))
        ));
        for (code, bytes) in [
            (0, r#"{"version":1,"result":"shell"}"#),
            (78, r#"{"version":1,"result":"ok"}"#),
            (78, r#"{"version":2,"result":"shell"}"#),
            (78, r#"{"version":1,"result":"unknown"}"#),
            (78, "permission denied"),
            (137, r#"{"version":1,"result":"shell"}"#),
        ] {
            assert!(matches!(
                result(code, bytes),
                Err(LaunchError::Infrastructure(_))
            ));
        }
    }
}
