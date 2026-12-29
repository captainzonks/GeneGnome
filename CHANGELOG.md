# Changelog

<!--
==============================================================================
CHANGELOG.md - Release history
==============================================================================
Description: Notable changes in each release, newest first
Author: Matt Barham
Created: 2026-09-27
Modified: 2026-12-29
Version: 1.9.4
==============================================================================
Document Type: Changelog
Audience: Operator, Module Developer
Status: Active (living document)
==============================================================================
-->

All notable changes to this project are documented here. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/), and versions
follow [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html). What
counts as a breaking change for a Spoke module is defined in the Spoke hub's
ADR-029.

## [1.9.4] - 2026-12-29

### Fixed

- Replace yanked serde 1.0.229 with 1.0.230 (#88)

### Changed

- Build with Rust 1.101.0 (was 1.100.0) and update the crates in all three lockfiles (#89)

## [1.9.3] - 2026-12-07

### Security

- Updated `serde_json` to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650.

### Changed

- Redis 8.12.1 (was 8.12.0).

## [1.9.2] - 2026-12-05

### Fixed

- Release worker memory after each job and run one at a time (#83)

## [1.9.1] - 2026-12-04

### Fixed

- Keep the dashboard open after downloading (#81)

## [1.9.0] - 2026-12-03

### Added

- Add a variant review page with sourced cards (#78)

### Fixed

- Replace the yanked pin-project-lite 0.2.18 (#79)

## [1.8.3] - 2026-12-01

### Fixed

- Show the user's own counts and label panel stats as panel stats (#76)

## [1.8.2] - 2026-12-01

### Fixed

- Label Ti/Tv as a property of the reference panel (#74)

## [1.8.1] - 2026-12-01

### Fixed

- Add Arch Linux bgzip install hints and a bzip2 warning (#71)

## [1.8.0] - 2026-11-30

### Added

- Reject input that is not on GRCh37 (#66)

### Fixed

- Update yanked sha2 0.11.2 to 0.11.3 (#67)

## [1.7.0] - 2026-11-26

### Added

- Add a demo that runs on synthetic data from a clone (#63)

### Fixed

- Report completed jobs correctly on the completion page (#64)

## [1.6.0] - 2026-11-26

### Fixed

- Merge genotyped calls correctly and keep missing calls missing (#61)

### Changed

- `dosage` is now empty (null) in Parquet and SQLite output, and VCF shows
  `.|.:.:.`, where a sample has no usable call; its source is `Missing`.
- Results produced by earlier releases show wrong values for some of the
  user's variants. Submit the job again to regenerate them.

## [1.5.8] - 2026-11-26

### Fixed

- Create the whole schema on a fresh install (#55)
- Carry uploaded polygenic scores into results (#57)
- Wipe inputs after jobs and harden job endpoints (#58)

## [1.5.7] - 2026-11-25

### Changed

- Maintenance only; no user-visible changes.

## [1.5.6] - 2026-11-16

### Changed

- Maintenance only; no user-visible changes.

## [1.5.5] - 2026-10-26

### Fixed

- Restart genetics-frontend unless stopped (#49)

## [1.5.4] - 2026-10-24

### Fixed

- Build DATABASE_URL from the app-role secret file (#47)

## [1.5.3] - 2026-10-20

### Changed

- Maintenance only; no user-visible changes.

## [1.5.2] - 2026-10-02

### Changed

- Maintenance only; no user-visible changes.

## [1.5.1] - 2026-09-27

### Fixed

- Report the release version instead of a hardcoded v1.0.0 (#40)

## [1.5.0] - 2026-09-27

### Baseline

- First versioned release (hub ADR-029). Earlier history is in the git log.
