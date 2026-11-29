//! One pass: read Docker, then Matara, `decide`, act.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use time::OffsetDateTime;

use crate::config::Config;
use crate::decide::{
    FloorView, FromDocker, FromMatara, Item, Plan, Step, decide, due, new_run_wanted,
};
use crate::model::{Image, Report, Run, Secret};
use crate::ports::{Clock, Docker, Error, Matara, Pull, Store};
use crate::setup::Setup;
use crate::spec;

/// A pull that failed is tried again after this long; until then the image stays missing for the same reason.
pub const PULL_RETRY: Duration = Duration::from_secs(60);

pub struct Supervisor<M, D, C, S> {
    pub config: Config,
    pub matara: M,
    pub docker: D,
    pub clock: C,
    pub store: S,
    setup: Setup,
    /// Pulls that failed lately: when, and why.
    pulls: BTreeMap<String, (OffsetDateTime, String)>,
}

impl<M: Matara, D: Docker, C: Clock, S: Store> Supervisor<M, D, C, S> {
    pub fn new(config: Config, matara: M, docker: D, clock: C, store: S) -> Self {
        Supervisor {
            config,
            matara,
            docker,
            clock,
            store,
            setup: Setup::default(),
            pulls: BTreeMap::new(),
        }
    }

    pub async fn pass(&mut self) {
        // Docker first, then Matara: what a runner did (it exited) is then judged against a `wanted` read after
        // it, so a runner that finishes on a cancel is cleaned up, not counted as a crash.
        let mut from_docker = match self.docker.seen().await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "cannot read Docker; nothing is done this pass");
                return;
            }
        };
        let (from_matara, runs_token) = self.gather_matara().await;
        let now = self.clock.now();
        for image in needed_images(&from_matara, &from_docker, now) {
            let state = self.image(&image, now).await;
            from_docker.images.insert(image, state);
        }
        for plan in decide(&from_matara, &from_docker, now) {
            self.act(plan, runs_token.as_ref()).await;
        }
    }

    async fn gather_matara(&mut self) -> (FromMatara, Option<Secret>) {
        let c = &self.config;
        let now = self.clock.now();
        // matara-docker's own identity lists the Floors; the admin token only until the first grant made it.
        let lister = self
            .setup
            .runs_token(&self.store)
            .unwrap_or_else(|| c.admin_token.clone());
        let floors = match self.matara.floors(&lister).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "cannot list the Floors; nothing is done this pass");
                if e == Error::Unauthorized {
                    self.setup.runs_token_refused(&self.store);
                }
                return (FromMatara::default(), None);
            }
        };
        let mut views = Vec::new();
        let mut runs_token = None;
        for f in floors {
            let mut view = FloorView {
                id: f.id.clone(),
                floor_services: None,
                runs: None,
            };
            let id = self
                .setup
                .floor(
                    &self.matara,
                    &self.store,
                    &c.admin_token,
                    &c.instance,
                    &f.id,
                    now,
                )
                .await;
            match id {
                Err(e) => {
                    tracing::warn!(floor = %f.id, error = %e, "cannot set up the Floor's identities")
                }
                Ok(id) => {
                    view.floor_services = Some(spec::floor_services(c, &f, &id.floor_services));
                    match self.matara.runs(&id.runs, &f.id).await {
                        Ok(runs) => view.runs = Some(self.items(&id.runs, &f.id, runs).await),
                        Err(e) => {
                            tracing::warn!(floor = %f.id, error = %e, "cannot read the runs list");
                            if e == Error::Unauthorized {
                                self.setup.runs_token_refused(&self.store);
                            }
                        }
                    }
                    runs_token = Some(id.runs);
                }
            }
            views.push(view);
        }
        (
            FromMatara {
                floors: Some(views),
            },
            runs_token,
        )
    }

    /// The runs with their runner specs. A Revision is read only for items wanted running; an item whose
    /// Revision cannot be read gets no spec this pass, so it is not started.
    async fn items(&self, token: &Secret, floor: &str, runs: Vec<Run>) -> Vec<Item> {
        let mut images: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut items = Vec::new();
        for run in runs {
            let rev = run.floor_revision_id.clone();
            if run.wanted.value == "running" && !images.contains_key(&rev) {
                let image = match self.matara.runtime(token, &rev).await {
                    Ok(rt) => Some(spec::runner_image(&self.config, &rt)),
                    Err(e) => {
                        tracing::warn!(revision = %rev, error = %e, "cannot read the Revision");
                        None
                    }
                };
                images.insert(rev.clone(), image);
            }
            let image = images.get(&rev).cloned().flatten();
            let spec = image.map(|i| spec::runner(&self.config, floor, &run, &i));
            items.push(Item { run, spec });
        }
        items
    }

    /// Whether the image is local. A local image is used as it is, never pulled. A missing one is pulled in the
    /// background, so no pass waits on it; a failed pull is tried again after `PULL_RETRY`.
    async fn image(&mut self, name: &str, now: OffsetDateTime) -> Image {
        match self.docker.image(name).await {
            Ok(Some(id)) => {
                self.pulls.remove(name);
                return Image::Present(id);
            }
            Ok(None) => {}
            Err(e) => return Image::Missing(format!("cannot inspect image {name}: {e}")),
        }
        match self.docker.pull_state(name) {
            Pull::Pulling => return Image::Missing(format!("image {name} is being pulled")),
            Pull::Done(Ok(())) => {
                return Image::Missing(format!("image {name} was pulled but is not there"));
            }
            Pull::Done(Err(e)) => {
                let why = format!(
                    "image {name} is not in the local Docker daemon and could not be pulled: {e}"
                );
                tracing::warn!(image = name, reason = %why, "image missing");
                self.pulls.insert(name.into(), (now, why));
            }
            Pull::None => {}
        }
        if let Some((at, why)) = self.pulls.get(name)
            && now - *at < PULL_RETRY
        {
            return Image::Missing(why.clone());
        }
        tracing::info!(image = name, "the image is not local; pulling it");
        self.docker.pull(name);
        Image::Missing(format!("image {name} is being pulled"))
    }

    async fn act(&mut self, plan: Plan, runs_token: Option<&Secret>) {
        for step in plan.steps {
            let done = match &step {
                Step::Report { item, report } => self.report(runs_token, item, report).await,
                Step::Start {
                    spec,
                    crashes_if_it_fails,
                } => match self.docker.start(spec).await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        if let (Some(n), Some(item)) = (crashes_if_it_fails, &spec.item) {
                            let why = format!("the runner container could not be started: {e}");
                            let rep = Report::crashed(why.chars().take(2000).collect(), *n);
                            if let Err(r) = self.report(runs_token, item, &rep).await {
                                tracing::warn!(about = %plan.about, error = %r, "cannot report the failed start");
                            }
                        }
                        Err(e)
                    }
                },
                Step::Unpause(name) => {
                    let done = self.docker.unpause(name).await;
                    if done.is_ok() {
                        tracing::warn!(about = %plan.about, container = %name, "floor-services was paused, though matara-docker never pauses it: unpaused it");
                    }
                    done
                }
                Step::KeepLogs(name) => {
                    match self.docker.logs(name).await {
                        Ok(tail) => {
                            tracing::warn!(about = %plan.about, container = %name, logs = %tail, "its last lines, before it is removed")
                        }
                        Err(e) => {
                            tracing::warn!(about = %plan.about, container = %name, error = %e, "cannot read the logs")
                        }
                    }
                    continue;
                }
                Step::RemoveContainer(name) => self.docker.remove_container(name).await,
                Step::RemoveVolume(name) => self.docker.remove_volume(name).await,
            };
            match done {
                Ok(()) => tracing::info!(about = %plan.about, step = %describe(&step), "done"),
                Err(e) => {
                    tracing::warn!(about = %plan.about, step = %describe(&step), error = %e, "failed; the rest waits for the next pass");
                    return;
                }
            }
        }
    }

    async fn report(
        &self,
        token: Option<&Secret>,
        item: &str,
        report: &Report,
    ) -> Result<(), String> {
        match token {
            None => Err("no runs token".to_owned()),
            Some(t) => self
                .matara
                .report(t, item, report)
                .await
                .map_err(|e| e.to_string()),
        }
    }
}

/// The images a start could need this pass: floor-services', and the runner images of due items with no
/// container or whose container Matara wants replaced. Asked of Docker only for these, so an image is pulled only
/// when something would start from it.
fn needed_images(m: &FromMatara, d: &FromDocker, now: OffsetDateTime) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in m.floors.iter().flatten() {
        out.extend(f.floor_services.as_ref().map(|s| s.image.clone()));
        for i in f.runs.iter().flatten() {
            let has_container = d
                .containers
                .iter()
                .any(|c| c.item.as_deref() == Some(i.run.work_item_id.as_str()));
            if (!has_container || new_run_wanted(&i.run)) && due(&i.run, now) {
                out.extend(i.spec.as_ref().map(|s| s.image.clone()));
            }
        }
    }
    out
}

/// A step for the log: never a secret.
fn describe(s: &Step) -> String {
    match s {
        Step::Report { report, .. } => {
            let mut d = format!("report {}", report.value);
            if let Some(w) = &report.waiting_for {
                d += &format!(" for {w}");
            }
            if let Some(n) = report.run {
                d += &format!(" run {n}");
            }
            if let Some(n) = report.crashes {
                d += &format!(" crashes {n}");
            }
            d
        }
        Step::Start { spec, .. } => {
            format!(
                "start {} from {} ({})",
                spec.name, spec.image, spec.image_id
            )
        }
        Step::KeepLogs(n) => format!("keep the logs of {n}"),
        Step::Unpause(n) => format!("unpause {n}"),
        Step::RemoveContainer(n) => format!("remove container {n}"),
        Step::RemoveVolume(n) => format!("remove volume {n}"),
    }
}
