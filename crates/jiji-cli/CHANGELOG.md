# Changelog

## [0.15.1](https://github.com/acidtib/jiji/compare/v0.15.0...v0.15.1) (2026-12-14)


### Bug Fixes

* **cli:** surface network preflight conflict errors and suggest free CIDRs ([#157](https://github.com/acidtib/jiji/issues/157)) ([fdb0390](https://github.com/acidtib/jiji/commit/fdb0390a2dd10ebbb8e2da87afe35a8228c2462a))

## [0.15.0](https://github.com/acidtib/jiji/compare/v0.14.1...v0.15.0) (2026-12-13)


### Features

* **agent:** add a host agent that owns the shared proxy ([#151](https://github.com/acidtib/jiji/issues/151)) ([8e83da8](https://github.com/acidtib/jiji/commit/8e83da868af21fe0a7d2622987c1816c4da48ec0))
* **agent:** upgrade every project on a host in one step ([#153](https://github.com/acidtib/jiji/issues/153)) ([834dc33](https://github.com/acidtib/jiji/commit/834dc33f34420954e1c6e9fdc8e6c4dd0014d8e3))
* **cli:** resolve ALL_CAPS proxy hosts from secrets ([#147](https://github.com/acidtib/jiji/issues/147)) ([362020b](https://github.com/acidtib/jiji/commit/362020b856022e21c30b9e55d6c26174b62f21d4))


### Bug Fixes

* **agent:** harden host agent locking, ingress, diagnostics, and restart safety ([#154](https://github.com/acidtib/jiji/issues/154)) ([3d75dc2](https://github.com/acidtib/jiji/commit/3d75dc2451881d33ecb6be9e1649a7d7217283e2))
* **cli:** keep the shared proxy while another project's agent remains ([#150](https://github.com/acidtib/jiji/issues/150)) ([b604f8b](https://github.com/acidtib/jiji/commit/b604f8b73eb3e05ad5ba5d89e047dcc71c2a7c2f))
* **cli:** run healthcheck for services without a proxy route ([#156](https://github.com/acidtib/jiji/issues/156)) ([9685032](https://github.com/acidtib/jiji/commit/96850322060c30d4c6e737aa3048b62a5dd1e597))
* **network:** keep bridge and container MAC addresses stable ([#152](https://github.com/acidtib/jiji/issues/152)) ([05861ca](https://github.com/acidtib/jiji/commit/05861cadc22e7531a01a5d7f856b008ac4dd1183))

## [0.14.1](https://github.com/acidtib/jiji/compare/v0.14.0...v0.14.1) (2026-11-20)


### Bug Fixes

* **agent:** stop shared jiji-proxy recreate loops and restore routes after recreation ([#142](https://github.com/acidtib/jiji/issues/142)) ([52facd6](https://github.com/acidtib/jiji/commit/52facd689cbbc5cfe026a488e7dcc5167e12f3b6))
* **cli:** pin release build baseline and make agent upgrades self-test and roll back ([#141](https://github.com/acidtib/jiji/issues/141)) ([fa70a17](https://github.com/acidtib/jiji/commit/fa70a17dbfc4a5abbb372c12f18f68fa341a98f2))

## [0.14.0](https://github.com/acidtib/jiji/compare/v0.13.0...v0.14.0) (2026-11-14)


### Features

* **config:** resolve secrets through a doppler adapter ([#135](https://github.com/acidtib/jiji/issues/135)) ([7b6213d](https://github.com/acidtib/jiji/commit/7b6213db1246fc02e9ead7815df8efed3acec70f))


### Bug Fixes

* **cli:** scope doppler fetches to the project root and selected work ([#137](https://github.com/acidtib/jiji/issues/137)) ([04f34c7](https://github.com/acidtib/jiji/commit/04f34c7257ff47129c515f090e7cd5bb40c96f26))

## [0.13.0](https://github.com/acidtib/jiji/compare/v0.12.2...v0.13.0) (2026-10-29)


### ⚠ BREAKING CHANGES

* **proxy:** set X-Forwarded-* from the connecting peer instead of the client ([#133](https://github.com/acidtib/jiji/issues/133))

### Bug Fixes

* **proxy:** set X-Forwarded-* from the connecting peer instead of the client ([#133](https://github.com/acidtib/jiji/issues/133)) ([76a8581](https://github.com/acidtib/jiji/commit/76a85811ca8581aa94114856f9f7ccefc8d37aae))

## [0.12.2](https://github.com/acidtib/jiji/compare/v0.12.1...v0.12.2) (2026-10-28)


### Bug Fixes

* prune images by tag so multi-tag images are not refused ([#131](https://github.com/acidtib/jiji/issues/131)) ([79950af](https://github.com/acidtib/jiji/commit/79950af67f92a467c362414f56fe4b973add44df))

## [0.12.1](https://github.com/acidtib/jiji/compare/v0.12.0...v0.12.1) (2026-10-28)


### Bug Fixes

* keep each project's TCP routes in its own nftables tables ([#129](https://github.com/acidtib/jiji/issues/129)) ([0190d55](https://github.com/acidtib/jiji/commit/0190d5559a9bd84034dbec051492a26a224e20d4))
* never replace a newer shared jiji-proxy ([#128](https://github.com/acidtib/jiji/issues/128)) ([597ad3a](https://github.com/acidtib/jiji/commit/597ad3abae0af1c3313a6f7b473c5a508f8528a2))

## [0.12.0](https://github.com/acidtib/jiji/compare/v0.11.0...v0.12.0) (2026-10-27)


### Features

* **cli:** expose deployment version to application containers ([#120](https://github.com/acidtib/jiji/issues/120)) ([76bb831](https://github.com/acidtib/jiji/commit/76bb831d6f741485cda47e0dd5aa8c08d71781e5))

## [0.11.0](https://github.com/acidtib/jiji/compare/v0.10.1...v0.11.0) (2026-10-19)


### Features

* **cli:** pull prebuilt images on every deploy ([#105](https://github.com/acidtib/jiji/issues/105)) ([9d8aff1](https://github.com/acidtib/jiji/commit/9d8aff156be0b746a4e158258115f2b9c8cdd0f4))

## [0.10.1](https://github.com/acidtib/jiji/compare/v0.10.0...v0.10.1) (2026-09-01)


### Bug Fixes

* **cli:** sweep stale cron specs after a servers: shrink ([#101](https://github.com/acidtib/jiji/issues/101)) ([fc2b4cf](https://github.com/acidtib/jiji/commit/fc2b4cf16d2a7ecec372074913d39556c2d93b2e))
* verify candidate health before trusting a recovered deploy ([#99](https://github.com/acidtib/jiji/issues/99)) ([805b507](https://github.com/acidtib/jiji/commit/805b507fe3ca1574d403e74eab662f37359f9dcb))

## [0.10.0](https://github.com/acidtib/jiji/compare/v0.9.0...v0.10.0) (2026-08-15)


### ⚠ BREAKING CHANGES

* make servers a literal deploy target list and replace replicas/placement with per-server scale ([#98](https://github.com/acidtib/jiji/issues/98))

### Features

* add mounted build secrets support ([d6ccab4](https://github.com/acidtib/jiji/commit/d6ccab4e738cf0547784df7239e0400e3efee32f))
* complete audit coverage and harden validation and distribution ([f350693](https://github.com/acidtib/jiji/commit/f350693ea8723e90b5056903b1620bed2dd42c26))
* implement network_mode: host, reject network_mode: none ([#97](https://github.com/acidtib/jiji/issues/97)) ([75f34c7](https://github.com/acidtib/jiji/commit/75f34c725411d5f4509e2461f479148870ed97e4))
* make servers a literal deploy target list and replace replicas/placement with per-server scale ([#98](https://github.com/acidtib/jiji/issues/98)) ([beba101](https://github.com/acidtib/jiji/commit/beba101b243c28edf0e4ac054999e29165a07aa2))

## [0.9.0](https://github.com/acidtib/jiji/compare/v0.8.0...v0.9.0) (2026-08-13)


### Features

* **jiji-cli:** add jiji server upgrade command ([b342d8c](https://github.com/acidtib/jiji/commit/b342d8c3f8954a2d8690b7fcf5685853ec7ac2db))
* **jiji-cli:** add jiji update command ([df2e456](https://github.com/acidtib/jiji/commit/df2e4568cfeb9b8e88028ebb7bd06d0f60f3d13a))
* **jiji-cli:** stream health-check output during a deploy wait ([c382dd5](https://github.com/acidtib/jiji/commit/c382dd5bdfaeb378801c6117900361b54f0d2d75))


### Bug Fixes

* **cli:** prune orphaned images left by a moving image tag ([62793c4](https://github.com/acidtib/jiji/commit/62793c428882c84b50909ac5228f6e6937661f54))
* **config:** default build context to project root ([409ab61](https://github.com/acidtib/jiji/commit/409ab61ead08e261ede0f9e77e16caf1606391b0))
* harden update, server upgrade, and image retention ([af5f219](https://github.com/acidtib/jiji/commit/af5f21901f04f6273b19820ad78e93ad927cb446))

## [0.8.0](https://github.com/acidtib/jiji/compare/v0.7.5...v0.8.0) (2026-08-12)


### Features

* **jiji-tui:** add live multi-endpoint progress dashboards ([c9a4aae](https://github.com/acidtib/jiji/commit/c9a4aae6fccc1574a5bfe816c37c40a56dcb47e0))

## [0.7.5](https://github.com/acidtib/jiji/compare/v0.7.4...v0.7.5) (2026-08-11)


### Bug Fixes

* **jiji-cli:** surface actionable setup hint when jiji-agent is missing during deploy ([78382b7](https://github.com/acidtib/jiji/commit/78382b713ee6c856b1fdb516271ddd39d563bd79))

## [0.7.4](https://github.com/acidtib/jiji/compare/v0.7.3...v0.7.4) (2026-08-10)


### Bug Fixes

* prevent proxy restart lock inheritance ([a98b4a4](https://github.com/acidtib/jiji/commit/a98b4a4c245a3bc5d894a4b12c398bfd2606dfe6))

## [0.7.3](https://github.com/acidtib/jiji/compare/v0.7.2...v0.7.3) (2026-08-10)

## [0.7.2](https://github.com/acidtib/jiji/compare/v0.7.1...v0.7.2) (2026-08-10)


### Bug Fixes

* **jiji-cli:** resolve server hosts from environment ([a9c2f9f](https://github.com/acidtib/jiji/commit/a9c2f9fb901444c80f967557a9c3e64e6f40569c))
* stabilize builds and proxy route updates ([4547010](https://github.com/acidtib/jiji/commit/4547010b822ac7d2be1795e5b432750f458468dc))

## [0.7.1](https://github.com/acidtib/jiji/compare/v0.7.0...v0.7.1) (2026-08-10)


### Bug Fixes

* harden server setup and static TLS deployment ([2ad8220](https://github.com/acidtib/jiji/commit/2ad8220135106579f17b488759da256a1af6c66b))
* **jiji-cli:** support Ubuntu WireGuard confinement ([2c02196](https://github.com/acidtib/jiji/commit/2c02196bf24802f32406fefb57c11bc9977171a2))

## [0.7.0](https://github.com/acidtib/jiji/compare/v0.6.0...v0.7.0) (2026-08-09)


### Features

* infer builder, registry, and network defaults ([#85](https://github.com/acidtib/jiji/issues/85)) ([e089f46](https://github.com/acidtib/jiji/commit/e089f46b31d7fb1ec9088f086b6633eafafe3eab))

## [0.6.0](https://github.com/acidtib/jiji/compare/v0.5.2...v0.6.0) (2026-08-09)


### Features

* add scheduled service cron jobs ([#82](https://github.com/acidtib/jiji/issues/82)) ([bb9e771](https://github.com/acidtib/jiji/commit/bb9e771e6710b7c2537ba96276ab3feb719e44f8))

## [0.5.2](https://github.com/acidtib/jiji/compare/v0.5.1...v0.5.2) (2026-08-08)

## [0.5.1](https://github.com/acidtib/jiji/compare/v0.5.0...v0.5.1) (2026-08-08)

## [0.5.0](https://github.com/acidtib/jiji/compare/v0.4.9...v0.5.0) (2026-08-08)


### Features

* rewrite jiji in Rust with agent-based control plane ([#66](https://github.com/acidtib/jiji/issues/66)) ([f7a1984](https://github.com/acidtib/jiji/commit/f7a19848954c3a3e6e33f154d9a3abc870ceb2ce))
