//! One pass: read Docker, then Matara, `decide`, act.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use time::OffsetDateTime;

use crate::cache;
use crate::config::Config;
use crate::decide::{
    FloorView, FromDocker, FromMatara, Item, Plan, Step, decide, due, new_run_desired,
};
use crate::model::{Image, Report, Spec};
use crate::ports::{Clock, Docker, LaunchError, Matara, Pull};
use crate::spec;

/// A pull that failed is tried again after this long; until then the image stays missing for the same reason.
pub const PULL_RETRY: Duration = Duration::from_secs(60);

pub struct Supervisor<M, D, C> {
    pub config: Config,
    pub matara: M,
    pub docker: D,
    pub clock: C,
    /// Pulls that failed lately: when, and why.
    pulls: BTreeMap<String, (OffsetDateTime, String)>,
}

impl<M: Matara, D: Docker, C: Clock> Supervisor<M, D, C> {
    pub fn new(config: Config, matara: M, docker: D, clock: C) -> Self {
        Supervisor {
            config,
            matara,
            docker,
            clock,
            pulls: BTreeMap::new(),
        }
    }

    pub async fn pass(&mut self) {
        // Docker first, then Matara: what a runner did (it exited) is then judged against a `wanted` read after
        // it, so a runner that finishes on a cancel is cleaned up, not counted as a crash.
        let from_docker = self.docker.seen().await;
        if let Err(error) = &from_docker {
            tracing::warn!(%error, "cannot read Docker; this pass will only read Matara");
        }
        let from_matara = self.gather_matara().await;
        let Ok(mut from_docker) = from_docker else {
            return;
        };

        let now = self.clock.now();
        for image in needed_images(&from_matara, &from_docker, now) {
            let state = self.image(&image, now).await;
            from_docker.images.insert(image, state);
        }
        for plan in decide(&from_matara, &from_docker, now) {
            self.act(plan).await;
        }
        if !from_docker.payload_caches.is_empty()
            && let Ok(Some(donor)) = self.docker.image(&self.config.runner_image).await
        {
            let current = cache::volume_name(&self.config.instance, &donor.id);
            self.docker
                .collect_payload_caches(from_docker.payload_caches, &current)
                .await;
        }
    }

    async fn gather_matara(&self) -> FromMatara {
        let token = &self.config.runtime_token;
        let floors = match self.matara.floors(token).await {
            Ok(floors) => floors,
            Err(error) => {
                tracing::warn!(%error, "cannot list the Floors; skipping runner reconciliation");
                return FromMatara::default();
            }
        };
        tracing::info!(floors = floors.len(), "read the Floors");
        let mut views = Vec::with_capacity(floors.len());
        for floor in floors {
            let runs = match self.matara.runs(token, &floor.id).await {
                Ok(runs) => {
                    tracing::info!(floor = %floor.id, runs = runs.len(), "read the Floor's runs");
                    Some(
                        runs.into_iter()
                            .map(|run| Item {
                                spec: spec::runner(&self.config, &floor.id, &run),
                                run,
                            })
                            .collect(),
                    )
                }
                Err(error) => {
                    tracing::warn!(floor = %floor.id, %error, "cannot read the runs list");
                    None
                }
            };
            views.push(FloorView { id: floor.id, runs });
        }
        FromMatara {
            floors: Some(views),
        }
    }

    /// Whether the image is local. A local image is used as it is, never pulled. A missing one is pulled in the
    /// background, so no pass waits on it; a failed pull is tried again after `PULL_RETRY`.
    async fn image(&mut self, name: &str, now: OffsetDateTime) -> Image {
        let inspection_error = match self.docker.image(name).await {
            Ok(Some(id)) => {
                self.docker.pull_state(name);
                self.pulls.remove(name);
                return Image::Present(id);
            }
            Ok(None) => None,
            Err(e) => Some(e),
        };
        match self.docker.pull_state(name) {
            Pull::Pulling => return Image::Missing(format!("image {name} is being pulled")),
            Pull::Done(Ok(())) => {
                return Image::Missing(format!("image {name} was pulled but is not there"));
            }
            Pull::Done(Err(e)) => {
                let why = format!("could not pull image {name}: {e}");
                tracing::warn!(image = name, error = %e, "image pull failed");
                self.pulls.insert(name.into(), (now, why));
            }
            Pull::None => {}
        }
        if let Some((at, why)) = self.pulls.get(name)
            && now - *at < PULL_RETRY
        {
            return Image::PullFailed(why.clone());
        }
        if let Some(e) = inspection_error {
            return Image::Missing(format!("cannot inspect image {name}: {e}"));
        }
        tracing::info!(image = name, "the image is not local; pulling it");
        self.docker.pull(name);
        Image::Missing(format!("image {name} is being pulled"))
    }

    async fn act(&self, plan: Plan) {
        for step in plan.steps {
            let done = match &step {
                Step::Report { item, report } => self.report(item, report).await,
                Step::Start {
                    spec,
                    crashes_if_it_fails,
                } => self.launch(spec, *crashes_if_it_fails).await,
                Step::RemoveContainer(name) => {
                    match self.docker.logs(name).await {
                        Ok(tail) => {
                            tracing::warn!(about = %plan.about, container = %name, logs = %tail, "runner logs before container removal")
                        }
                        Err(e) => {
                            tracing::warn!(about = %plan.about, container = %name, error = %e, "cannot read the logs")
                        }
                    }
                    self.docker.remove_container(name).await
                }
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

    async fn launch(&self, spec: &Spec, crashes: i64) -> Result<(), String> {
        let payload = match self.docker.prepare(spec).await {
            Ok(payload) => payload,
            Err(error) => return self.report_launch_error(spec, crashes, error).await,
        };
        self.report(
            &spec.item,
            &Report {
                run: Some(spec.generation),
                ..Report::running()
            },
        )
        .await?;

        let token = self
            .matara
            .runner_token(&self.config.runtime_token, &spec.item, spec.generation)
            .await
            .map_err(|e| LaunchError::Infrastructure(format!("cannot mint a runner token: {e}")));
        let result = match token {
            Ok(token) => self.docker.start(spec, &payload, &token).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.report_launch_error(spec, crashes, error).await,
        }
    }

    async fn report_launch_error(
        &self,
        spec: &Spec,
        crashes: i64,
        error: LaunchError,
    ) -> Result<(), String> {
        match error {
            LaunchError::Incompatible(reason) => {
                self.report(
                    &spec.item,
                    &Report::image_incompatible(spec.generation, reason.into()),
                )
                .await
            }
            LaunchError::Infrastructure(error) => {
                let report = Report {
                    run: Some(spec.generation),
                    ..Report::start_failed(&error, crashes)
                };
                self.report(&spec.item, &report).await?;
                Err(error)
            }
        }
    }

    async fn report(&self, item: &str, report: &Report) -> Result<(), String> {
        self.matara
            .report(&self.config.runtime_token, item, report)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Images of due items with no container or whose container Matara wants replaced.
fn needed_images(m: &FromMatara, d: &FromDocker, now: OffsetDateTime) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in m.floors.iter().flatten() {
        for i in f.runs.iter().flatten() {
            let has_container = d
                .containers
                .iter()
                .any(|c| c.item.as_deref() == Some(i.run.work_item_id.as_str()));
            if (!has_container || new_run_desired(&i.run)) && due(&i.run, now) {
                out.insert(i.spec.image.clone());
                out.insert(i.spec.donor_image.clone());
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
        Step::RemoveContainer(n) => format!("remove container {n}"),
        Step::RemoveVolume(n) => format!("remove volume {n}"),
    }
}
