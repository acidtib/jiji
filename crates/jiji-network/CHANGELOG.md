# Changelog

## [0.10.0](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.6...jiji-network-v0.10.0) (2026-12-13)


### Features

* **agent:** add a host agent that owns the shared proxy ([#151](https://github.com/acidtib/jiji/issues/151)) ([8e83da8](https://github.com/acidtib/jiji/commit/8e83da868af21fe0a7d2622987c1816c4da48ec0))
* **agent:** upgrade every project on a host in one step ([#153](https://github.com/acidtib/jiji/issues/153)) ([834dc33](https://github.com/acidtib/jiji/commit/834dc33f34420954e1c6e9fdc8e6c4dd0014d8e3))


### Bug Fixes

* **network:** keep bridge and container MAC addresses stable ([#152](https://github.com/acidtib/jiji/issues/152)) ([05861ca](https://github.com/acidtib/jiji/commit/05861cadc22e7531a01a5d7f856b008ac4dd1183))

## [0.9.6](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.5...jiji-network-v0.9.6) (2026-11-20)


### Bug Fixes

* **cli:** pin release build baseline and make agent upgrades self-test and roll back ([#141](https://github.com/acidtib/jiji/issues/141)) ([fa70a17](https://github.com/acidtib/jiji/commit/fa70a17dbfc4a5abbb372c12f18f68fa341a98f2))

## [0.9.5](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.4...jiji-network-v0.9.5) (2026-11-14)

## [0.9.4](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.3...jiji-network-v0.9.4) (2026-10-29)

## [0.9.3](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.2...jiji-network-v0.9.3) (2026-10-28)


### Bug Fixes

* keep each project's TCP routes in its own nftables tables ([#129](https://github.com/acidtib/jiji/issues/129)) ([0190d55](https://github.com/acidtib/jiji/commit/0190d5559a9bd84034dbec051492a26a224e20d4))
* never replace a newer shared jiji-proxy ([#128](https://github.com/acidtib/jiji/issues/128)) ([597ad3a](https://github.com/acidtib/jiji/commit/597ad3abae0af1c3313a6f7b473c5a508f8528a2))

## [0.9.2](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.1...jiji-network-v0.9.2) (2026-10-27)

## [0.9.1](https://github.com/acidtib/jiji/compare/jiji-network-v0.9.0...jiji-network-v0.9.1) (2026-10-19)

## [0.9.0](https://github.com/acidtib/jiji/compare/jiji-network-v0.8.2...jiji-network-v0.9.0) (2026-08-15)


### Features

* implement network_mode: host, reject network_mode: none ([#97](https://github.com/acidtib/jiji/issues/97)) ([75f34c7](https://github.com/acidtib/jiji/commit/75f34c725411d5f4509e2461f479148870ed97e4))

## [0.8.2](https://github.com/acidtib/jiji/compare/jiji-network-v0.8.1...jiji-network-v0.8.2) (2026-08-13)

## [0.8.1](https://github.com/acidtib/jiji/compare/jiji-network-v0.8.0...jiji-network-v0.8.1) (2026-08-10)

## [0.8.0](https://github.com/acidtib/jiji/compare/jiji-network-v0.7.0...jiji-network-v0.8.0) (2026-08-09)


### Features

* infer builder, registry, and network defaults ([#85](https://github.com/acidtib/jiji/issues/85)) ([e089f46](https://github.com/acidtib/jiji/commit/e089f46b31d7fb1ec9088f086b6633eafafe3eab))

## [0.7.0](https://github.com/acidtib/jiji/compare/jiji-network-v0.6.0...jiji-network-v0.7.0) (2026-08-09)


### Features

* add scheduled service cron jobs ([#82](https://github.com/acidtib/jiji/issues/82)) ([bb9e771](https://github.com/acidtib/jiji/commit/bb9e771e6710b7c2537ba96276ab3feb719e44f8))

## [0.6.0](https://github.com/acidtib/jiji/compare/jiji-network-v0.5.0...jiji-network-v0.6.0) (2026-08-08)


### Features

* rewrite jiji in Rust with agent-based control plane ([#66](https://github.com/acidtib/jiji/issues/66)) ([f7a1984](https://github.com/acidtib/jiji/commit/f7a19848954c3a3e6e33f154d9a3abc870ceb2ce))


### Bug Fixes

* **release:** stop release-please version-bump loop ([#72](https://github.com/acidtib/jiji/issues/72)) ([7974111](https://github.com/acidtib/jiji/commit/797411143673e9668e93d1d3c0b837b241ded35b))

## [0.5.0](https://github.com/acidtib/jiji/compare/jiji-network-v0.4.9...jiji-network-v0.5.0) (2026-08-08)


### Features

* rewrite jiji in Rust with agent-based control plane ([#66](https://github.com/acidtib/jiji/issues/66)) ([f7a1984](https://github.com/acidtib/jiji/commit/f7a19848954c3a3e6e33f154d9a3abc870ceb2ce))
