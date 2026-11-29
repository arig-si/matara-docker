//! The rules: given what Matara wants, what Docker shows and the time, what to do. No I/O.
//!
//! The runner rules (start, stop, hold, crash with backoff, crashes forgotten, run numbers, only news is reported)
//! are written for containers: a container that exits while its item is not wanted stopped is a crash, Docker
//! says so directly. Whether the runner inside a container that is
//! up is alive is not judged here: Matara judges it and asks for a new run by raising `wanted.run`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::model::{Actual, Container, Image, Report, Role, Run, Spec, State, Volume};

/// What Matara says this pass. `floors: None`: the Floors list could not be read, so nothing is touched.
#[derive(Debug, Clone, Default)]
pub struct FromMatara {
    pub floors: Option<Vec<FloorView>>,
}

#[derive(Debug, Clone)]
pub struct FloorView {
    pub id: String,
    /// The Floor's floor-services container; `None` while its identity could not be set up (left as it is).
    pub floor_services: Option<Spec>,
    /// The runs list; `None` when it could not be read (the Floor's runners are left as they are).
    pub runs: Option<Vec<Item>>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub run: Run,
    /// The runner's container; `None` when it cannot be known this pass (its Revision could not be read).
    pub spec: Option<Spec>,
}

/// What Docker shows: every container and volume with matara-docker's label, and the images the specs name.
#[derive(Debug, Clone, Default)]
pub struct FromDocker {
    pub containers: Vec<Container>,
    pub volumes: Vec<Volume>,
    pub images: BTreeMap<String, Image>,
}

/// One thing to do. A plan's steps run in order; the first that fails ends the plan for this pass.
#[derive(Debug, Clone)]
pub enum Step {
    Report {
        item: String,
        report: Report,
    },
    /// Make the spec's volumes (if missing) and its container, put its files in, start it. When it fails and
    /// `crashes_if_it_fails` is set, the item is reported `crashed` with that many crashes and the error.
    Start {
        spec: Spec,
        crashes_if_it_fails: Option<i64>,
    },
    /// Copy the last lines the container wrote into matara-docker's log, before it is removed. Never ends a plan.
    KeepLogs(String),
    /// Unpause floor-services: matara-docker never pauses it, and its runners need it.
    Unpause(String),
    RemoveContainer(String),
    RemoveVolume(String),
}

#[derive(Debug, Clone)]
pub struct Plan {
    /// What it is about, for the log: `floor-services <floor>` or `item <id>`.
    pub about: String,
    pub steps: Vec<Step>,
}

/// How long to wait before starting an item again after its `n`th crash in a row: 10 s, doubled for each crash,
/// at most 5 minutes.
pub fn crash_backoff(n: u32) -> Duration {
    let s = 10u64.saturating_mul(1 << n.saturating_sub(1).min(10));
    Duration::from_secs(s.min(300))
}

/// A runner reported running this long with crashes still counted starts a new row: `crashes` goes back to 0.
pub const CRASH_FORGOTTEN: Duration = Duration::from_secs(600);

fn since(a: &Actual) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(&a.since, &Rfc3339).ok()
}

/// Matara holds the item (`held_gave_up`, `held_crashes`, `held_not_responding`): nothing starts it until an act in
/// Matara lifts the hold.
pub fn held(r: &Run) -> bool {
    r.wanted
        .reason
        .as_deref()
        .is_some_and(|w| w.starts_with("held_"))
}

/// Reported `crashed`, and `crash_backoff(crashes)` has not passed since. From Matara alone, so it holds across a
/// restart of matara-docker.
pub fn in_backoff(r: &Run, now: OffsetDateTime) -> bool {
    let Some(a) = r.actual.as_ref().filter(|a| a.value == "crashed") else {
        return false;
    };
    let n = u32::try_from(a.crashes.max(0)).unwrap_or(u32::MAX);
    since(a).is_some_and(|s| now < s + crash_backoff(n))
}

/// Wanted running, not held, not backing off after a crash.
pub fn due(r: &Run, now: OffsetDateTime) -> bool {
    r.wanted.value == "running" && !held(r) && !in_backoff(r, now)
}

fn last_run(r: &Run) -> i64 {
    r.actual.as_ref().map_or(0, |a| a.run)
}

/// Matara asks for a new run: the runner it has is below the lowest run it wants (it found the runner not
/// responding). The runner's container is replaced.
pub fn new_run_wanted(r: &Run) -> bool {
    last_run(r) < r.wanted.run
}

/// The run a start begins: one past the last, and at least the lowest run Matara wants.
pub fn next_run(r: &Run) -> i64 {
    (last_run(r) + 1).max(r.wanted.run)
}

/// `crashed` with one more crash in a row. `None` when Matara has `crashed` already: that crash was reported and
/// the container not yet removed (a restart between the two), so it is not counted twice.
pub fn crash_report(r: &Run, why: String) -> Option<Report> {
    match &r.actual {
        Some(a) if a.value == "crashed" => None,
        a => Some(Report::crashed(
            why,
            a.as_ref().map_or(0, |a| a.crashes) + 1,
        )),
    }
}

/// A `running` report, with `crashes` set back to 0 once the runner has been reported running for
/// `CRASH_FORGOTTEN` with crashes still counted.
pub fn quiet(r: &Run, now: OffsetDateTime) -> Report {
    let mut rep = Report::running();
    if let Some(a) = &r.actual
        && a.value == "running"
        && a.crashes > 0
        && since(a).is_some_and(|s| now - s >= CRASH_FORGOTTEN)
    {
        rep.crashes = Some(0);
    }
    rep
}

fn says_same(c: &Actual, n: &Report) -> bool {
    c.value == n.value
        && c.waiting_for == n.waiting_for
        && c.reason == n.reason
        && n.crashes.is_none_or(|x| x == c.crashes)
        && n.run.is_none_or(|x| x == c.run)
}

/// Whether `new` tells Matara something its `actual` does not say yet. Before any report, `stopped` says nothing
/// (nothing ran), except that an item wanted stopped is reported stopped once, so it leaves the runs list.
pub fn is_news(wanted: &str, current: Option<&Actual>, new: &Report) -> bool {
    match current {
        None => new.value != "stopped" || wanted == "stopped",
        Some(c) => !says_same(c, new),
    }
}

fn exit_reason(code: i64, oom: bool) -> String {
    if oom {
        "the runner container ran out of memory".into()
    } else {
        format!("the runner container exited with code {code}")
    }
}

/// The image's id, or why it cannot be had.
fn image(d: &FromDocker, name: &str) -> Result<String, String> {
    match d.images.get(name) {
        Some(Image::Present(id)) => Ok(id.clone()),
        Some(Image::Missing(why)) => Err(why.clone()),
        None => Err(format!("image {name} was not looked up")),
    }
}

/// The item's volumes as they are: a volume already made for the item (by an earlier start, under an older name)
/// is used again for the same mount, told by its name's last part (`-work`, `-home`), so the work survives a
/// restart whatever the names are now.
fn with_volumes(spec: &Spec, have: &[&Volume]) -> Spec {
    let mut s = spec.clone();
    for (name, _) in &mut s.volumes {
        let part = name.rsplit('-').next().unwrap_or_default().to_owned();
        if let Some(v) = have
            .iter()
            .find(|v| v.name.rsplit('-').next() == Some(part.as_str()))
        {
            name.clone_from(&v.name);
        }
    }
    s
}

fn with_image(spec: &Spec, id: String) -> Spec {
    Spec {
        image_id: id,
        ..spec.clone()
    }
}

/// What to do for one item of a runs list.
fn runner(
    item: &Item,
    c: Option<&Container>,
    vols: &[&Volume],
    d: &FromDocker,
    now: OffsetDateTime,
) -> Vec<Step> {
    let r = &item.run;
    let id = &r.work_item_id;
    let wanted = r.wanted.value.as_str();
    let report = |rep: Report| {
        is_news(wanted, r.actual.as_ref(), &rep).then(|| Step::Report {
            item: id.clone(),
            report: rep,
        })
    };
    // A start of a due item: `running` with the next run goes first, so the runner reads its new run; a start that
    // then fails is reported `crashed`, so it backs off like any crash. A missing image is a wait, never a crash.
    let start = || -> Vec<Step> {
        let Some(spec) = &item.spec else {
            return Vec::new();
        };
        match image(d, &spec.image) {
            Ok(image_id) => vec![
                Step::Report {
                    item: id.clone(),
                    report: Report {
                        run: Some(next_run(r)),
                        ..Report::running()
                    },
                },
                Step::Start {
                    spec: with_volumes(&with_image(spec, image_id), vols),
                    crashes_if_it_fails: Some(r.actual.as_ref().map_or(0, |a| a.crashes) + 1),
                },
            ],
            Err(why) => report(Report::waiting("image", why)).into_iter().collect(),
        }
    };
    let mut steps = Vec::new();
    match (wanted, c.map(|c| &c.state)) {
        ("", _) => {}
        // Nothing needs to run for it again: container and volumes go, then `stopped` is reported.
        ("stopped", _) => {
            steps.extend(c.map(|c| Step::RemoveContainer(c.name.clone())));
            steps.extend(vols.iter().map(|v| Step::RemoveVolume(v.name.clone())));
            steps.extend(report(Report::stopped()));
        }
        // Exited while Matara holds the item (the runner gave up, or crashed too often): the runner is done, not
        // crashed. Removed; the volumes stay.
        (_, Some(State::Exited { .. })) if held(r) => {
            steps.push(Step::KeepLogs(c.unwrap().name.clone()));
            steps.push(Step::RemoveContainer(c.unwrap().name.clone()));
        }
        // Exited while not wanted stopped: a crash. Reported, then removed; the volumes stay for the next start.
        (_, Some(State::Exited { code, oom })) => {
            let why = exit_reason(*code, *oom);
            steps.push(Step::KeepLogs(c.unwrap().name.clone()));
            steps.extend(crash_report(r, why).map(|rep| Step::Report {
                item: id.clone(),
                report: rep,
            }));
            steps.push(Step::RemoveContainer(c.unwrap().name.clone()));
        }
        // A start that did not finish: removed, and started again on a later pass.
        (_, Some(State::Created)) => steps.push(Step::RemoveContainer(c.unwrap().name.clone())),
        // Matara asks for a new run (it found this runner not responding): the container is replaced. Not a
        // crash, nothing is reported for the removal; the volumes stay. Started again at once when due; else a
        // later pass reports `stopped`.
        (_, Some(State::Running | State::Paused | State::Other(_))) if new_run_wanted(r) => {
            steps.push(Step::KeepLogs(c.unwrap().name.clone()));
            steps.push(Step::RemoveContainer(c.unwrap().name.clone()));
            if due(r, now) {
                steps.extend(start());
            }
        }
        // Running, wanted running or idle: an idle runner is left running.
        (_, Some(State::Running)) => steps.extend(report(quiet(r, now))),
        // Paused by someone else, restarting, being removed: left as it is. Matara notices a runner that stays
        // silent and asks for a new run.
        (_, Some(State::Paused | State::Other(_))) => {}
        (_, None) if due(r, now) => steps.extend(start()),
        // Backing off after a crash: `crashed` stays what Matara has until the next start.
        (_, None) if in_backoff(r, now) => {}
        (_, None) => steps.extend(report(Report::stopped())),
    }
    steps
}

/// What to do for a Floor's floor-services: start it when it is not there, replace it when it was started with
/// another spec (a new token, a rebuilt image) or has stopped for good, unpause it when it is paused
/// (matara-docker never pauses it). While Docker restarts it after a failure (its restart policy, with Docker's
/// backoff) it is left to Docker.
fn floor_services(spec: &Spec, c: Option<&Container>, d: &FromDocker) -> Vec<Step> {
    let Ok(id) = image(d, &spec.image) else {
        return Vec::new();
    };
    let spec = with_image(spec, id);
    let start = |spec: Spec| Step::Start {
        spec,
        crashes_if_it_fails: None,
    };
    match c {
        None => vec![start(spec)],
        Some(c) if c.spec != spec.hash() => {
            vec![Step::RemoveContainer(c.name.clone()), start(spec)]
        }
        Some(c) => match c.state {
            State::Paused => vec![Step::Unpause(c.name.clone())],
            State::Running | State::Other(_) => Vec::new(),
            State::Exited { .. } | State::Created => vec![
                Step::KeepLogs(c.name.clone()),
                Step::RemoveContainer(c.name.clone()),
                start(spec),
            ],
        },
    }
}

pub fn decide(m: &FromMatara, d: &FromDocker, now: OffsetDateTime) -> Vec<Plan> {
    let Some(floors) = &m.floors else {
        return Vec::new();
    };
    let mut plans = Vec::new();
    let mut plan = |about: String, steps: Vec<Step>| {
        if !steps.is_empty() {
            plans.push(Plan { about, steps });
        }
    };
    let listed: BTreeSet<&str> = floors.iter().map(|f| f.id.as_str()).collect();
    // A container or volume is a stray when Matara no longer lists its Floor, or (once the Floor's runs list is
    // read) its item; a container whose labels do not say what it is for is a stray too.
    let mut known: BTreeSet<&str> = BTreeSet::new();
    let mut runs_read: BTreeSet<&str> = BTreeSet::new();
    for f in floors {
        if let Some(spec) = &f.floor_services {
            let fs = d
                .containers
                .iter()
                .find(|c| c.floor == f.id && c.role == Some(Role::FloorServices));
            plan(
                format!("floor-services {}", f.id),
                floor_services(spec, fs, d),
            );
        }
        // The runs list not read: the runners are left as they are.
        let Some(items) = &f.runs else {
            continue;
        };
        runs_read.insert(&f.id);
        for item in items {
            let id = item.run.work_item_id.as_str();
            known.insert(id);
            let container = d
                .containers
                .iter()
                .find(|c| c.role == Some(Role::Runner) && c.item.as_deref() == Some(id));
            let vols: Vec<&Volume> = d
                .volumes
                .iter()
                .filter(|v| v.item.as_deref() == Some(id))
                .collect();
            plan(format!("item {id}"), runner(item, container, &vols, d, now));
        }
    }
    let stray = |floor: &str, item: Option<&str>, role: Option<Role>| {
        if !listed.contains(floor) {
            return true;
        }
        match (role, item) {
            (Some(Role::FloorServices), _) => false,
            (_, Some(i)) => runs_read.contains(floor) && !known.contains(i),
            (_, None) => true,
        }
    };
    for c in &d.containers {
        if stray(&c.floor, c.item.as_deref(), c.role) {
            plan(
                format!("stray container {}", c.name),
                vec![Step::RemoveContainer(c.name.clone())],
            );
        }
    }
    for v in &d.volumes {
        if stray(&v.floor, v.item.as_deref(), Some(Role::Runner)) {
            plan(
                format!("stray volume {}", v.name),
                vec![Step::RemoveVolume(v.name.clone())],
            );
        }
    }
    plans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Wanted;

    fn run(wanted: &str, actual: Option<(&str, i64, &str)>) -> Run {
        Run {
            work_item_id: "a".into(),
            floor_revision_id: "r".into(),
            supplying_station_id: "s".into(),
            station_name: "Build".into(),
            wanted: Wanted {
                value: wanted.into(),
                reason: None,
                run: 0,
            },
            actual: actual.map(|(v, crashes, since)| Actual {
                value: v.into(),
                waiting_for: None,
                reason: None,
                since: since.into(),
                crashes,
                run: 1,
            }),
        }
    }

    fn at(s: &str) -> OffsetDateTime {
        OffsetDateTime::parse(s, &Rfc3339).unwrap()
    }

    #[test]
    fn backoff_is_10_s_doubled_to_at_most_5_minutes() {
        let s: Vec<u64> = (1..=7).map(|n| crash_backoff(n).as_secs()).collect();
        assert_eq!(s, [10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(crash_backoff(0).as_secs(), 10);
    }

    #[test]
    fn a_crash_backs_off_from_when_it_was_reported() {
        let r = run("running", Some(("crashed", 2, "2026-01-01T00:00:00Z")));
        assert!(in_backoff(&r, at("2026-01-01T00:00:19Z")));
        assert!(!in_backoff(&r, at("2026-01-01T00:00:20Z")));
        assert!(!due(&r, at("2026-01-01T00:00:19Z")));
        assert!(due(&r, at("2026-01-01T00:00:20Z")));
    }

    #[test]
    fn a_crash_already_reported_is_not_counted_again() {
        let r = run("running", Some(("crashed", 1, "2026-01-01T00:00:00Z")));
        assert_eq!(crash_report(&r, "x".into()), None);
        let r = run("running", Some(("running", 1, "2026-01-01T00:00:00Z")));
        assert_eq!(crash_report(&r, "x".into()).unwrap().crashes, Some(2));
        assert_eq!(
            crash_report(&run("running", None), "x".into())
                .unwrap()
                .crashes,
            Some(1)
        );
    }

    #[test]
    fn ten_quiet_minutes_forget_the_crashes() {
        let r = run("running", Some(("running", 2, "2026-01-01T00:00:00Z")));
        assert_eq!(quiet(&r, at("2026-01-01T00:09:59Z")).crashes, None);
        assert_eq!(quiet(&r, at("2026-01-01T00:10:00Z")).crashes, Some(0));
    }

    #[test]
    fn only_news_is_reported() {
        let r = run("running", Some(("running", 0, "2026-01-01T00:00:00Z")));
        assert!(!is_news("running", r.actual.as_ref(), &Report::running()));
        assert!(is_news("running", r.actual.as_ref(), &Report::stopped()));
        assert!(!is_news("running", None, &Report::stopped()));
        assert!(is_news("stopped", None, &Report::stopped()));
    }

    #[test]
    fn a_held_item_is_not_due() {
        let mut r = run("idle", None);
        r.wanted.reason = Some("held_crashes".into());
        assert!(held(&r));
        assert!(!due(&r, at("2026-01-01T00:00:00Z")));
    }

    #[test]
    fn the_next_run_is_one_past_the_last_and_at_least_what_matara_wants() {
        let mut r = run("running", None);
        assert_eq!((next_run(&r), new_run_wanted(&r)), (1, false));
        r.wanted.run = 1;
        assert_eq!((next_run(&r), new_run_wanted(&r)), (1, true));
        // `run()` reports run 1.
        let mut r = run("running", Some(("running", 0, "2026-01-01T00:00:00Z")));
        assert_eq!((next_run(&r), new_run_wanted(&r)), (2, false));
        r.wanted.run = 1;
        assert_eq!((next_run(&r), new_run_wanted(&r)), (2, false));
        r.wanted.run = 2;
        assert_eq!((next_run(&r), new_run_wanted(&r)), (2, true));
        r.wanted.run = 5;
        assert_eq!((next_run(&r), new_run_wanted(&r)), (5, true));
    }
}
