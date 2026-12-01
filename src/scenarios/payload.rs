//! Fake Docker decisions with real daemon-cache bookkeeping and publication commands.

use std::fs;
use std::path::PathBuf;

use super::*;
use crate::cache::{CacheCheck, CacheStore, nonce};

#[derive(Default)]
pub(super) struct VolumeRoot {
    pub(super) uid: u64,
    pub(super) gid: u64,
    pub(super) mode: u32,
    files: BTreeMap<String, String>,
}

impl VolumeRoot {
    fn write(&mut self, uid: u64, content: &str) {
        assert_eq!(
            uid, self.uid,
            "the container user can write to the mount root"
        );
        assert_eq!(self.gid, 1000);
        assert_eq!(
            self.mode & 0o300,
            0o300,
            "the mount root is writable and searchable"
        );
        self.files.insert("saved".into(), content.into());
    }
}

struct CacheState {
    volumes: BTreeMap<String, PayloadVolume>,
    verified: usize,
}

pub(super) struct FakeCache {
    path: PathBuf,
    state: Mutex<CacheState>,
}

impl FakeCache {
    fn new() -> Arc<Self> {
        let path = std::env::temp_dir().join(format!("matara-payload-test-{}", nonce().unwrap()));
        fs::create_dir(&path).unwrap();
        Arc::new(Self {
            path,
            state: Mutex::new(CacheState {
                volumes: BTreeMap::new(),
                verified: 0,
            }),
        })
    }

    fn donor(&self, donor: &str) -> PathBuf {
        self.path.join(donor.trim_start_matches("sha256:"))
    }

    fn seed_donor(&self, donor: &str, version: &str) {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let path = self.donor(donor);
        fs::create_dir_all(path.join("bin")).unwrap();
        fs::write(path.join("bin/matarunner"), version).unwrap();
        fs::set_permissions(
            path.join("bin/matarunner"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("matarunner", path.join("bin/claude-agent-acp")).unwrap();
        symlink("matarunner", path.join("bin/codex-acp")).unwrap();
        fs::create_dir(path.join("runtime")).unwrap();
        symlink("../bin/matarunner", path.join("runtime/node")).unwrap();
    }

    fn cache(&self, volume: &PayloadVolume) -> PathBuf {
        self.path.join(&volume.name)
    }

    fn publications(&self) -> Vec<PayloadVolume> {
        self.state
            .lock()
            .unwrap()
            .volumes
            .values()
            .cloned()
            .collect()
    }

    fn validations(&self) -> usize {
        self.state.lock().unwrap().verified
    }
}

impl Drop for FakeCache {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}

impl CacheStore for FakeCache {
    async fn lookup(&self, name: &str, _: &str) -> Result<Option<PayloadVolume>, String> {
        Ok(self.state.lock().unwrap().volumes.get(name).cloned())
    }

    async fn create(&self, name: &str, _: &str) -> Result<PayloadVolume, String> {
        let mut state = self.state.lock().unwrap();
        if let Some(volume) = state.volumes.get(name) {
            return Ok(volume.clone());
        }
        let volume = PayloadVolume {
            name: name.into(),
            stamp: nonce()?,
        };
        fs::create_dir(self.cache(&volume)).unwrap();
        state.volumes.insert(name.into(), volume.clone());
        Ok(volume)
    }

    async fn verify(
        &self,
        volume: &PayloadVolume,
        donor: &str,
        publish: bool,
    ) -> Result<CacheCheck, String> {
        self.state.lock().unwrap().verified += 1;
        let result = tokio::process::Command::new("bash")
            .arg("-c")
            .arg(include_str!("../prepare-payload.sh"))
            .arg("matara")
            .arg(self.donor(donor))
            .arg(self.cache(volume))
            .arg("v1")
            .arg(if publish { "prepare" } else { "check" })
            .output()
            .await
            .unwrap();
        match result.status.code() {
            Some(0) => Ok(CacheCheck::Valid),
            Some(65) => Ok(CacheCheck::Corrupt),
            _ => Err(format!("cache helper failed: {result:?}")),
        }
    }

    async fn discard(&self, volume: &PayloadVolume, _: &str) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        assert_eq!(state.volumes.get(&volume.name), Some(volume));
        state.volumes.remove(&volume.name);
        fs::remove_dir_all(self.cache(volume)).unwrap();
        Ok(())
    }
}

fn debian(w: &World) {
    w.m.lock()
        .unwrap()
        .images
        .insert("r1".into(), "debian-git".into());
    w.d.lock()
        .unwrap()
        .images
        .insert("debian-git".into(), "sha256:debian".into());
}

fn with_cache() -> (World, Arc<FakeCache>) {
    let world = World::new();
    let cache = FakeCache::new();
    cache.seed_donor("sha256:runner1", "release one");
    world.d.lock().unwrap().payload = Some(cache.clone());
    debian(&world);
    (world, cache)
}

#[tokio::test]
async fn one_publication_serves_two_items_and_is_revalidated_without_copy_on_restart() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let (mut w, cache) = with_cache();
    w.add("a", "running");
    w.add("b", "running");
    w.pass().await;
    assert!(w.running("a") && w.running("b"));
    assert_eq!(cache.validations(), 1);
    let volumes = cache.publications();
    assert_eq!(volumes.len(), 1);
    let payload = cache.cache(&volumes[0]);
    let runner = payload.join("v1/bin/matarunner");
    assert_eq!(fs::read_to_string(&runner).unwrap(), "release one");
    assert_eq!(
        fs::metadata(&runner).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_link(payload.join("v1/bin/claude-agent-acp")).unwrap(),
        PathBuf::from("matarunner")
    );
    let inode = fs::metadata(&runner).unwrap().ino();

    w.restart();
    w.add("c", "running");
    w.pass().await;
    assert!(w.running("c"));
    assert_eq!(cache.validations(), 2);
    assert_eq!(fs::metadata(&runner).unwrap().ino(), inode);

    for id in ["a", "b", "c"] {
        w.want(id, "stopped");
    }
    w.pass().await;

    // A crashed copy left staging, with no publication. Two Runtimes may observe the volume.
    fs::rename(payload.join("v1"), payload.join(".staging")).unwrap();
    fs::write(payload.join(".staging/bin/matarunner"), "interrupted").unwrap();
    w.restart();
    let other = PayloadCache::default();
    let first = w.sup.docker.3.as_ref();
    let (left, right, same_runtime) = tokio::join!(
        first.prepare(cache.as_ref(), "md", "sha256:runner1"),
        other.prepare(cache.as_ref(), "md", "sha256:runner1"),
        first.prepare(cache.as_ref(), "md", "sha256:runner1"),
    );
    assert_eq!(left.unwrap(), right.unwrap());
    assert_eq!(same_runtime.unwrap(), volumes[0]);
    assert_eq!(cache.validations(), 4);
    assert!(!payload.join(".staging").exists());
    assert_eq!(fs::read_to_string(&runner).unwrap(), "release one");

    // An unused corrupt volume is replaced after verification. Pruning the replacement also invalidates
    // the in-memory record, even though the name will be the same next time.
    fs::write(&runner, "corrupt").unwrap();
    w.restart();
    w.add("d", "running");
    w.pass().await;
    let replacement = cache.publications().pop().unwrap();
    assert_ne!(replacement.stamp, volumes[0].stamp);
    assert!(w.running("d"));
    assert_eq!(fs::read_to_string(&runner).unwrap(), "release one");
    w.want("d", "stopped");
    w.pass().await;
    cache.discard(&replacement, "sha256:runner1").await.unwrap();
    w.add("e", "running");
    w.pass().await;
    assert!(w.running("e"));
    assert_ne!(cache.publications()[0].stamp, replacement.stamp);
}

#[tokio::test]
async fn an_updated_donor_changes_the_next_launch_and_keeps_the_station_and_old_runner() {
    let (mut w, cache) = with_cache();
    w.add("a", "running");
    w.pass().await;
    let old = w.d.lock().unwrap().launch_bodies["a"].clone();
    cache.seed_donor("sha256:runner2", "release two");
    w.sup.config.runner_image = "matarunner:next".into();
    w.d.lock()
        .unwrap()
        .images
        .insert("matarunner:next".into(), "sha256:runner2".into());
    w.add("b", "running");
    w.add_to("default", "running", "f1", "other-revision");
    w.pass().await;

    assert!(w.running("a") && w.running("b") && w.running("default"));
    assert_eq!(w.runner_spec("a").donor_id, "sha256:runner1");
    assert_eq!(w.runner_spec("b").donor_id, "sha256:runner2");
    assert_eq!(w.runner_spec("default").image_id, "sha256:runner2");
    assert_eq!(cache.validations(), 2);

    let d = w.d.lock().unwrap();
    assert_eq!(old, d.launch_bodies["a"]);
    assert_eq!(
        d.starts
            .iter()
            .filter(|name| name.as_str() == "md-run-build-a")
            .count(),
        1
    );
    let old = serde_json::to_value(old).unwrap();
    let custom = serde_json::to_value(&d.launch_bodies["b"]).unwrap();
    let default = serde_json::to_value(&d.launch_bodies["default"]).unwrap();
    assert_eq!(custom["Image"], old["Image"]);
    assert_eq!(custom["Image"], "sha256:debian");
    assert_eq!(default["Image"], "sha256:runner2");
    let mount = |body: &serde_json::Value| {
        body["HostConfig"]["Mounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["Target"] == "/opt/matara")
            .unwrap()
            .clone()
    };
    let before = mount(&old);
    let after = mount(&custom);
    assert_ne!(before["Source"], after["Source"]);
    assert_eq!(mount(&default), after);
    assert_eq!(after["Type"], "volume");
    assert_eq!(after["ReadOnly"], true);
    assert_eq!(after["VolumeOptions"]["NoCopy"], true);
    assert_eq!(
        custom["Entrypoint"],
        serde_json::json!(["/opt/matara/v1/bin/matarunner"])
    );
    assert_eq!(custom["Cmd"], serde_json::json!([]));
    assert_eq!(custom["Healthcheck"]["Test"], serde_json::json!(["NONE"]));
    assert_eq!(custom["WorkingDir"], "/work");
    let vars = custom["Env"].as_array().unwrap();
    assert!(vars.contains(&serde_json::json!("HOME=/home/matarunner")));
    assert!(vars.contains(&serde_json::json!(
        "MATARUNNER_CLAUDE_CODE_COMMAND=/opt/matara/v1/bin/claude-agent-acp"
    )));
    assert!(vars.contains(&serde_json::json!(
        "MATARUNNER_CODEX_COMMAND=/opt/matara/v1/bin/codex-acp"
    )));
    assert!(
        !vars
            .iter()
            .any(|v| v.as_str().unwrap().starts_with("PATH="))
    );
}

#[tokio::test]
async fn fresh_work_and_home_are_writable_by_numeric_uid_and_retained_on_replacement() {
    let mut w = World::new();
    debian(&w);
    w.add("a", "running");
    w.pass().await;
    let volumes = w.runner_spec("a").volumes;
    {
        let mut d = w.d.lock().unwrap();
        assert_eq!(d.launch_bodies["a"].user.as_deref(), Some("1000:1000"));
        for (name, target) in &volumes {
            d.roots.get_mut(name).unwrap().write(1000, target);
        }
    }
    w.ask_new_run("a");
    w.pass().await;
    assert_eq!(w.runner_spec("a").volumes, volumes);
    let d = w.d.lock().unwrap();
    let mounts = d.launch_bodies["a"]
        .host_config
        .as_ref()
        .unwrap()
        .mounts
        .as_ref()
        .unwrap();
    for (name, target) in volumes {
        let mount = mounts
            .iter()
            .find(|m| m.source.as_ref() == Some(&name))
            .unwrap();
        assert_eq!(mount.read_only, Some(false));
        assert_eq!(mount.volume_options.as_ref().unwrap().no_copy, Some(true));
        assert_eq!(d.roots[&name].files["saved"], target);
    }
}

#[tokio::test]
async fn a_platform_rejection_holds_once_without_preparing_or_minting() {
    let mut w = World::new();
    debian(&w);
    w.d.lock()
        .unwrap()
        .architectures
        .insert("debian-git".into(), "arm64".into());
    w.add("a", "running");
    w.passes(3).await;
    assert_eq!(w.d.lock().unwrap().prepares, 0);
    assert!(w.m.lock().unwrap().minted.is_empty());
    assert!(w.runner("a").is_none());
    let report = w.reports("a");
    assert_eq!(report.len(), 1);
    assert_eq!(
        serde_json::to_value(&report[0]).unwrap(),
        serde_json::json!({
            "value": "image_incompatible",
            "run": 1,
            "reason": "The Station image must be Linux and match the payload architecture.",
        })
    );
    assert_eq!(w.crashes("a"), 0);

    w.d.lock().unwrap().architectures.clear();
    w.retry("a");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.actual("a").unwrap().run, 2);
}

#[tokio::test]
async fn a_nested_station_volume_is_incompatible_and_a_nested_donor_volume_is_infrastructure() {
    let mut w = World::new();
    debian(&w);
    w.d.lock()
        .unwrap()
        .images_with_payload_volumes
        .insert("debian-git".into());
    w.add("station", "running");
    w.passes(3).await;

    let reports = w.reports("station");
    assert_eq!(reports.len(), 1);
    assert_eq!(
        serde_json::to_value(&reports[0]).unwrap(),
        serde_json::json!({
            "value": "image_incompatible",
            "run": 1,
            "reason": "The Station image declares a volume inside /opt/matara, where Matara mounts the Runner payload.",
        })
    );
    assert_eq!(w.crashes("station"), 0);

    {
        let mut d = w.d.lock().unwrap();
        d.images_with_payload_volumes.clear();
        d.images_with_payload_volumes.insert("matarunner".into());
    }
    w.add_to("donor", "running", "f1", "default-revision");
    w.pass().await;
    let reports = w.reports("donor");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].value, "crashed");
    assert!(
        reports[0]
            .reason
            .as_ref()
            .unwrap()
            .contains("payload donor")
    );
    assert_eq!(w.crashes("donor"), 1);
    assert_eq!(w.d.lock().unwrap().prepares, 0);
    assert!(w.m.lock().unwrap().minted.is_empty());
}
