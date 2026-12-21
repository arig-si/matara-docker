# Changelog

All notable changes to matara-docker are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). All Matara components share one version number; a summary for each Matara release is in [matara-ce](https://github.com/arig-si/matara-ce/blob/main/CHANGELOG.md).

## [Unreleased]

### Added

- Publish an image for every commit on main (#8)

### Changed

- Read each Run's Station name and Revision image from the Station and Revision, which Matara's Run list no longer repeats (#16)
- **Upgrade matara-docker together with Matara.** It calls Matara's Runtime API under `/runtime/v1`, which older versions of Matara do not serve. (#12)
- Read the Run's state and desired state, and report to PUT /items/{id}/run/state (#11)
- Say user instead of person in CONTRIBUTING and code comments, following Matara's rename (#9)

### Fixed

- A retry made before matara-docker sees that the runner container has exited is no longer counted as a crash, so the new run starts without a crash backoff.

## [0.3.0] - 2026-12-01

### Changed

- **Upgrade matara-docker and the matarunner image together.** Runners are now launched with `MATARA_…` variables. If old and new are mixed, Station containers exit at start. (#4)
- **Station images no longer need the runner inside them.** matara-docker copies the runner and its harness adapters from the installed matarunner image into a volume, mounts it read-only at `/opt/matara` in every Station container and starts the runner itself. The image's ENTRYPOINT and CMD do not run, and volumes cover the image's files at `/home/matarunner` and `/work`, so put initialization and service startup in the Station setup script. Images built on an older matarunner image keep working. Unused payload volumes from earlier matarunner versions are removed automatically. Ship matara-docker and matarunner from the same release. (#6)

## [0.2.0] - 2026-12-01

Changes up to this version are not listed here.
