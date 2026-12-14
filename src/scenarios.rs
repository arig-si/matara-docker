//! Scenarios: the whole pass against a fake Matara, a fake Docker and a fake clock.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

mod payload;

use crate::cache::{PayloadCache, PayloadVolume};
use crate::config::Config;
use crate::decide::FromDocker;
use crate::model::{
    Container, DesiredState, Floor, ImageInfo, Report, Run, RunState, Secret, Spec, State, Volume,
};
use crate::ports::{Clock, Docker, Error, LaunchError, Matara, Pull};
use crate::supervisor::Supervisor;

const RUNTIME_TOKEN: &str = "runtime-secret";
const MIN: i64 = 60;

// ---- Clock

#[derive(Clone)]
struct FakeClock(Arc<Mutex<OffsetDateTime>>);

impl Clock for FakeClock {
    fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap()
    }
}

// ---- Matara

struct It {
    floor: String,
    revision: String,
    desired_state: String,
    reason: Option<String>,
    /// `wanted.run`: the lowest run Matara wants.
    run: i64,
    state: Option<RunState>,
    /// `crashes` when the last hold was lifted: a hold comes 3 crashes after it.
    crash_base: i64,
}

#[derive(Default)]
struct M {
    floors: Vec<String>,
    items: BTreeMap<String, It>,
    images: BTreeMap<String, String>,
    reports: Vec<(String, Report)>,
    violations: Vec<String>,
    floor_reads: usize,
    runs_reads: usize,
    minted: BTreeMap<String, (String, i64)>,
    /// Floors whose runs list fails.
    runs_fail: BTreeSet<String>,
    /// Station names by item; `Build` when not set.
    stations: BTreeMap<String, String>,
    /// An item cancelled between the two reads of the next pass (`fire_race`).
    race: Option<String>,
    down: bool,
}

impl M {
    fn authorize(&mut self, token: &Secret) -> Result<(), Error> {
        if token.expose() == RUNTIME_TOKEN {
            return Ok(());
        }
        self.violations
            .push("request with the wrong runtime credential".into());
        Err(Error::Unauthorized)
    }
}

#[derive(Clone)]
struct FakeMatara(Arc<Mutex<M>>, FakeClock, Arc<Mutex<D>>);

impl FakeMatara {
    fn now(&self) -> String {
        self.1.now().format(&Rfc3339).unwrap()
    }
    fn list_runs(&self, t: &Secret, floor: &str) -> Result<Vec<Run>, Error> {
        let mut m = self.0.lock().unwrap();
        m.authorize(t)?;
        m.runs_reads += 1;
        if m.runs_fail.contains(floor) {
            return Err(Error::Other("500".into()));
        }
        Ok(m.items
            .iter()
            .filter(|(_, i)| i.floor == floor)
            .filter(|(_, i)| {
                !(i.desired_state == "stopped"
                    && i.state.as_ref().is_none_or(|a| a.value == "stopped"))
            })
            .map(|(id, i)| Run {
                work_item_id: id.clone(),
                image: m.images.get(&i.revision).cloned(),
                supplying_station_id: "station-1".into(),
                station_name: m
                    .stations
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "Build".into()),
                desired_state: DesiredState {
                    value: i.desired_state.clone(),
                    reason: i.reason.clone(),
                    run: i.run,
                },
                state: i.state.clone(),
            })
            .collect())
    }
}

impl Matara for FakeMatara {
    async fn floors(&self, t: &Secret) -> Result<Vec<Floor>, Error> {
        let mut m = self.0.lock().unwrap();
        m.authorize(t)?;
        m.floor_reads += 1;
        if m.down {
            return Err(Error::Other("connection refused".into()));
        }
        Ok(m.floors.iter().cloned().map(|id| Floor { id }).collect())
    }

    async fn runs(&self, t: &Secret, floor: &str) -> Result<Vec<Run>, Error> {
        let runs = self.list_runs(t, floor);
        fire_race(&self.0, &self.2);
        runs
    }
    async fn runner_token(&self, t: &Secret, item: &str, run: i64) -> Result<Secret, Error> {
        let mut m = self.0.lock().unwrap();
        m.authorize(t)?;
        if !m.items.contains_key(item) {
            return Err(Error::NotFound);
        }
        let secret = format!("runner-secret-{}", m.minted.len());
        m.minted.insert(secret.clone(), (item.into(), run));
        Ok(Secret::new(secret))
    }

    async fn report(&self, t: &Secret, item: &str, r: &Report) -> Result<(), Error> {
        let now = self.now();
        let mut m = self.0.lock().unwrap();
        m.authorize(t)?;
        let prior = m.items.get(item).ok_or(Error::NotFound)?.state.as_ref();
        if prior
            .zip(r.run)
            .is_some_and(|(actual, run)| run < actual.run)
        {
            return Err(Error::Other("stale run".into()));
        }
        m.reports.push((item.into(), r.clone()));
        let i = m.items.get_mut(item).unwrap();
        let old = i.state.clone();
        let mut a = old.clone().unwrap_or(RunState {
            value: String::new(),
            waiting_for: None,
            reason: None,
            since: now.clone(),
            crashes: 0,
            run: 0,
        });
        a.value = r.value.clone();
        a.waiting_for = r.waiting_for.clone();
        a.reason = r.reason.clone();
        a.crashes = r.crashes.unwrap_or(a.crashes);
        a.run = r.run.unwrap_or(a.run);
        let changed = old.as_ref().is_none_or(|o| {
            (
                o.value.as_str(),
                &o.waiting_for,
                &o.reason,
                o.crashes,
                o.run,
            ) != (
                a.value.as_str(),
                &a.waiting_for,
                &a.reason,
                a.crashes,
                a.run,
            )
        });
        if changed {
            a.since = now;
        }
        if a.value == "image_incompatible" {
            i.desired_state = "idle".into();
            i.reason = Some("held_image_incompatible".into());
        } else if a.crashes >= i.crash_base + 3 && i.desired_state != "stopped" {
            i.desired_state = "idle".into();
            i.reason = Some("held_crashes".into());
        }
        i.state = Some(a);
        Ok(())
    }
}

// ---- Docker

#[derive(Default)]
struct D {
    /// By name: the install it belongs to, its spec, its state.
    containers: BTreeMap<String, (String, Spec, State)>,
    volumes: BTreeMap<String, (String, String, Option<String>)>,
    /// Local images: name to id.
    images: BTreeMap<String, String>,
    /// What a registry would give on a pull.
    registry: BTreeMap<String, String>,
    pulled: BTreeMap<String, Result<(), String>>,
    starts: Vec<String>,
    pulls: Vec<String>,
    kept_logs: Vec<String>,
    down: bool,
    /// Every start fails with this.
    start_fails: Option<String>,
    removes: Vec<String>,
    payload: Option<Arc<payload::FakeCache>>,
    launch_bodies: BTreeMap<String, bollard::models::ContainerCreateBody>,
    roots: BTreeMap<String, payload::VolumeRoot>,
    architectures: BTreeMap<String, String>,
    images_with_payload_volumes: BTreeSet<String>,
    prepares: usize,
}

/// One install's view of the shared Docker: `.2` is its instance.
#[derive(Clone)]
struct FakeDocker(Arc<Mutex<D>>, Arc<Mutex<M>>, String, Arc<PayloadCache>);

impl FakeDocker {
    fn read(&self) -> Result<FromDocker, String> {
        let d = self.0.lock().unwrap();
        if d.down {
            return Err("cannot connect to the Docker daemon".into());
        }
        Ok(FromDocker {
            containers: d
                .containers
                .iter()
                .filter(|(_, (i, _, _))| *i == self.2)
                .map(|(name, (_, s, st))| Container {
                    name: name.clone(),
                    is_runner: true,
                    floor: s.floor.clone(),
                    item: Some(s.item.clone()),
                    state: st.clone(),
                })
                .collect(),
            volumes: d
                .volumes
                .iter()
                .filter(|(_, (i, _, _))| *i == self.2)
                .map(|(name, (_, floor, item))| Volume {
                    name: name.clone(),
                    floor: floor.clone(),
                    item: item.clone(),
                })
                .collect(),
            payload_caches: BTreeSet::new(),
            images: BTreeMap::new(),
        })
    }

    fn mine(&self, d: &D, name: &str) -> bool {
        d.containers.get(name).is_none_or(|(i, _, _)| *i == self.2)
            && d.volumes.get(name).is_none_or(|(i, _, _)| *i == self.2)
    }
}

impl Docker for FakeDocker {
    async fn seen(&self) -> Result<FromDocker, String> {
        let seen = self.read();
        fire_race(&self.1, &self.0);
        seen
    }
    async fn collect_payload_caches(&self, _: BTreeSet<String>, _: &str) {}
    async fn image(&self, name: &str) -> Result<Option<ImageInfo>, String> {
        let d = self.0.lock().unwrap();
        Ok(d.images.get(name).map(|id| ImageInfo {
            id: id.clone(),
            os: "linux".into(),
            shadows_payload: d.images_with_payload_volumes.contains(name),
            has_configured_shell: false,
            architecture: d
                .architectures
                .get(name)
                .cloned()
                .unwrap_or_else(|| "amd64".into()),
        }))
    }
    fn pull(&self, name: &str) {
        let mut d = self.0.lock().unwrap();
        d.pulls.push(name.into());
        let done = match d.registry.get(name).cloned() {
            Some(id) => {
                d.images.insert(name.into(), id);
                Ok(())
            }
            None => Err("pull access denied, repository does not exist".into()),
        };
        d.pulled.insert(name.into(), done);
    }
    fn pull_state(&self, name: &str) -> Pull {
        match self.0.lock().unwrap().pulled.remove(name) {
            Some(r) => Pull::Done(r),
            None => Pull::None,
        }
    }
    async fn logs(&self, name: &str) -> Result<String, String> {
        self.0.lock().unwrap().kept_logs.push(name.into());
        Ok(format!("the last lines of {name}"))
    }
    async fn prepare(&self, spec: &Spec) -> Result<PayloadVolume, LaunchError> {
        let fixture = {
            let mut d = self.0.lock().unwrap();
            d.prepares += 1;
            d.payload.clone()
        };
        let payload = match fixture {
            Some(fixture) => {
                self.3
                    .prepare(fixture.as_ref(), &self.2, &spec.donor_id)
                    .await?
            }
            None => PayloadVolume {
                name: format!("cache-{}", spec.donor_id),
                stamp: spec.donor_id.clone(),
            },
        };
        let mut d = self.0.lock().unwrap();
        for (v, _) in &spec.volumes {
            d.volumes
                .entry(v.clone())
                .or_insert_with(|| (self.2.clone(), spec.floor.clone(), Some(spec.item.clone())));
            d.roots.entry(v.clone()).or_default();
        }
        Ok(payload)
    }
    async fn start(
        &self,
        spec: &Spec,
        payload: &PayloadVolume,
        token: &Secret,
    ) -> Result<(), LaunchError> {
        let mut d = self.0.lock().unwrap();
        let mut m = self.1.lock().unwrap();
        if let Some(e) = &d.start_fails {
            return Err(e.clone().into());
        }
        if d.containers.contains_key(&spec.name) {
            return Err(LaunchError::Infrastructure("name in use".into()));
        }
        if d.images.get(&spec.image) != Some(&spec.image_id) {
            m.violations.push(format!(
                "{} started from an image id that is not local",
                spec.name
            ));
        }
        let id = &spec.item;
        let item = &m.items[id];
        let env = |key: &str| {
            spec.env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let run = item
            .state
            .as_ref()
            .filter(|actual| actual.value == "running" && actual.run > 0)
            .map(|actual| actual.run);
        if item.desired_state != "running" || item.reason.is_some() {
            m.violations
                .push(format!("{id} started while not wanted running"));
        }
        if !run.is_some_and(|run| env("MATARA_RUN") == Some(run.to_string().as_str())) {
            m.violations.push(format!(
                "{id} started without its running generation reported"
            ));
        }
        if m.minted
            .get(token.expose())
            .is_none_or(|(item, generation)| item != id || Some(*generation) != run)
            || spec
                .env
                .iter()
                .any(|(_, value)| value == RUNTIME_TOKEN || m.minted.contains_key(value))
        {
            m.violations
                .push(format!("{id} has incorrect runner credentials"));
        }
        assert!(spec.volumes.iter().all(|(v, _)| d.volumes.contains_key(v)));
        let archive = crate::docker::DockerClient::launch_archive(token)?;
        for entry in tar::Archive::new(archive.as_slice()).entries().unwrap() {
            let entry = entry.unwrap();
            let path = format!("/{}", entry.path().unwrap().display());
            if let Some((name, _)) = spec.volumes.iter().find(|(_, target)| *target == path) {
                let header = entry.header();
                assert!(header.entry_type().is_dir());
                let root = d.roots.get_mut(name).unwrap();
                root.uid = header.uid().unwrap();
                root.gid = header.gid().unwrap();
                root.mode = header.mode().unwrap();
            }
        }

        d.launch_bodies.insert(
            spec.item.clone(),
            crate::docker::runner_body(spec, payload, Default::default()),
        );
        d.containers.insert(
            spec.name.clone(),
            (self.2.clone(), spec.clone(), State::Running),
        );
        d.starts.push(spec.name.clone());
        Ok(())
    }
    async fn remove_container(&self, name: &str) -> Result<(), String> {
        let mut d = self.0.lock().unwrap();
        if !self.mine(&d, name) {
            self.1
                .lock()
                .unwrap()
                .violations
                .push(format!("removed {name} of another install"));
        }
        if d.containers.remove(name).is_some() {
            d.removes.push(name.into());
        }
        Ok(())
    }
    async fn remove_volume(&self, name: &str) -> Result<(), String> {
        let mut d = self.0.lock().unwrap();
        if !self.mine(&d, name) {
            self.1
                .lock()
                .unwrap()
                .violations
                .push(format!("removed {name} of another install"));
        }
        if d.containers
            .values()
            .any(|(_, s, _)| s.volumes.iter().any(|(v, _)| v == name))
        {
            return Err("volume is in use".into());
        }
        d.volumes.remove(name);
        d.roots.remove(name);
        Ok(())
    }
}

/// A cancel that lands between matara-docker's two reads, and the runner exiting 0 at once on it.
fn fire_race(m: &Arc<Mutex<M>>, d: &Arc<Mutex<D>>) {
    let Some(id) = m.lock().unwrap().race.take() else {
        return;
    };
    m.lock().unwrap().items.get_mut(&id).unwrap().desired_state = "stopped".into();
    if let Some((_, _, st)) = d
        .lock()
        .unwrap()
        .containers
        .get_mut(&format!("md-run-build-{id}"))
    {
        *st = State::Exited {
            code: 0,
            oom: false,
        };
    }
}

// ---- The world

fn config(instance: &str) -> Config {
    Config {
        matara_url: "https://matara.example.com".into(),
        runtime_token: Secret::new(RUNTIME_TOKEN),
        instance: instance.into(),
        compose_project: None,
        network: "matara".into(),
        runner_image: "matarunner".into(),
        poll: std::time::Duration::from_secs(5),
        model_proxy: None,
    }
}

type Sup = Supervisor<FakeMatara, FakeDocker, FakeClock>;

struct World {
    m: Arc<Mutex<M>>,
    d: Arc<Mutex<D>>,
    clock: FakeClock,
    sup: Sup,
}

impl World {
    fn new() -> World {
        let clock = FakeClock(Arc::new(Mutex::new(
            OffsetDateTime::parse("2026-11-28T10:00:00Z", &Rfc3339).unwrap(),
        )));
        let m = Arc::new(Mutex::new(M::default()));
        let d = Arc::new(Mutex::new(D::default()));
        {
            let mut m = m.lock().unwrap();
            m.floors.push("f1".into());
            let mut d = d.lock().unwrap();
            d.images
                .insert("matarunner".into(), "sha256:runner1".into());
        }
        let sup = World::supervisor(&m, &d, &clock);
        World { m, d, clock, sup }
    }

    fn supervisor(m: &Arc<Mutex<M>>, d: &Arc<Mutex<D>>, clock: &FakeClock) -> Sup {
        Supervisor::new(
            config("md"),
            FakeMatara(m.clone(), clock.clone(), d.clone()),
            FakeDocker(d.clone(), m.clone(), "md".into(), Arc::default()),
            clock.clone(),
        )
    }

    /// matara-docker stops and starts again: everything in memory is lost; Docker and Matara stay.
    fn restart(&mut self) {
        self.sup = World::supervisor(&self.m, &self.d, &self.clock);
    }

    async fn pass(&mut self) {
        self.sup.pass().await;
        let v = self.m.lock().unwrap().violations.clone();
        assert!(v.is_empty(), "violations: {v:?}");
    }

    async fn passes(&mut self, n: usize) {
        for _ in 0..n {
            self.pass().await;
        }
    }

    fn jump(&self, secs: i64) {
        *self.clock.0.lock().unwrap() += time::Duration::seconds(secs);
    }

    /// Pass every 5 s for `secs`.
    async fn run_for(&mut self, secs: i64) {
        for _ in 0..secs / 5 {
            self.jump(5);
            self.pass().await;
        }
    }

    fn add(&self, id: &str, wanted: &str) {
        self.add_to(id, wanted, "f1", "r1");
    }

    fn add_to(&self, id: &str, wanted: &str, floor: &str, revision: &str) {
        let mut m = self.m.lock().unwrap();
        if !m.floors.iter().any(|f| f == floor) {
            m.floors.push(floor.into());
        }
        m.items.insert(
            id.into(),
            It {
                floor: floor.into(),
                revision: revision.into(),
                desired_state: wanted.into(),
                reason: None,
                run: 0,
                state: None,
                crash_base: 0,
            },
        );
    }

    fn want(&self, id: &str, wanted: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.desired_state = wanted.into();
        i.reason = None;
    }

    /// The customer asks for a retry: the hold is lifted and Matara asks for a new run.
    fn retry(&self, id: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.desired_state = "running".into();
        i.reason = None;
        i.run = i.state.as_ref().map_or(0, |a| a.run) + 1;
        i.crash_base = i.state.as_ref().map_or(0, |a| a.crashes);
    }

    fn hold(&self, id: &str, reason: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.desired_state = "idle".into();
        i.reason = Some(reason.into());
    }

    /// The runner's process ends: the container exits.
    fn exit(&self, id: &str, code: i64) {
        let mut d = self.d.lock().unwrap();
        let (_, _, st) = d
            .containers
            .get_mut(&format!("md-run-build-{id}"))
            .expect("a runner container");
        *st = State::Exited { code, oom: false };
    }

    fn pause(&self, id: &str) {
        let mut d = self.d.lock().unwrap();
        d.containers
            .get_mut(&format!("md-run-build-{id}"))
            .expect("a runner container")
            .2 = State::Paused;
    }

    /// Matara found the runner silent and asks for a new run: `wanted.run` one past the run it has.
    fn ask_new_run(&self, id: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.run = i.state.as_ref().map_or(0, |a| a.run) + 1;
    }

    fn removes(&self, name: &str) -> usize {
        self.d
            .lock()
            .unwrap()
            .removes
            .iter()
            .filter(|s| *s == name)
            .count()
    }

    fn no_crash_reported(&self, id: &str) -> bool {
        self.reports(id).iter().all(|r| r.value != "crashed")
    }

    fn removed(&self, id: &str) -> bool {
        self.runner(id).is_none()
    }

    fn runner(&self, id: &str) -> Option<State> {
        let d = self.d.lock().unwrap();
        d.containers
            .get(&format!("md-run-build-{id}"))
            .map(|(_, _, s)| s.clone())
    }

    fn runner_spec(&self, id: &str) -> Spec {
        self.d.lock().unwrap().containers[&format!("md-run-build-{id}")]
            .1
            .clone()
    }

    fn running(&self, id: &str) -> bool {
        self.runner(id) == Some(State::Running)
    }

    fn volumes(&self, id: &str) -> usize {
        let d = self.d.lock().unwrap();
        d.volumes
            .values()
            .filter(|(_, _, i)| i.as_deref() == Some(id))
            .count()
    }

    fn starts(&self, name: &str) -> usize {
        self.d
            .lock()
            .unwrap()
            .starts
            .iter()
            .filter(|s| *s == name)
            .count()
    }

    fn state(&self, id: &str) -> Option<RunState> {
        self.m.lock().unwrap().items[id].state.clone()
    }

    fn value(&self, id: &str) -> String {
        self.state(id).map_or_else(|| "none".into(), |a| a.value)
    }

    fn crashes(&self, id: &str) -> i64 {
        self.state(id).map_or(0, |a| a.crashes)
    }

    fn reports(&self, id: &str) -> Vec<Report> {
        let m = self.m.lock().unwrap();
        m.reports
            .iter()
            .filter(|(i, _)| i == id)
            .map(|(_, r)| r.clone())
            .collect()
    }

    fn listed(&self) -> BTreeSet<String> {
        let m = self.m.lock().unwrap();
        m.items
            .iter()
            .filter(|(_, i)| {
                !(i.desired_state == "stopped"
                    && i.state.as_ref().is_none_or(|a| a.value == "stopped"))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}

// ---- Runners

#[tokio::test]
async fn restarts_adopt_what_runs_and_mint_nothing_new() {
    let mut w = World::new();
    w.add("a", "running");
    w.passes(2).await;
    assert!(w.running("a"));
    for _ in 0..3 {
        w.restart();
        w.passes(2).await;
    }
    assert_eq!(
        w.starts("md-run-build-a"),
        1,
        "the runner is adopted, not started again"
    );
    let m = w.m.lock().unwrap();
    assert_eq!(m.minted.len(), 1, "no token minted on a restart");
    assert_eq!(m.reports.len(), 1, "only the start was news");
}

/// Start, idle, stopped: the runner is started on its own volumes, left running while idle, removed with its
/// volumes once Matara wants it stopped, and the item leaves the runs list.
#[tokio::test]
async fn a_normal_run() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.volumes("a"), 2);
    let a = w.state("a").unwrap();
    assert_eq!((a.value.as_str(), a.run), ("running", 1));
    let spec = w.runner_spec("a");
    assert_eq!(spec.image_id, "sha256:runner1");
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == "MATARA_URL" && v == "https://matara.example.com")
    );
    let mounts: Vec<&str> = spec.volumes.iter().map(|(_, p)| p.as_str()).collect();
    assert_eq!(mounts, ["/work", "/home/matarunner"]);

    w.want("a", "idle");
    w.run_for(10 * MIN).await;
    assert!(w.running("a"), "an idle runner is left running");
    assert_eq!(w.reports("a").len(), 1);

    w.want("a", "running");
    w.passes(2).await;
    w.want("a", "stopped");
    w.pass().await;
    assert_eq!(w.runner("a"), None);
    assert_eq!(w.volumes("a"), 0);
    assert_eq!(w.value("a"), "stopped");
    assert!(!w.listed().contains("a"));
    assert_eq!(w.starts("md-run-build-a"), 1);
}

#[tokio::test]
/// Matara leaves such an item out of the runs list: nothing ran for it, nothing is left to remove.
async fn an_item_stopped_before_it_ran_makes_nothing_and_reports_nothing() {
    let mut w = World::new();
    w.add("a", "stopped");
    w.passes(3).await;
    assert_eq!(w.starts("md-run-build-a"), 0);
    assert!(w.reports("a").is_empty());
}

#[tokio::test]
async fn a_cancel_while_running_removes_the_runner_and_its_volumes() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.want("a", "stopped");
    w.pass().await;
    assert_eq!((w.runner("a"), w.volumes("a")), (None, 0));
    assert_eq!(w.value("a"), "stopped");
}

#[tokio::test]
async fn a_runner_that_exits_by_itself_once_stopped_is_cleaned_up_not_counted() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.want("a", "stopped");
    w.exit("a", 0);
    w.pass().await;
    assert_eq!(
        (w.runner("a"), w.volumes("a"), w.crashes("a")),
        (None, 0, 0)
    );
    assert_eq!(w.value("a"), "stopped");
}

// ---- Crashes and holds

/// A crash loop backs off the same way when matara-docker restarts in the middle of it.
#[tokio::test]
async fn a_crash_loop_backs_off_the_same_across_restarts() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.exit("a", 1);
    w.pass().await;
    assert_eq!(
        (w.runner("a"), w.value("a"), w.crashes("a")),
        (None, "crashed".into(), 1)
    );
    assert_eq!(w.volumes("a"), 2, "the volumes stay for the next start");
    assert_eq!(
        w.state("a").unwrap().reason.as_deref(),
        Some("the runner container exited with code 1")
    );
    w.restart();
    w.jump(5);
    w.pass().await;
    assert_eq!(w.runner("a"), None, "no start within 10 s");
    w.jump(5);
    w.pass().await;
    assert!(w.running("a"), "started after 10 s");
    assert_eq!(w.state("a").unwrap().run, 2);

    w.exit("a", 137);
    w.pass().await;
    assert_eq!(w.crashes("a"), 2);
    for _ in 0..3 {
        w.restart();
        w.jump(5);
        w.pass().await;
        assert_eq!(w.runner("a"), None, "20 s of backoff");
    }
    w.jump(5);
    w.pass().await;
    assert!(w.running("a"), "started after 20 s");
    assert_eq!(w.starts("md-run-build-a"), 3);
    // Ten minutes reported running.
    w.run_for(10 * MIN + 5).await;
    assert_eq!(w.crashes("a"), 0, "ten quiet minutes start a new row");
}

/// One crash counts once when matara-docker restarts between reporting it and removing the container.
#[tokio::test]
async fn one_crash_counts_once_when_restarted_between_report_and_remove() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.exit("a", 1);
    // The report reached Matara, then matara-docker stopped before removing the container.
    let report = Report::crashed("the runner container exited with code 1".into(), 1);
    {
        let sup = &w.sup;
        sup.matara
            .report(&sup.config.runtime_token, "a", &report)
            .await
            .unwrap();
    }
    w.restart();
    w.pass().await;
    assert_eq!((w.runner("a"), w.crashes("a")), (None, 1));
}

/// Matara holds an item after 3 crashes in a row; it is not started again, whatever the time, until a retry.
#[tokio::test]
async fn three_crashes_hold_the_item_until_a_retry() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    for _ in 0..3 {
        while !w.running("a") {
            w.jump(5);
            w.pass().await;
        }
        w.exit("a", 1);
        w.pass().await;
    }
    assert_eq!(w.crashes("a"), 3);
    assert_eq!(
        w.m.lock().unwrap().items["a"].reason.as_deref(),
        Some("held_crashes")
    );
    w.run_for(60 * MIN).await;
    assert_eq!(w.runner("a"), None);
    assert_eq!(w.starts("md-run-build-a"), 3);
    assert_eq!(w.volumes("a"), 2, "a held item keeps its volumes");
    w.retry("a");
    w.pass().await;
    assert!(w.running("a"), "started on the retry");
    assert_eq!(w.state("a").unwrap().run, 4);
}

/// The runner gave up: Matara holds the item. Its runner is left running; once it exits it is removed, not
/// counted (it is done, not crashed), and nothing starts the item again until a retry.
#[tokio::test]
async fn a_held_item_whose_runner_exits_stays_down_until_a_retry() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.hold("a", "held_gave_up");
    w.run_for(MIN).await;
    assert!(
        w.running("a"),
        "a held runner is left as it is while it runs"
    );
    w.exit("a", 0);
    w.pass().await;
    assert_eq!((w.runner("a"), w.crashes("a")), (None, 0));
    w.run_for(30 * MIN).await;
    assert_eq!(w.starts("md-run-build-a"), 1);
    w.retry("a");
    w.pass().await;
    assert!(w.running("a"));
}

/// A runner that exits after Matara held its item (it gave up) is done, not crashed.
#[tokio::test]
async fn a_runner_that_exits_while_its_item_is_held_is_not_a_crash() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.run_for(MIN).await;
    w.hold("a", "held_gave_up");
    w.exit("a", 1);
    w.run_for(MIN).await;
    assert!(w.removed("a"));
    assert_eq!(w.crashes("a"), 0);
    assert!(w.no_crash_reported("a"));
    assert_eq!(w.volumes("a"), 2, "the work stays for a retry");
}

#[tokio::test]
async fn a_retry_before_the_exit_is_seen_is_not_a_crash() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.hold("a", "held_gave_up");
    w.exit("a", 1);
    w.retry("a");
    w.pass().await;
    assert!(w.removed("a"));
    assert_eq!(w.reports("a").len(), 1, "nothing reported for the removal");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.starts("md-run-build-a"), 2);
    let a = w.state("a").unwrap();
    assert_eq!((a.run, a.crashes), (2, 0));
    assert!(w.no_crash_reported("a"));
}

// ---- Strays and outages

#[tokio::test]
async fn containers_and_volumes_matara_no_longer_lists_are_removed() {
    let mut w = World::new();
    w.add("a", "running");
    w.add("b", "running");
    w.pass().await;
    w.m.lock().unwrap().items.remove("a");
    w.pass().await;
    assert_eq!((w.runner("a"), w.volumes("a")), (None, 0));
    assert!(w.running("b"));
    w.m.lock().unwrap().floors.clear();
    w.pass().await;
    let d = w.d.lock().unwrap();
    assert!(
        d.containers.is_empty() && d.volumes.is_empty(),
        "a Floor gone takes its containers along"
    );
}

#[tokio::test]
async fn nothing_is_touched_while_matara_cannot_be_read() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.m.lock().unwrap().down = true;
    w.exit("a", 1);
    w.passes(5).await;
    assert!(matches!(w.runner("a"), Some(State::Exited { .. })));
    w.m.lock().unwrap().down = false;
    w.pass().await;
    assert_eq!(w.crashes("a"), 1);
}

// ---- Images

#[tokio::test]
async fn the_revision_names_the_runner_image() {
    let mut w = World::new();
    w.m.lock()
        .unwrap()
        .images
        .insert("r1".into(), "my-runner:dev".into());
    w.d.lock()
        .unwrap()
        .images
        .insert("my-runner:dev".into(), "sha256:mine".into());
    w.add("a", "running");
    w.pass().await;
    let s = w.runner_spec("a");
    assert_eq!(
        (s.image.as_str(), s.image_id.as_str()),
        ("my-runner:dev", "sha256:mine")
    );
}

/// An image built with plain `docker build -t` is used as it is: never pulled.
#[tokio::test]
async fn a_local_image_is_used_and_never_pulled() {
    let mut w = World::new();
    w.add("a", "running");
    w.passes(3).await;
    assert!(w.running("a"));
    assert!(w.d.lock().unwrap().pulls.is_empty());
}

/// Wait while pulling. Each failed pull is reported as a start failure, and a local image allows recovery.
#[tokio::test]
async fn a_missing_image_waits_and_a_failed_pull_is_a_start_failure() {
    let mut w = World::new();
    w.m.lock()
        .unwrap()
        .images
        .insert("r1".into(), "my-runner:dev".into());
    w.add("a", "running");
    w.pass().await;
    let a = w.state("a").unwrap();
    assert_eq!(
        (
            a.value.as_str(),
            a.waiting_for.as_deref(),
            a.reason.as_deref()
        ),
        (
            "waiting",
            Some("image"),
            Some("image my-runner:dev is being pulled")
        )
    );
    w.jump(5);
    w.pass().await;
    let a = w.state("a").unwrap();
    assert_eq!(
        (a.value.as_str(), a.waiting_for, a.crashes),
        ("crashed", None, 1)
    );
    assert_eq!(
        a.reason.as_deref(),
        Some(
            "the runner container could not be started: could not pull image my-runner:dev: pull access denied, repository does not exist"
        )
    );
    assert_eq!(w.runner("a"), None);
    assert!(w.m.lock().unwrap().minted.is_empty());
    w.run_for(50).await;
    assert_eq!(
        w.d.lock().unwrap().pulls.len(),
        1,
        "not pulled again within a minute"
    );
    assert_eq!(
        w.reports("a").len(),
        2,
        "waiting and then one start failure for the same pull"
    );
    w.run_for(10).await;
    assert_eq!(w.d.lock().unwrap().pulls.len(), 2);
    assert_eq!(w.state("a").unwrap().value, "waiting");
    w.run_for(5).await;
    assert_eq!(w.crashes("a"), 2);
    w.d.lock()
        .unwrap()
        .images
        .insert("my-runner:dev".into(), "sha256:built".into());
    w.pass().await;
    assert!(!w.running("a"), "the second failure still backs off");
    w.run_for(20).await;
    assert!(w.running("a"));
    assert_eq!(w.runner_spec("a").image_id, "sha256:built");
}

#[tokio::test]
async fn a_missing_image_that_a_pull_brings_is_used() {
    let mut w = World::new();
    {
        let mut d = w.d.lock().unwrap();
        d.images.remove("matarunner");
        d.registry
            .insert("matarunner".into(), "sha256:pulled".into());
    }
    w.add("a", "running");
    w.pass().await;
    assert_eq!(w.state("a").unwrap().waiting_for.as_deref(), Some("image"));
    w.pass().await;
    assert!(w.running("a"), "started once the pull brought it");
    assert_eq!(w.runner_spec("a").image_id, "sha256:pulled");
}

/// A rebuilt runner image takes effect on the next start.
#[tokio::test]
async fn a_rebuilt_image_is_used_on_the_next_runner_start() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    {
        let mut d = w.d.lock().unwrap();
        d.images
            .insert("matarunner".into(), "sha256:runner2".into());
    }
    w.pass().await;
    assert_eq!(w.runner_spec("a").image_id, "sha256:runner1");
    w.exit("a", 1);
    w.pass().await;
    w.run_for(10).await;
    assert_eq!(w.runner_spec("a").image_id, "sha256:runner2");
}

// ---- Failure handling

/// A start that fails is reported `crashed` with the error, so it backs off and Matara never shows `running` with
/// nothing running; `run` does not climb every pass.
#[tokio::test]
async fn a_failed_start_is_a_crash_that_backs_off() {
    let mut w = World::new();
    w.d.lock().unwrap().start_fails = Some("no space left on device".into());
    w.pass().await;
    w.add("a", "running");
    w.pass().await;
    let a = w.state("a").unwrap();
    assert_eq!((a.value.as_str(), a.crashes, a.run), ("crashed", 1, 1));
    assert!(a.reason.unwrap().contains("no space left on device"));
    w.run_for(5).await;
    assert_eq!(
        w.state("a").unwrap().run,
        1,
        "no new try within the backoff"
    );
    w.run_for(5).await;
    let a = w.state("a").unwrap();
    assert_eq!((a.value.as_str(), a.crashes, a.run), ("crashed", 2, 2));
    w.d.lock().unwrap().start_fails = None;
    w.run_for(20).await;
    assert!(w.running("a"));
}

#[tokio::test]
async fn only_matara_reads_are_done_while_docker_cannot_be_read() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.want("a", "stopped");
    w.d.lock().unwrap().down = true;
    w.add("b", "running");
    w.passes(3).await;
    {
        let m = w.m.lock().unwrap();
        assert_eq!((m.floor_reads, m.runs_reads), (4, 4));
        assert_eq!((m.reports.len(), m.minted.len()), (1, 1));
    }
    assert!(w.running("a"));
    assert!(w.removed("b"));
    assert!(w.d.lock().unwrap().pulls.is_empty());
    assert_eq!(
        w.value("a"),
        "running",
        "not reported stopped while its runner may still run"
    );
    w.d.lock().unwrap().down = false;
    w.pass().await;
    assert_eq!((w.runner("a"), w.value("a")), (None, "stopped".into()));
}

#[tokio::test]
async fn a_floor_whose_runs_list_fails_keeps_its_runners_and_the_others_go_on() {
    let mut w = World::new();
    w.add("a", "running");
    w.add_to("b", "running", "f2", "r2");
    w.pass().await;
    w.m.lock().unwrap().runs_fail.insert("f1".into());
    w.exit("a", 1);
    w.add_to("c", "running", "f2", "r2");
    w.passes(3).await;
    assert!(
        matches!(w.runner("a"), Some(State::Exited { .. })),
        "left as it is"
    );
    assert_eq!((w.crashes("a"), w.volumes("a")), (0, 2));
    assert!(w.running("b") && w.running("c"));
}

#[tokio::test]
async fn a_crashed_runner_s_logs_are_kept_before_it_is_removed() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.exit("a", 1);
    w.pass().await;
    assert_eq!(w.d.lock().unwrap().kept_logs, ["md-run-build-a"]);
}

/// The cancel lands after matara-docker read Docker and before it read Matara; the runner exits 0 on it. Docker is
/// read first, so the exit is seen with the cancel on the next pass: cleaned up, not a crash.
#[tokio::test]
async fn a_runner_that_exits_right_after_a_cancel_is_not_a_crash() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.m.lock().unwrap().race = Some("a".into());
    w.passes(2).await;
    assert_eq!(
        (w.runner("a"), w.volumes("a"), w.crashes("a")),
        (None, 0, 0)
    );
    assert_eq!(w.value("a"), "stopped");
}

/// Another install on the same Docker, for another Matara: neither touches what the other made.
#[tokio::test]
async fn another_install_s_containers_and_volumes_are_left_alone() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    let other_m = Arc::new(Mutex::new(M::default()));
    {
        let mut m = other_m.lock().unwrap();
        m.floors.push("f9".into());
        m.items.insert(
            "z".into(),
            It {
                floor: "f9".into(),
                revision: "r9".into(),
                desired_state: "running".into(),
                reason: None,
                run: 0,
                state: None,
                crash_base: 0,
            },
        );
    }
    let mut other = Supervisor::new(
        config("other"),
        FakeMatara(other_m.clone(), w.clock.clone(), w.d.clone()),
        FakeDocker(w.d.clone(), other_m.clone(), "other".into(), Arc::default()),
        w.clock.clone(),
    );
    for _ in 0..3 {
        other.pass().await;
        w.pass().await;
    }
    assert!(other_m.lock().unwrap().violations.is_empty());
    let d = w.d.lock().unwrap();
    let names: Vec<&str> = d.containers.keys().map(String::as_str).collect();
    assert_eq!(names, ["md-run-build-a", "other-run-build-z"]);
    assert_eq!(d.volumes.len(), 4);
}

// ---- Names

/// Adopt a runner under its old name and reuse its volumes until the item stops.
#[tokio::test]
async fn older_runners_are_adopted_and_their_work_is_kept() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    {
        // Rename everything to the old scheme, as the previous version made it.
        let mut d = w.d.lock().unwrap();
        let mut rename = |from: &str, to: &str| {
            let (i, mut spec, st) = d.containers.remove(from).unwrap();
            spec.name = to.into();
            for (v, _) in &mut spec.volumes {
                *v = v.replace(from, to);
            }
            d.containers.insert(to.into(), (i, spec, st));
        };
        rename("md-run-build-a", "md-wi-a");
        for part in ["work", "home"] {
            let v = d.volumes.remove(&format!("md-run-build-a-{part}")).unwrap();
            d.volumes.insert(format!("md-wi-a-{part}"), v);
        }
    }
    w.restart();
    w.pass().await;
    assert!(
        w.d.lock().unwrap().containers.contains_key("md-wi-a"),
        "the runner is adopted"
    );
    // The old runner crashes; the new one goes on with the same volumes.
    w.d.lock().unwrap().containers.get_mut("md-wi-a").unwrap().2 = State::Exited {
        code: 1,
        oom: false,
    };
    w.pass().await;
    w.run_for(10).await;
    assert!(w.running("a"));
    let mounts: Vec<String> = w
        .runner_spec("a")
        .volumes
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    assert_eq!(mounts, ["md-wi-a-work", "md-wi-a-home"]);
    assert_eq!(w.volumes("a"), 2);
    w.want("a", "stopped");
    w.pass().await;
    let d = w.d.lock().unwrap();
    assert!(d.volumes.is_empty());
    assert!(d.containers.is_empty());
}

/// The station of an item is renamed while its runner runs: the runner is adopted under its old name, and the next
/// start, under the new name, goes on with the old volumes.
#[tokio::test]
async fn a_station_renamed_mid_run_keeps_its_runner_and_its_work() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.m.lock()
        .unwrap()
        .stations
        .insert("a".into(), "Package".into());
    w.run_for(MIN).await;
    assert!(w.running("a"), "adopted under its old name");
    assert_eq!(w.starts("md-run-build-a"), 1);
    w.exit("a", 1);
    w.pass().await;
    w.run_for(15).await;
    let d = w.d.lock().unwrap();
    let (_, spec, st) = &d.containers["md-run-package-a"];
    assert_eq!(*st, State::Running);
    let mounts: Vec<&str> = spec.volumes.iter().map(|(v, _)| v.as_str()).collect();
    assert_eq!(mounts, ["md-run-build-a-work", "md-run-build-a-home"]);
    assert_eq!(d.volumes.len(), 2);
}

/// A volume is matched only by its item's label: a neighbour's `-work` volume, under any name, is never mounted.
#[tokio::test]
async fn a_neighbouring_item_s_work_volume_is_never_matched() {
    let mut w = World::new();
    w.add("a", "running");
    w.add("b", "running");
    w.pass().await;
    {
        // b's volumes under the old scheme, and a's gone (as after a cleanup by hand).
        let mut d = w.d.lock().unwrap();
        for part in ["work", "home"] {
            let v = d.volumes.remove(&format!("md-run-build-b-{part}")).unwrap();
            d.volumes.insert(format!("md-wi-b-{part}"), v);
            d.volumes.remove(&format!("md-run-build-a-{part}"));
        }
    }
    w.exit("a", 1);
    w.pass().await;
    w.run_for(15).await;
    let mounts: Vec<String> = w
        .runner_spec("a")
        .volumes
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    assert_eq!(mounts, ["md-run-build-a-work", "md-run-build-a-home"]);
    let d = w.d.lock().unwrap();
    assert_eq!(d.volumes["md-wi-b-work"].2.as_deref(), Some("b"));
}

// ---- New runs Matara asks for

/// Matara found the runner silent and raised `wanted.run`: the logs are kept, the container is replaced at once,
/// on the same volumes, and `running` is reported with the run Matara asked for. No crash is counted. Asked once,
/// it is done once.
#[tokio::test]
async fn a_new_run_matara_asks_for_replaces_the_runner_on_its_volumes() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.run_for(MIN).await;
    let volumes = w.runner_spec("a").volumes;
    w.ask_new_run("a");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.starts("md-run-build-a"), 2);
    assert_eq!(w.removes("md-run-build-a"), 1);
    assert_eq!(w.d.lock().unwrap().kept_logs, ["md-run-build-a"]);
    assert_eq!(w.runner_spec("a").volumes, volumes, "the work stays");
    assert_eq!(w.volumes("a"), 2);
    let a = w.state("a").unwrap();
    assert_eq!((a.value.as_str(), a.run, a.crashes), ("running", 2, 0));
    assert_eq!(
        w.reports("a").last().unwrap().run,
        Some(2),
        "the run Matara asked for"
    );
    assert!(w.no_crash_reported("a"));
    w.run_for(30 * MIN).await;
    assert_eq!(w.starts("md-run-build-a"), 2, "asked once, done once");
    assert_eq!(w.reports("a").len(), 2);
    assert_eq!(w.m.lock().unwrap().minted.len(), 2);
}

/// Matara asked for a new run and holds the item (`held_not_responding`, after 3 in a row): the runner is removed
/// and not started; the next pass reports `stopped`. The volumes stay for a retry, which starts the run asked for.
#[tokio::test]
async fn a_new_run_asked_for_while_held_removes_the_runner_and_starts_nothing() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.ask_new_run("a");
    w.hold("a", "held_not_responding");
    w.pass().await;
    assert!(w.removed("a"));
    assert_eq!(w.starts("md-run-build-a"), 1);
    assert_eq!(w.reports("a").len(), 1, "nothing reported for the removal");
    w.pass().await;
    assert_eq!(w.value("a"), "stopped");
    w.run_for(30 * MIN).await;
    assert_eq!(w.starts("md-run-build-a"), 1, "held: not started again");
    assert_eq!((w.volumes("a"), w.crashes("a")), (2, 0));
    assert!(w.no_crash_reported("a"));
    w.retry("a");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.state("a").unwrap().run, 2);
}

/// matara-docker does not judge a runner on its own: a container that is up is left alone however long it runs,
/// busy or idle, while Matara asks for no new run (`wanted.run` at or below the run it has).
#[tokio::test]
async fn a_runner_that_is_up_is_left_alone_while_matara_asks_for_nothing() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.run_for(3 * 60 * MIN).await;
    w.want("a", "idle");
    w.run_for(60 * MIN).await;
    w.want("a", "running");
    // Matara asked for run 1 and has it: nothing more to do.
    w.m.lock().unwrap().items.get_mut("a").unwrap().run = 1;
    w.run_for(60 * MIN).await;
    w.restart();
    w.run_for(10 * MIN).await;
    assert!(w.running("a"));
    assert_eq!(w.starts("md-run-build-a"), 1);
    assert_eq!(w.removes("md-run-build-a"), 0);
    assert_eq!(w.reports("a").len(), 1, "only the start was news");
}

/// A paused runner is left paused: matara-docker never unpauses or judges it. Matara finds it silent and asks for a
/// new run, and then it is replaced like any.
#[tokio::test]
async fn a_paused_runner_is_left_alone_until_matara_asks_for_a_new_run() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.pause("a");
    w.run_for(30 * MIN).await;
    assert_eq!(w.runner("a"), Some(State::Paused));
    assert_eq!(w.reports("a").len(), 1);
    w.ask_new_run("a");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.starts("md-run-build-a"), 2);
    assert_eq!(w.state("a").unwrap().run, 2);
    assert!(w.no_crash_reported("a"));
}

/// matara-docker restarts in the middle of honouring a new run, after the old container is removed and before the
/// new one starts: the next pass starts it once, with the run Matara asked for, and restarts after that start
/// nothing more, since the run it has now reached what Matara wants.
#[tokio::test]
async fn a_new_run_is_honoured_once_across_restarts() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.ask_new_run("a");
    // The old container was removed, then matara-docker stopped.
    w.d.lock().unwrap().containers.remove("md-run-build-a");
    w.restart();
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.state("a").unwrap().run, 2);
    for _ in 0..3 {
        w.restart();
        w.run_for(MIN).await;
    }
    assert_eq!(w.starts("md-run-build-a"), 2);
    assert_eq!(w.state("a").unwrap().run, 2);
    // Asked again later: honoured again, once, across a restart right after.
    w.ask_new_run("a");
    w.pass().await;
    w.restart();
    w.run_for(MIN).await;
    assert_eq!(w.starts("md-run-build-a"), 3);
    assert_eq!(w.state("a").unwrap().run, 3);
    assert!(w.no_crash_reported("a"));
}
