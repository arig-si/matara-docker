//! Scenarios: the whole pass against a fake Matara, a fake Docker and a fake clock.
//!
//! The fake Matara keeps Matara's rules that matter here: who may call what (admin for setup, the `runs` token
//! for runs and reports, granted per Floor), `run` and `crashes` as reported, the hold after 3 crashes, and the
//! runs list leaving out items stopped and reported stopped. The fakes record violations (a call with the wrong
//! identity, a start of an item not wanted running, a Matara credential handed to a runner); every pass checks
//! there are none.
//!
//! Matara's judging of a silent runner is not faked: a scenario raises `wanted.run` (and holds the item) as Matara
//! would, and checks what matara-docker does about it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::config::Config;
use crate::decide::FromDocker;
use crate::model::{
    Actual, Container, Floor, Report, Role, Run, Secret, Spec, State, Volume, Wanted,
};
use crate::ports::{Account, Clock, Docker, Error, Matara, Minted, Pull, Store, TokenInfo};
use crate::supervisor::Supervisor;

const ADMIN: &str = "admin-secret";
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

struct Tok {
    id: String,
    account: String,
    secret: String,
    scopes: Vec<String>,
    revoked: bool,
}

struct It {
    floor: String,
    revision: String,
    wanted: String,
    reason: Option<String>,
    /// `wanted.run`: the lowest run Matara wants.
    run: i64,
    actual: Option<Actual>,
    /// `crashes` when the last hold was lifted: a hold comes 3 crashes after it.
    crash_base: i64,
}

#[derive(Default)]
struct M {
    floors: Vec<String>,
    /// Floor names; `Floor <id>` when not set.
    floor_names: BTreeMap<String, String>,
    accounts: Vec<(String, String)>,
    grants: BTreeMap<(String, String), String>,
    tokens: Vec<Tok>,
    items: BTreeMap<String, It>,
    runtime: BTreeMap<String, Value>,
    reports: Vec<(String, Report)>,
    violations: Vec<String>,
    /// Floors listed with the admin token: only before the first grant.
    admin_floor_lists: usize,
    /// Revisions that cannot be read.
    unreadable: BTreeSet<String>,
    /// Floors whose runs list fails.
    runs_fail: BTreeSet<String>,
    /// Station names by item; `Build` when not set.
    stations: BTreeMap<String, String>,
    /// An item cancelled between the two reads of the next pass (`fire_race`).
    race: Option<String>,
    down: bool,
    next: u32,
}

impl M {
    fn id(&mut self, p: &str) -> String {
        self.next += 1;
        format!("{p}{}", self.next)
    }
    fn tok(&self, t: &Secret) -> Option<&Tok> {
        self.tokens
            .iter()
            .find(|k| k.secret == t.expose() && !k.revoked)
    }
    fn admin(&mut self, t: &Secret, what: &str) -> Result<(), Error> {
        if t.expose() == ADMIN {
            return Ok(());
        }
        self.violations
            .push(format!("{what} without the admin token"));
        Err(Error::Other("403".into()))
    }
    /// The `runs` token of an account granted `floor` to run it.
    fn runs(&mut self, t: &Secret, floor: &str, what: &str) -> Result<(), Error> {
        let Some(k) = self.tok(t) else {
            return Err(Error::Unauthorized);
        };
        let ok = k.scopes.iter().any(|s| s == "runs:report")
            && self
                .grants
                .get(&(k.account.clone(), floor.to_owned()))
                .map(String::as_str)
                == Some("runs");
        if ok {
            return Ok(());
        }
        self.violations
            .push(format!("{what} without a runs grant and token"));
        Err(Error::Other("403".into()))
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
        if m.runs_fail.contains(floor) {
            return Err(Error::Other("500".into()));
        }
        m.runs(t, floor, "read the runs list")?;
        Ok(m.items
            .iter()
            .filter(|(_, i)| i.floor == floor)
            .filter(|(_, i)| {
                !(i.wanted == "stopped" && i.actual.as_ref().is_none_or(|a| a.value == "stopped"))
            })
            .map(|(id, i)| Run {
                work_item_id: id.clone(),
                floor_revision_id: i.revision.clone(),
                supplying_station_id: "station-1".into(),
                station_name: m
                    .stations
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "Build".into()),
                wanted: Wanted {
                    value: i.wanted.clone(),
                    reason: i.reason.clone(),
                    run: i.run,
                },
                actual: i.actual.clone(),
            })
            .collect())
    }
}

impl Matara for FakeMatara {
    async fn floors(&self, t: &Secret) -> Result<Vec<Floor>, Error> {
        let mut m = self.0.lock().unwrap();
        if m.down {
            return Err(Error::Other("connection refused".into()));
        }
        if t.expose() == ADMIN {
            m.admin_floor_lists += 1;
        } else if m.tok(t).is_none() {
            return Err(Error::Unauthorized);
        }
        Ok(m.floors
            .iter()
            .map(|id| Floor {
                id: id.clone(),
                name: m
                    .floor_names
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| format!("Floor {id}")),
            })
            .collect())
    }
    async fn accounts(&self, t: &Secret) -> Result<Vec<Account>, Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "list accounts")?;
        Ok(m.accounts
            .iter()
            .map(|(id, name)| Account {
                id: id.clone(),
                name: name.clone(),
                role: Some("viewer".into()),
                status: "active".into(),
            })
            .collect())
    }
    async fn create_account(&self, t: &Secret, name: &str) -> Result<Account, Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "create an account")?;
        let id = m.id("sa");
        m.accounts.push((id.clone(), name.into()));
        Ok(Account {
            id,
            name: name.into(),
            role: Some("viewer".into()),
            status: "active".into(),
        })
    }
    async fn grant(&self, t: &Secret, a: &str, f: &str) -> Result<String, Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "read a grant")?;
        m.grants
            .get(&(a.into(), f.into()))
            .cloned()
            .ok_or(Error::NotFound)
    }
    async fn put_grant(&self, t: &Secret, a: &str, f: &str, p: &str) -> Result<(), Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "grant")?;
        m.grants.insert((a.into(), f.into()), p.into());
        Ok(())
    }
    async fn tokens(&self, t: &Secret, a: &str) -> Result<Vec<TokenInfo>, Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "list tokens")?;
        Ok(m.tokens
            .iter()
            .filter(|k| k.account == a)
            .map(|k| TokenInfo {
                id: k.id.clone(),
                revoked_at: k.revoked.then(|| "2026-01-01T00:00:00Z".into()),
            })
            .collect())
    }
    async fn create_token(
        &self,
        t: &Secret,
        a: &str,
        _: &str,
        scopes: &[&str],
    ) -> Result<Minted, Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "create a token")?;
        // Matara's ceiling: `runs:report` and `stations:serve` only after a grant of that purpose.
        for (scope, purpose) in [("runs:report", "runs"), ("stations:serve", "serves")] {
            if scopes.contains(&scope)
                && !m
                    .grants
                    .iter()
                    .any(|((acc, _), p)| acc == a && p == purpose)
            {
                m.violations
                    .push(format!("{scope} asked before a {purpose} grant"));
                return Err(Error::Other("422".into()));
            }
        }
        let id = m.id("tok");
        let secret = format!("secret-{id}");
        m.tokens.push(Tok {
            id: id.clone(),
            account: a.into(),
            secret: secret.clone(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            revoked: false,
        });
        Ok(Minted {
            id,
            secret: Secret::new(secret),
        })
    }
    async fn revoke_token(&self, t: &Secret, id: &str) -> Result<(), Error> {
        let mut m = self.0.lock().unwrap();
        m.admin(t, "revoke a token")?;
        for k in m.tokens.iter_mut().filter(|k| k.id == id) {
            k.revoked = true;
        }
        Ok(())
    }
    async fn runs(&self, t: &Secret, floor: &str) -> Result<Vec<Run>, Error> {
        let runs = self.list_runs(t, floor);
        fire_race(&self.0, &self.2);
        runs
    }
    async fn runtime(&self, t: &Secret, rev: &str) -> Result<Value, Error> {
        let m = self.0.lock().unwrap();
        if m.tok(t).is_none() {
            return Err(Error::Unauthorized);
        }
        if m.unreadable.contains(rev) {
            return Err(Error::Other("503".into()));
        }
        m.runtime.get(rev).cloned().ok_or(Error::NotFound)
    }
    async fn report(&self, t: &Secret, item: &str, r: &Report) -> Result<(), Error> {
        let now = self.now();
        let mut m = self.0.lock().unwrap();
        let floor = m.items.get(item).ok_or(Error::NotFound)?.floor.clone();
        m.runs(t, &floor, "report actual")?;
        m.reports.push((item.into(), r.clone()));
        let i = m.items.get_mut(item).unwrap();
        let old = i.actual.clone();
        let mut a = old.clone().unwrap_or(Actual {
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
        if a.crashes >= i.crash_base + 3 && i.wanted != "stopped" {
            i.wanted = "idle".into();
            i.reason = Some("held_crashes".into());
        }
        i.actual = Some(a);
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
    unpauses: Vec<String>,
}

/// One install's view of the shared Docker: `.2` is its instance.
#[derive(Clone)]
struct FakeDocker(Arc<Mutex<D>>, Arc<Mutex<M>>, String);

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
                    role: Some(s.role),
                    floor: s.floor.clone(),
                    item: s.item.clone(),
                    spec: s.hash(),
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
    async fn image(&self, name: &str) -> Result<Option<String>, String> {
        Ok(self.0.lock().unwrap().images.get(name).cloned())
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
    async fn start(&self, spec: &Spec) -> Result<(), String> {
        let mut d = self.0.lock().unwrap();
        let mut m = self.1.lock().unwrap();
        if let Some(e) = &d.start_fails {
            return Err(e.clone());
        }
        if d.containers.contains_key(&spec.name) {
            return Err("name in use".into());
        }
        if d.images.get(&spec.image) != Some(&spec.image_id) {
            m.violations.push(format!(
                "{} started from an image id that is not local",
                spec.name
            ));
        }
        let secrets: Vec<String> = m
            .tokens
            .iter()
            .map(|t| t.secret.clone())
            .chain([ADMIN.to_owned()])
            .collect();
        let carried: Vec<&str> = spec
            .env
            .iter()
            .map(|(_, v)| v.as_str())
            .chain(spec.files.iter().map(|f| f.content.expose()))
            .collect();
        match spec.role {
            Role::Runner => {
                if carried.iter().any(|v| secrets.iter().any(|s| s == v)) {
                    m.violations
                        .push(format!("{} was given a Matara credential", spec.name));
                }
                let id = spec.item.clone().unwrap();
                let i = &m.items[&id];
                if i.wanted != "running" || i.reason.is_some() {
                    let v = format!("{id} started while wanted {} {:?}", i.wanted, i.reason);
                    m.violations.push(v);
                }
            }
            Role::FloorServices => {
                if carried.contains(&ADMIN) {
                    m.violations
                        .push("floor-services was given the admin token".into());
                }
            }
        }
        for (v, _) in &spec.volumes {
            d.volumes.insert(
                v.clone(),
                (self.2.clone(), spec.floor.clone(), spec.item.clone()),
            );
        }
        d.containers.insert(
            spec.name.clone(),
            (self.2.clone(), spec.clone(), State::Running),
        );
        d.starts.push(spec.name.clone());
        Ok(())
    }
    async fn unpause(&self, name: &str) -> Result<(), String> {
        let mut d = self.0.lock().unwrap();
        let (_, _, st) = d.containers.get_mut(name).ok_or("no such container")?;
        *st = State::Running;
        d.unpauses.push(name.into());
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
        Ok(())
    }
}

/// A cancel that lands between matara-docker's two reads, and the runner exiting 0 at once on it.
fn fire_race(m: &Arc<Mutex<M>>, d: &Arc<Mutex<D>>) {
    let Some(id) = m.lock().unwrap().race.take() else {
        return;
    };
    m.lock().unwrap().items.get_mut(&id).unwrap().wanted = "stopped".into();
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

// ---- Store

#[derive(Clone, Default)]
struct FakeStore(Arc<Mutex<BTreeMap<String, Minted>>>);

impl Store for FakeStore {
    fn get(&self, key: &str) -> Option<Minted> {
        self.0.lock().unwrap().get(key).cloned()
    }
    fn put(&self, key: &str, t: &Minted) -> Result<(), String> {
        self.0.lock().unwrap().insert(key.into(), t.clone());
        Ok(())
    }
    fn forget(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }
}

// ---- The world

fn config(instance: &str) -> Config {
    Config {
        matara_url: "http://matara:8080".into(),
        admin_token: Secret::new(ADMIN),
        instance: instance.into(),
        compose_project: None,
        network: "matara".into(),
        runner_image: "matarunner".into(),
        floor_services_image: "floor-services".into(),
        state_dir: "/unused".into(),
        poll: std::time::Duration::from_secs(5),
        walgit: Some(("http://walgit:8080".into(), Secret::new("walgit-secret"))),
        model_proxy: None,
    }
}

type Sup = Supervisor<FakeMatara, FakeDocker, FakeClock, FakeStore>;

struct World {
    m: Arc<Mutex<M>>,
    d: Arc<Mutex<D>>,
    clock: FakeClock,
    store: FakeStore,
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
            m.floor_names
                .insert("f1".into(), "Product Development".into());
            m.runtime.insert("r1".into(), json!({}));
            let mut d = d.lock().unwrap();
            d.images
                .insert("matarunner".into(), "sha256:runner1".into());
            d.images
                .insert("floor-services".into(), "sha256:fs1".into());
        }
        let store = FakeStore::default();
        let sup = World::supervisor(&m, &d, &clock, &store);
        World {
            m,
            d,
            clock,
            store,
            sup,
        }
    }

    fn supervisor(
        m: &Arc<Mutex<M>>,
        d: &Arc<Mutex<D>>,
        clock: &FakeClock,
        store: &FakeStore,
    ) -> Sup {
        Supervisor::new(
            config("md"),
            FakeMatara(m.clone(), clock.clone(), d.clone()),
            FakeDocker(d.clone(), m.clone(), "md".into()),
            clock.clone(),
            store.clone(),
        )
    }

    /// matara-docker stops and starts again: everything in memory is lost; Docker, Matara and the store stay.
    fn restart(&mut self) {
        self.sup = World::supervisor(&self.m, &self.d, &self.clock, &self.store);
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
        m.runtime.entry(revision.into()).or_insert(json!({}));
        m.items.insert(
            id.into(),
            It {
                floor: floor.into(),
                revision: revision.into(),
                wanted: wanted.into(),
                reason: None,
                run: 0,
                actual: None,
                crash_base: 0,
            },
        );
    }

    fn fs_state(&self, floor: &str, st: State) {
        let mut d = self.d.lock().unwrap();
        let (_, _, state) = d
            .containers
            .values_mut()
            .find(|(_, s, _)| s.role == Role::FloorServices && s.floor == floor)
            .unwrap();
        *state = st;
    }

    fn want(&self, id: &str, wanted: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.wanted = wanted.into();
        i.reason = None;
    }

    /// The customer asks for a retry: the hold is lifted.
    fn retry(&self, id: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.wanted = "running".into();
        i.reason = None;
        i.crash_base = i.actual.as_ref().map_or(0, |a| a.crashes);
    }

    fn hold(&self, id: &str, reason: &str) {
        let mut m = self.m.lock().unwrap();
        let i = m.items.get_mut(id).unwrap();
        i.wanted = "idle".into();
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
        i.run = i.actual.as_ref().map_or(0, |a| a.run) + 1;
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

    fn actual(&self, id: &str) -> Option<Actual> {
        self.m.lock().unwrap().items[id].actual.clone()
    }

    fn value(&self, id: &str) -> String {
        self.actual(id).map_or_else(|| "none".into(), |a| a.value)
    }

    fn crashes(&self, id: &str) -> i64 {
        self.actual(id).map_or(0, |a| a.crashes)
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
                !(i.wanted == "stopped" && i.actual.as_ref().is_none_or(|a| a.value == "stopped"))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn active_tokens(&self) -> usize {
        self.m
            .lock()
            .unwrap()
            .tokens
            .iter()
            .filter(|t| !t.revoked)
            .count()
    }
}

// ---- Floors and identities

#[tokio::test]
async fn a_floor_is_set_up_with_its_own_identities_and_its_floor_services() {
    let mut w = World::new();
    w.pass().await;
    {
        let m = w.m.lock().unwrap();
        let names: Vec<&str> = m.accounts.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, ["md runs", "md floor-services f1"]);
        let purposes: Vec<&str> = m.grants.values().map(String::as_str).collect();
        assert_eq!(purposes, ["runs", "serves"]);
        let scopes: Vec<String> = m.tokens.iter().map(|t| t.scopes.join(",")).collect();
        assert_eq!(scopes, ["read,runs:report", "read,stations:serve"]);
    }
    let d = w.d.lock().unwrap();
    let (_, spec, state) = &d.containers["md-fs-product-development-f1"];
    assert_eq!(*state, State::Running);
    assert_eq!(spec.image_id, "sha256:fs1");
    let fs_token = &w.m.lock().unwrap().tokens[1].secret;
    assert!(
        spec.files
            .iter()
            .any(|f| f.content.expose() == fs_token && f.mode == 0o400)
    );
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == "MATARA_FLOOR_ID" && v == "f1")
    );
}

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
    assert_eq!(
        w.starts("md-fs-product-development-f1"),
        1,
        "floor-services is adopted"
    );
    let m = w.m.lock().unwrap();
    assert_eq!(m.accounts.len(), 2);
    assert_eq!(m.tokens.len(), 2, "no token minted on a restart");
    assert_eq!(m.reports.len(), 1, "only the start was news");
}

#[tokio::test]
async fn a_lost_token_file_mints_one_token_revokes_the_old_and_replaces_floor_services() {
    let mut w = World::new();
    w.pass().await;
    w.store.0.lock().unwrap().clear();
    w.restart();
    w.pass().await;
    assert_eq!(w.active_tokens(), 2, "old tokens revoked, one new of each");
    assert_eq!(w.m.lock().unwrap().tokens.len(), 4);
    assert_eq!(
        w.starts("md-fs-product-development-f1"),
        2,
        "floor-services now runs on its new token"
    );
    w.passes(2).await;
    assert_eq!(w.starts("md-fs-product-development-f1"), 2);
}

#[tokio::test]
async fn a_revoked_runs_token_is_replaced() {
    let mut w = World::new();
    w.pass().await;
    for t in w.m.lock().unwrap().tokens.iter_mut() {
        if t.scopes.contains(&"runs:report".to_owned()) {
            t.revoked = true;
        }
    }
    w.add("a", "running");
    w.pass().await;
    assert!(!w.running("a"), "the runs list was refused this pass");
    w.passes(1).await;
    assert!(w.running("a"));
    assert_eq!(w.active_tokens(), 2);
}

// ---- Runners

/// Start, idle, stopped: the runner is started on its own volumes, left running while idle, removed with its
/// volumes once Matara wants it stopped, and the item leaves the runs list.
#[tokio::test]
async fn a_normal_run() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.volumes("a"), 2);
    let a = w.actual("a").unwrap();
    assert_eq!((a.value.as_str(), a.run), ("running", 1));
    let spec = w.runner_spec("a");
    assert_eq!(spec.image_id, "sha256:runner1");
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == "MATARUNNER_FLOOR_SERVICES_URL" && v == "http://md-fs-f1:8080")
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
        w.actual("a").unwrap().reason.as_deref(),
        Some("the runner container exited with code 1")
    );
    w.restart();
    w.jump(5);
    w.pass().await;
    assert_eq!(w.runner("a"), None, "no start within 10 s");
    w.jump(5);
    w.pass().await;
    assert!(w.running("a"), "started after 10 s");
    assert_eq!(w.actual("a").unwrap().run, 2);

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
        let t = w.store.get("runs").unwrap().secret;
        sup.matara.report(&t, "a", &report).await.unwrap();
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
    assert_eq!(w.actual("a").unwrap().run, 4);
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
    assert!(
        w.d.lock()
            .unwrap()
            .containers
            .contains_key("md-fs-product-development-f1")
    );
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
        .runtime
        .insert("r1".into(), json!({"docker": {"image": "my-runner:dev"}}));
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

/// A missing image is pulled once; when that fails the item waits for `image` (not a crash) and the pull is tried
/// again a minute later. Once the image is built locally the item starts.
#[tokio::test]
async fn a_missing_image_is_a_wait_for_the_image_not_a_crash() {
    let mut w = World::new();
    w.m.lock()
        .unwrap()
        .runtime
        .insert("r1".into(), json!({"docker": {"image": "my-runner:dev"}}));
    w.add("a", "running");
    w.pass().await;
    let a = w.actual("a").unwrap();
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
    let a = w.actual("a").unwrap();
    assert!(
        a.reason
            .unwrap()
            .contains("my-runner:dev is not in the local Docker daemon")
    );
    assert_eq!((a.crashes, w.runner("a")), (0, None));
    w.run_for(50).await;
    assert_eq!(
        w.d.lock().unwrap().pulls.len(),
        1,
        "not pulled again within a minute"
    );
    assert_eq!(
        w.reports("a").len(),
        2,
        "pulling, then why it failed; once each"
    );
    w.run_for(10).await;
    assert_eq!(w.d.lock().unwrap().pulls.len(), 2);
    w.d.lock()
        .unwrap()
        .images
        .insert("my-runner:dev".into(), "sha256:built".into());
    w.pass().await;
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
    assert_eq!(w.actual("a").unwrap().waiting_for.as_deref(), Some("image"));
    w.pass().await;
    assert!(w.running("a"), "started once the pull brought it");
    assert_eq!(w.runner_spec("a").image_id, "sha256:pulled");
}

/// A rebuilt floor-services image replaces floor-services; a rebuilt runner image does not stop a running runner,
/// the next start uses it.
#[tokio::test]
async fn a_rebuilt_image_replaces_floor_services_and_waits_for_the_next_runner_start() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    {
        let mut d = w.d.lock().unwrap();
        d.images
            .insert("floor-services".into(), "sha256:fs2".into());
        d.images
            .insert("matarunner".into(), "sha256:runner2".into());
    }
    w.pass().await;
    assert_eq!(w.starts("md-fs-product-development-f1"), 2);
    assert_eq!(w.runner_spec("a").image_id, "sha256:runner1");
    w.exit("a", 1);
    w.pass().await;
    w.run_for(10).await;
    assert_eq!(w.runner_spec("a").image_id, "sha256:runner2");
}

// ---- Failures the review asked for

/// A start that fails is reported `crashed` with the error, so it backs off and Matara never shows `running` with
/// nothing running; `run` does not climb every pass.
#[tokio::test]
async fn a_failed_start_is_a_crash_that_backs_off() {
    let mut w = World::new();
    w.d.lock().unwrap().start_fails = Some("no space left on device".into());
    w.pass().await;
    w.add("a", "running");
    w.pass().await;
    let a = w.actual("a").unwrap();
    assert_eq!((a.value.as_str(), a.crashes, a.run), ("crashed", 1, 1));
    assert!(a.reason.unwrap().contains("no space left on device"));
    w.run_for(5).await;
    assert_eq!(
        w.actual("a").unwrap().run,
        1,
        "no new try within the backoff"
    );
    w.run_for(5).await;
    let a = w.actual("a").unwrap();
    assert_eq!((a.value.as_str(), a.crashes, a.run), ("crashed", 2, 2));
    w.d.lock().unwrap().start_fails = None;
    w.run_for(20).await;
    assert!(w.running("a"));
}

#[tokio::test]
async fn nothing_is_done_while_docker_cannot_be_read() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.want("a", "stopped");
    w.d.lock().unwrap().down = true;
    w.passes(3).await;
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
async fn an_unreadable_revision_starts_nothing_and_stops_nothing() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.m.lock().unwrap().unreadable.insert("r1".into());
    w.add("b", "running");
    w.add_to("c", "running", "f1", "r2");
    w.passes(3).await;
    assert!(w.running("a"), "a running runner is not touched");
    assert_eq!((w.runner("b"), w.actual("b").is_none()), (None, true));
    assert!(w.running("c"));
}

/// Docker restarts a failing floor-services itself (on-failure, with its backoff), keeping its logs; matara-docker
/// does not remove and start it again every pass. Once it stops for good its logs are kept and it is replaced.
#[tokio::test]
async fn a_crash_looping_floor_services_is_left_to_docker_s_backoff() {
    let mut w = World::new();
    w.pass().await;
    w.fs_state("f1", State::Other("restarting".into()));
    w.run_for(60).await;
    assert_eq!(w.starts("md-fs-product-development-f1"), 1);
    w.fs_state(
        "f1",
        State::Exited {
            code: 0,
            oom: false,
        },
    );
    w.pass().await;
    assert_eq!(w.starts("md-fs-product-development-f1"), 2);
    assert_eq!(
        w.d.lock().unwrap().kept_logs,
        ["md-fs-product-development-f1"]
    );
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

/// After the first grant matara-docker lists the Floors as itself; the admin token is for setup only.
#[tokio::test]
async fn the_admin_token_is_for_setup_only() {
    let mut w = World::new();
    w.add("a", "running");
    w.passes(5).await;
    w.restart();
    w.passes(5).await;
    assert_eq!(w.m.lock().unwrap().admin_floor_lists, 1);
}

/// A token an admin revoked is noticed within `TOKEN_CHECK`, a new one minted, and floor-services moved onto it.
#[tokio::test]
async fn a_revoked_floor_services_token_is_replaced_within_the_check() {
    let mut w = World::new();
    w.pass().await;
    for t in w.m.lock().unwrap().tokens.iter_mut() {
        if t.scopes.contains(&"stations:serve".to_owned()) {
            t.revoked = true;
        }
    }
    w.run_for(9 * MIN).await;
    assert_eq!(w.starts("md-fs-product-development-f1"), 1);
    w.run_for(2 * MIN).await;
    assert_eq!(w.starts("md-fs-product-development-f1"), 2);
    assert_eq!(w.active_tokens(), 2);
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
        m.runtime.insert("r9".into(), json!({}));
        m.items.insert(
            "z".into(),
            It {
                floor: "f9".into(),
                revision: "r9".into(),
                wanted: "running".into(),
                reason: None,
                run: 0,
                actual: None,
                crash_base: 0,
            },
        );
    }
    let mut other = Supervisor::new(
        config("other"),
        FakeMatara(other_m.clone(), w.clock.clone(), w.d.clone()),
        FakeDocker(w.d.clone(), other_m.clone(), "other".into()),
        w.clock.clone(),
        FakeStore::default(),
    );
    for _ in 0..3 {
        other.pass().await;
        w.pass().await;
    }
    assert!(other_m.lock().unwrap().violations.is_empty());
    let d = w.d.lock().unwrap();
    let names: Vec<&str> = d.containers.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "md-fs-product-development-f1",
            "md-run-build-a",
            "other-fs-floor-f9-f9",
            "other-run-build-z"
        ]
    );
    assert_eq!(d.volumes.len(), 4);
}

// ---- Names

/// A Floor renamed: floor-services is replaced under its new name (the old container goes, no stray), and the
/// running runner is left as it is: it reaches floor-services by an alias of ids, which did not change.
#[tokio::test]
async fn a_renamed_floor_replaces_floor_services_and_keeps_its_runners() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    let alias = w.d.lock().unwrap().containers["md-fs-product-development-f1"]
        .1
        .aliases
        .clone();
    w.m.lock()
        .unwrap()
        .floor_names
        .insert("f1".into(), "Delivery".into());
    w.passes(2).await;
    let d = w.d.lock().unwrap();
    let names: Vec<&str> = d.containers.keys().map(String::as_str).collect();
    assert_eq!(names, ["md-fs-delivery-f1", "md-run-build-a"]);
    assert_eq!(d.containers["md-fs-delivery-f1"].1.aliases, alias);
    assert_eq!(
        d.starts.iter().filter(|s| s.starts_with("md-run")).count(),
        1
    );
    let url = |s: &Spec| {
        s.env
            .iter()
            .find(|(k, _)| k == "MATARUNNER_FLOOR_SERVICES_URL")
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        url(&d.containers["md-run-build-a"].1),
        Some(format!("http://{}:8080", alias[0]))
    );
}

/// Containers and volumes made by the previous version (other names, same labels): the runner is adopted and left
/// running, floor-services is replaced, and a restart of the runner goes on with its old volumes, which are
/// removed once the item is stopped. Nothing is left behind.
#[tokio::test]
async fn containers_of_the_previous_version_are_adopted_or_replaced_and_the_work_kept() {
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
        rename("md-fs-product-development-f1", "md-fs-f1");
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
    assert!(
        w.d.lock()
            .unwrap()
            .containers
            .contains_key("md-fs-product-development-f1")
    );
    assert!(!w.d.lock().unwrap().containers.contains_key("md-fs-f1"));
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
    let names: Vec<&str> = d.containers.keys().map(String::as_str).collect();
    assert_eq!(names, ["md-fs-product-development-f1"]);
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
        .insert("a".into(), "Review".into());
    w.run_for(MIN).await;
    assert!(w.running("a"), "adopted under its old name");
    assert_eq!(w.starts("md-run-build-a"), 1);
    w.exit("a", 1);
    w.pass().await;
    w.run_for(15).await;
    let d = w.d.lock().unwrap();
    let (_, spec, st) = &d.containers["md-run-review-a"];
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
    let a = w.actual("a").unwrap();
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
    assert_eq!(w.actual("a").unwrap().run, 2);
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
    assert!(w.d.lock().unwrap().unpauses.is_empty());
    assert_eq!(w.reports("a").len(), 1);
    w.ask_new_run("a");
    w.pass().await;
    assert!(w.running("a"));
    assert_eq!(w.starts("md-run-build-a"), 2);
    assert_eq!(w.actual("a").unwrap().run, 2);
    assert!(w.no_crash_reported("a"));
}

/// A paused floor-services is unpaused every pass it is seen paused: matara-docker never pauses one, and the
/// Floor's runners need it. It is not replaced, and its runners are left as they are.
#[tokio::test]
async fn a_paused_floor_services_is_unpaused_each_pass() {
    let mut w = World::new();
    w.add("a", "running");
    w.pass().await;
    w.fs_state("f1", State::Paused);
    w.pass().await;
    assert_eq!(
        w.d.lock().unwrap().unpauses,
        ["md-fs-product-development-f1"]
    );
    w.fs_state("f1", State::Paused);
    w.run_for(5).await;
    w.fs_state("f1", State::Paused);
    w.run_for(5).await;
    assert_eq!(w.d.lock().unwrap().unpauses.len(), 3);
    assert_eq!(w.starts("md-fs-product-development-f1"), 1);
    assert!(w.running("a"));
    assert_eq!(w.reports("a").len(), 1);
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
    assert_eq!(w.actual("a").unwrap().run, 2);
    for _ in 0..3 {
        w.restart();
        w.run_for(MIN).await;
    }
    assert_eq!(w.starts("md-run-build-a"), 2);
    assert_eq!(w.actual("a").unwrap().run, 2);
    // Asked again later: honoured again, once, across a restart right after.
    w.ask_new_run("a");
    w.pass().await;
    w.restart();
    w.run_for(MIN).await;
    assert_eq!(w.starts("md-run-build-a"), 3);
    assert_eq!(w.actual("a").unwrap().run, 3);
    assert!(w.no_crash_reported("a"));
}
