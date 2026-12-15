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

use crate::model::{Container, Image, Report, Run, RunState, Spec, State, Volume};

/// What Matara says this pass. `floors: None`: the Floors list could not be read, so nothing is touched.
#[derive(Debug, Clone, Default)]
pub struct FromMatara {
    pub floors: Option<Vec<FloorView>>,
}

#[derive(Debug, Clone)]
pub struct FloorView {
    pub id: String,
    /// The runs list; `None` when it could not be read (the Floor's runners are left as they are).
    pub runs: Option<Vec<Item>>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub run: Run,
    pub spec: Spec,
}

/// What Docker shows for this installation, and the images the specs name.
#[derive(Debug, Clone, Default)]
pub struct FromDocker {
    pub containers: Vec<Container>,
    pub volumes: Vec<Volume>,
    pub payload_caches: BTreeSet<String>,
    pub images: BTreeMap<String, Image>,
}

/// One thing to do. A plan's steps run in order; the first that fails ends the plan for this pass.
#[derive(Debug, Clone)]
pub enum Step {
    Report {
        item: String,
        report: Report,
    },
    /// Prepare the images and volumes, report the launch generation, then create and start the runner.
    Start {
        spec: Spec,
        crashes_if_it_fails: i64,
    },
    RemoveContainer(String),
    RemoveVolume(String),
}

#[derive(Debug, Clone)]
pub struct Plan {
    /// What it is about, for the log: for example, `item <id>`.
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

fn since(a: &RunState) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(&a.since, &Rfc3339).ok()
}

/// Matara holds the item (`held_gave_up`, `held_crashes`, `held_not_responding`): nothing starts it until an act in
/// Matara lifts the hold.
pub fn held(r: &Run) -> bool {
    r.desired_state
        .reason
        .as_deref()
        .is_some_and(|w| w.starts_with("held_"))
}

/// Reported `crashed`, and `crash_backoff(crashes)` has not passed since. From Matara alone, so it holds across a
/// restart of matara-docker.
pub fn in_backoff(r: &Run, now: OffsetDateTime) -> bool {
    let Some(a) = r.state.as_ref().filter(|a| a.value == "crashed") else {
        return false;
    };
    let n = u32::try_from(a.crashes.max(0)).unwrap_or(u32::MAX);
    since(a).is_some_and(|s| now < s + crash_backoff(n))
}

/// DesiredState running, not held, not backing off after a crash.
pub fn due(r: &Run, now: OffsetDateTime) -> bool {
    r.desired_state.value == "running" && !held(r) && !in_backoff(r, now)
}

/// Matara asks for a new run: the runner it has is below the lowest run it wants (it found the runner not
/// responding). The runner's container is replaced.
pub fn new_run_desired(r: &Run) -> bool {
    r.last_run() < r.desired_state.run
}

/// `crashed` with one more crash in a row. `None` when Matara has `crashed` already: that crash was reported and
/// the container not yet removed (a restart between the two), so it is not counted twice.
pub fn crash_report(r: &Run, why: String) -> Option<Report> {
    match &r.state {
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
    if let Some(a) = &r.state
        && a.value == "running"
        && a.crashes > 0
        && since(a).is_some_and(|s| now - s >= CRASH_FORGOTTEN)
    {
        rep.crashes = Some(0);
    }
    rep
}

fn says_same(c: &RunState, n: &Report) -> bool {
    c.value == n.value
        && c.waiting_for == n.waiting_for
        && c.reason == n.reason
        && n.crashes.is_none_or(|x| x == c.crashes)
        && n.run.is_none_or(|x| x == c.run)
}

/// Whether `new` tells Matara something its `actual` does not say yet. Before any report, `stopped` says nothing
/// (nothing ran), except that an item wanted stopped is reported stopped once, so it leaves the runs list.
pub fn is_news(wanted: &str, current: Option<&RunState>, new: &Report) -> bool {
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
    let wanted = r.desired_state.value.as_str();
    let report = |rep: Report| {
        is_news(wanted, r.state.as_ref(), &rep).then(|| Step::Report {
            item: id.clone(),
            report: rep,
        })
    };
    let start = || -> Vec<Step> {
        let spec = &item.spec;
        let crashes = r.state.as_ref().map_or(0, |a| a.crashes) + 1;
        let images =
            [spec.donor_image.as_str(), spec.image.as_str()].map(|name| d.images.get(name));
        if let [Some(Image::Present(donor)), Some(Image::Present(station))] = images {
            if donor.os != "linux" || !matches!(donor.architecture.as_str(), "amd64" | "arm64") {
                return report(Report::start_failed(
                    "the payload donor must be Linux amd64 or arm64",
                    crashes,
                ))
                .into_iter()
                .collect();
            }
            if donor.shadows_payload {
                return report(Report::start_failed(
                    "the payload donor declares a volume inside the reserved payload mount",
                    crashes,
                ))
                .into_iter()
                .collect();
            }
            if station.os != donor.os || station.architecture != donor.architecture {
                return vec![Step::Report {
                    item: id.clone(),
                    report: Report::image_incompatible(
                        spec.generation,
                        "The Station image must be Linux and match the payload architecture."
                            .into(),
                    ),
                }];
            }
            if station.shadows_payload {
                return vec![Step::Report {
                    item: id.clone(),
                    report: Report::image_incompatible(
                        spec.generation,
                        "The Station image declares a volume inside /opt/matara, where Matara mounts the Runner payload.".into(),
                    ),
                }];
            }
            let mut spec = with_volumes(spec, vols);
            spec.image_id.clone_from(&station.id);
            spec.donor_id.clone_from(&donor.id);
            if station.has_configured_shell {
                spec.env.retain(|(key, _)| key != "SHELL");
            }
            return vec![Step::Start {
                spec,
                crashes_if_it_fails: crashes,
            }];
        }

        // Failed pulls take precedence over a missing image that is still being pulled.
        if let Some(Image::PullFailed(why)) = images
            .iter()
            .flatten()
            .find(|image| matches!(image, Image::PullFailed(_)))
        {
            let failed = Report::start_failed(why, crashes);
            // The cached result of one pull counts once per item. A new pull first reports waiting.
            if r.state
                .as_ref()
                .is_some_and(|a| a.value == "crashed" && a.reason == failed.reason)
            {
                return Vec::new();
            }
            return report(failed).into_iter().collect();
        }

        let why = images.iter().find_map(|image| match image {
            Some(Image::Missing(why)) => Some(why),
            _ => None,
        });
        report(Report::waiting(
            "image",
            why.cloned()
                .unwrap_or_else(|| "the launch images were not looked up".into()),
        ))
        .into_iter()
        .collect()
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
        // Preserve the rejection while held and remove any remnant of the rejected launch.
        (_, _) if r.desired_state.reason.as_deref() == Some("held_image_incompatible") => {
            steps.extend(c.map(|c| Step::RemoveContainer(c.name.clone())));
        }
        // Exited while Matara holds the item (the runner gave up, or crashed too often) or wants a newer run: the
        // runner is done, not crashed. Removed; the volumes stay.
        (_, Some(State::Exited { .. })) if held(r) || new_run_desired(r) => {
            steps.push(Step::RemoveContainer(c.unwrap().name.clone()));
        }
        // Exited while not wanted stopped: a crash. Reported, then removed; the volumes stay for the next start.
        (_, Some(State::Exited { code, oom })) => {
            let why = exit_reason(*code, *oom);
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
        (_, Some(State::Running | State::Paused | State::Other(_))) if new_run_desired(r) => {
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
                .find(|c| c.is_runner && c.item.as_deref() == Some(id));
            let vols: Vec<&Volume> = d
                .volumes
                .iter()
                .filter(|v| v.item.as_deref() == Some(id))
                .collect();
            plan(format!("item {id}"), runner(item, container, &vols, d, now));
        }
    }
    let stray = |floor: &str, item: Option<&str>| {
        if !listed.contains(floor) {
            return true;
        }
        item.is_none_or(|i| runs_read.contains(floor) && !known.contains(i))
    };
    for c in &d.containers {
        if stray(&c.floor, c.item.as_deref()) {
            plan(
                format!("stray container {}", c.name),
                vec![Step::RemoveContainer(c.name.clone())],
            );
        }
    }
    for v in &d.volumes {
        if stray(&v.floor, v.item.as_deref()) {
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
    use crate::config::Config;
    use crate::model::{DesiredState, Secret};

    fn run(wanted: &str, actual: Option<(&str, i64, &str)>) -> Run {
        Run {
            work_item_id: "a".into(),
            image: None,
            supplying_station_id: "s".into(),
            station_name: "Build".into(),
            desired_state: DesiredState {
                value: wanted.into(),
                reason: None,
                run: 0,
            },
            state: actual.map(|(v, crashes, since)| RunState {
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
        assert!(!is_news("running", r.state.as_ref(), &Report::running()));
        assert!(is_news("running", r.state.as_ref(), &Report::stopped()));
        assert!(!is_news("running", None, &Report::stopped()));
        assert!(is_news("stopped", None, &Report::stopped()));
    }

    #[test]
    fn a_held_item_is_not_due() {
        let mut r = run("idle", None);
        r.desired_state.reason = Some("held_crashes".into());
        assert!(held(&r));
        assert!(!due(&r, at("2026-01-01T00:00:00Z")));
    }

    fn after_exit(reason: Option<&str>, wanted_run: i64) -> Vec<Step> {
        let mut r = run("running", Some(("running", 0, "2026-01-01T00:00:00Z")));
        r.desired_state.reason = reason.map(Into::into);
        r.desired_state.run = wanted_run;
        let config = Config {
            matara_url: "https://matara.example.com".into(),
            runtime_token: Secret::new("t"),
            instance: "md".into(),
            compose_project: None,
            network: "matara".into(),
            runner_image: "matarunner".into(),
            poll: Duration::from_secs(5),
            model_proxy: None,
        };
        let item = Item {
            spec: crate::spec::runner(&config, "f", &r),
            run: r,
        };
        let container = Container {
            name: "c".into(),
            is_runner: true,
            floor: "f".into(),
            item: Some("a".into()),
            state: State::Exited {
                code: 1,
                oom: false,
            },
        };
        let now = at("2026-01-01T00:01:00Z");
        runner(&item, Some(&container), &[], &FromDocker::default(), now)
    }

    #[test]
    fn a_runner_that_exited_while_held_is_only_removed() {
        let steps = after_exit(Some("held_gave_up"), 1);
        assert!(matches!(steps.as_slice(), [Step::RemoveContainer(_)]));
    }

    #[test]
    fn a_runner_that_exited_before_a_newer_run_is_only_removed() {
        let steps = after_exit(None, 2);
        assert!(matches!(steps.as_slice(), [Step::RemoveContainer(_)]));
    }

    #[test]
    fn a_runner_of_the_wanted_run_that_exited_is_a_crash() {
        let steps = after_exit(None, 1);
        assert!(matches!(
            steps.as_slice(),
            [Step::Report { report, .. }, Step::RemoveContainer(_)] if report.value == "crashed"
        ));
    }

    #[test]
    fn the_next_run_is_one_past_the_last_and_at_least_what_matara_wants() {
        let mut r = run("running", None);
        assert_eq!((r.next_run(), new_run_desired(&r)), (1, false));
        r.desired_state.run = 1;
        assert_eq!((r.next_run(), new_run_desired(&r)), (1, true));
        // `run()` reports run 1.
        let mut r = run("running", Some(("running", 0, "2026-01-01T00:00:00Z")));
        assert_eq!((r.next_run(), new_run_desired(&r)), (2, false));
        r.desired_state.run = 1;
        assert_eq!((r.next_run(), new_run_desired(&r)), (2, false));
        r.desired_state.run = 2;
        assert_eq!((r.next_run(), new_run_desired(&r)), (2, true));
        r.desired_state.run = 5;
        assert_eq!((r.next_run(), new_run_desired(&r)), (5, true));
    }
}
