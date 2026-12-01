# Changelog

All notable changes to matara-docker are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). All Matara components share one version number; a summary for each Matara release is in [matara-ce](https://github.com/arig-si/matara-ce/blob/main/CHANGELOG.md).

## [Unreleased]

### Changed

- **Upgrade matara-docker and the matarunner image together.** Runners are now launched with `MATARA_…` variables. Rebuild Station images built on an older matarunner image. If old and new are mixed, Station containers exit at start. (#4)

## [0.2.0] - 2026-12-01

Changes up to this version are not listed here.
