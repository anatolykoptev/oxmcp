# Changelog

All notable changes to OxMCP are listed here, newest first.

## [0.5.1](https://github.com/anatolykoptev/oxmcp/compare/v0.5.0...v0.5.1) (2026-12-28)


### Fixed

* **vfs:** recheck tool definitions before mounted and local calls ([#122](https://github.com/anatolykoptev/oxmcp/issues/122)) ([067d906](https://github.com/anatolykoptev/oxmcp/commit/067d906647f242533d1cbfa6caedec936404fcf4))


### Documentation

* show OxMCP folder discovery, measured savings and release downloads ([#120](https://github.com/anatolykoptev/oxmcp/issues/120)) ([c279ad0](https://github.com/anatolykoptev/oxmcp/commit/c279ad0c122f29d7d69d3c6f4855fbf926e00780))

## [0.5.0](https://github.com/anatolykoptev/oxmcp/compare/v0.4.7...v0.5.0) (2026-12-26)


### Added

* reuse mounted tools and start independent servers progressively ([#118](https://github.com/anatolykoptev/oxmcp/issues/118)) ([61f8919](https://github.com/anatolykoptev/oxmcp/commit/61f8919d705a59874f75da71de92e3fea90aff3f))

## [0.4.7](https://github.com/anatolykoptev/oxmcp/compare/v0.4.6...v0.4.7) (2026-12-19)


### Fixed

* **packaging:** version the NFS server changes for registry publication ([#108](https://github.com/anatolykoptev/oxmcp/issues/108)) ([fd4dcde](https://github.com/anatolykoptev/oxmcp/commit/fd4dcde922941a7037280c5364a1a5fb8cf29d2b))

## [0.4.6](https://github.com/anatolykoptev/oxmcp/compare/v0.4.5...v0.4.6) (2026-12-19)


### Added

* **macos:** allow explicit users and groups on a shared mount ([#90](https://github.com/anatolykoptev/oxmcp/issues/90)) ([f4ea888](https://github.com/anatolykoptev/oxmcp/commit/f4ea888b444c730aa4287c80b28d43bd0d3552a5))
* reuse connections, serve local tools on macOS and search saved results ([#107](https://github.com/anatolykoptev/oxmcp/issues/107)) ([bdebb93](https://github.com/anatolykoptev/oxmcp/commit/bdebb93776dde82c71fd60394c2fabadc36bc943))
* **vfs:** bind cached catalogs to bearer credentials on Unix ([#101](https://github.com/anatolykoptev/oxmcp/issues/101)) ([dd3678e](https://github.com/anatolykoptev/oxmcp/commit/dd3678e59f33c7845e7f7993aa7816ab8bf6e3bc))
* **vfs:** recover failed startup discovery without remounting ([#103](https://github.com/anatolykoptev/oxmcp/issues/103)) ([afbf205](https://github.com/anatolykoptev/oxmcp/commit/afbf205b0326c837d88bf004a72347d79c91f841))
* **vfs:** stop idle stdio servers with --idle-timeout ([#100](https://github.com/anatolykoptev/oxmcp/issues/100)) ([3352fa2](https://github.com/anatolykoptev/oxmcp/commit/3352fa2eaf094f66451ae80e49ebd9a778d39d6a))

## [0.4.5](https://github.com/anatolykoptev/oxmcp/compare/v0.4.4...v0.4.5) (2026-12-18)


### Fixed

* **defer:** preserve termination errors when the relay fails ([#99](https://github.com/anatolykoptev/oxmcp/issues/99)) ([1748a6a](https://github.com/anatolykoptev/oxmcp/commit/1748a6ac1151e00b3c284b4a2e8be1051535f421))

## [0.4.4](https://github.com/anatolykoptev/oxmcp/compare/v0.4.3...v0.4.4) (2026-12-16)


### Added

* **ioctl:** save image and audio blocks to files and print text-only tool errors as text ([#29](https://github.com/anatolykoptev/oxmcp/issues/29)) ([#91](https://github.com/anatolykoptev/oxmcp/issues/91)) ([22ffe7e](https://github.com/anatolykoptev/oxmcp/commit/22ffe7e976a5b7c7550a79f76d0e382080c1f945))
* serve reviewed stdio instructions on demand ([#97](https://github.com/anatolykoptev/oxmcp/issues/97)) ([d0878e0](https://github.com/anatolykoptev/oxmcp/commit/d0878e07630f266d1baec8417aa4971380ffb175))
* **vfs:** check cached catalogs after the first connection ([#94](https://github.com/anatolykoptev/oxmcp/issues/94)) ([bd39d42](https://github.com/anatolykoptev/oxmcp/commit/bd39d42247c6d4d7129f1c2b310ed12a5bc975fd))

## [0.4.3](https://github.com/anatolykoptev/oxmcp/compare/v0.4.2...v0.4.3) (2026-12-16)


### Added

* **oxmcp:** preview Claude Code server definitions without starting them ([#93](https://github.com/anatolykoptev/oxmcp/issues/93)) ([a4d6e5a](https://github.com/anatolykoptev/oxmcp/commit/a4d6e5a935436c36ad37dd3a79325b01fc2a61db))
* **vfs:** a supervisor that starts a server on demand ([#27](https://github.com/anatolykoptev/oxmcp/issues/27)) ([#84](https://github.com/anatolykoptev/oxmcp/issues/84)) ([c6539f8](https://github.com/anatolykoptev/oxmcp/commit/c6539f8d5adbf008771d8912c101d597e1bf8467))
* **vfs:** mount a failed server from its catalog cache ([#27](https://github.com/anatolykoptev/oxmcp/issues/27)) ([#78](https://github.com/anatolykoptev/oxmcp/issues/78)) ([872f822](https://github.com/anatolykoptev/oxmcp/commit/872f822d15cc127fb083bd9be433ae26504635a6))
* **vfs:** start cached servers on first use ([#92](https://github.com/anatolykoptev/oxmcp/issues/92)) ([73eb95d](https://github.com/anatolykoptev/oxmcp/commit/73eb95de8401f411799c9068825ab69f39e4f3e5))


### Fixed

* **vfs:** a cancelled startup is a distinct error and is not reported as a failure ([#80](https://github.com/anatolykoptev/oxmcp/issues/80)) ([#86](https://github.com/anatolykoptev/oxmcp/issues/86)) ([891013a](https://github.com/anatolykoptev/oxmcp/commit/891013afe952af0d35989546610de1c9aab26933))


### Changed

* **mcp:** one page-admission function for live and replayed listings; record a page without a second copy ([#63](https://github.com/anatolykoptev/oxmcp/issues/63)) ([#85](https://github.com/anatolykoptev/oxmcp/issues/85)) ([b5ff1ef](https://github.com/anatolykoptev/oxmcp/commit/b5ff1ef9c2c5c17ad6bcacb1c7190d3d640e9c17))
* **tool:** define the reserved local options once ([#67](https://github.com/anatolykoptev/oxmcp/issues/67)) ([40f7c29](https://github.com/anatolykoptev/oxmcp/commit/40f7c29cf73c2d1e3851af24ec9234f885bfbff2))

## [0.4.2](https://github.com/anatolykoptev/oxmcp/compare/v0.4.1...v0.4.2) (2026-12-11)


### Added

* **registries:** crates.io + npm packages and Trusted Publishing on release ([#74](https://github.com/anatolykoptev/oxmcp/issues/74)) ([2b1680a](https://github.com/anatolykoptev/oxmcp/commit/2b1680a8e8983ce41be1582d1b77a96b54c59492))
* **vfs:** a file store for catalog recordings ([#27](https://github.com/anatolykoptev/oxmcp/issues/27)) ([#64](https://github.com/anatolykoptev/oxmcp/issues/64)) ([9230d52](https://github.com/anatolykoptev/oxmcp/commit/9230d521665db1c1c669e0cabb06142878b78fbf))
* **vfs:** drop the repeated options block from tool help and mark read-only and destructive tools ([#60](https://github.com/anatolykoptev/oxmcp/issues/60)) ([f34a261](https://github.com/anatolykoptev/oxmcp/commit/f34a261b2f1037b999747a785cadf5c093274579))


### Fixed

* **search:** accept two-field catalog rows from an older host ([#69](https://github.com/anatolykoptev/oxmcp/issues/69)) ([da18cbd](https://github.com/anatolykoptev/oxmcp/commit/da18cbdf1045d11cc1c346fadf8a6b4c16900f08))
* **vfs:** compare --request-timeout with its cap before rounding; pin help and docs to the timeout constants ([#70](https://github.com/anatolykoptev/oxmcp/issues/70)) ([e8bfdbc](https://github.com/anatolykoptev/oxmcp/commit/e8bfdbc7d08b165c49afdfd94719ee7cf16bb8d9))
* **vfs:** refund the catalog budget a failed server discovery charged ([#72](https://github.com/anatolykoptev/oxmcp/issues/72)) ([d4c3a53](https://github.com/anatolykoptev/oxmcp/commit/d4c3a53fa9357ee720edcce280d1a1966a3e13d0))


### Changed

* **vfs:** build the catalog through a recordable source ([#27](https://github.com/anatolykoptev/oxmcp/issues/27)) ([#62](https://github.com/anatolykoptev/oxmcp/issues/62)) ([d7e1425](https://github.com/anatolykoptev/oxmcp/commit/d7e142513b8157223259b74a239d7de21be763d5))


### Documentation

* **platform:** link the Linux and Security guides by repository URL ([#68](https://github.com/anatolykoptev/oxmcp/issues/68)) ([08b0996](https://github.com/anatolykoptev/oxmcp/commit/08b0996842ff8812bbbe71213d46bfb87534d5f1))
* **readme:** document the tool options --pretty and --spill ([#66](https://github.com/anatolykoptev/oxmcp/issues/66)) ([f2d07f5](https://github.com/anatolykoptev/oxmcp/commit/f2d07f55228bff1b638a8276d9624bfa42e97cee))
* **readme:** show the brew trust step for the untrusted tap ([#65](https://github.com/anatolykoptev/oxmcp/issues/65)) ([0b66a02](https://github.com/anatolykoptev/oxmcp/commit/0b66a023d1dfbd335a1c67bd3f129d9e7e27068a))
* **security:** token charset, denial reason rule, policy input cap ([#71](https://github.com/anatolykoptev/oxmcp/issues/71)) ([05d76f5](https://github.com/anatolykoptev/oxmcp/commit/05d76f529c694380b5927bb3c7d8bbb44adf9fe0))

## [0.4.1](https://github.com/anatolykoptev/oxmcp/compare/v0.4.0...v0.4.1) (2026-12-10)


### Added

* **ioctl:** save a result larger than 16 KiB to a file and print its path and head ([#52](https://github.com/anatolykoptev/oxmcp/issues/52)) ([80f9afc](https://github.com/anatolykoptev/oxmcp/commit/80f9afcb29409dfde2fbf5fbe82edf1ba2a5ad7b))
* **search:** rank multi-word matches and print a one-line description ([#51](https://github.com/anatolykoptev/oxmcp/issues/51)) ([5ac8b33](https://github.com/anatolykoptev/oxmcp/commit/5ac8b33966921232bb301151bba03c9cb45d102a))


### Fixed

* **vfs:** keep the mount up when a server fails to start ([#44](https://github.com/anatolykoptev/oxmcp/issues/44)) ([8ef45e6](https://github.com/anatolykoptev/oxmcp/commit/8ef45e6d3b6ef2fc2bda3445cec586cad217e957))
* **vfs:** mount a server that answers an older protocol version ([#47](https://github.com/anatolykoptev/oxmcp/issues/47)) ([e56df79](https://github.com/anatolykoptev/oxmcp/commit/e56df79bc1afa7c6f8c28ff17ca483dea5cb1461))


### Changed

* answer every filesystem call from one catalog snapshot ([#12](https://github.com/anatolykoptev/oxmcp/issues/12)) ([0debd6e](https://github.com/anatolykoptev/oxmcp/commit/0debd6e833485755cd4b19f31754f45d2075291f))


### Documentation

* public repo standard and contributing rules ([#15](https://github.com/anatolykoptev/oxmcp/issues/15)) ([74b2735](https://github.com/anatolykoptev/oxmcp/commit/74b27356a5f2ff07cd412b2032a48a4c23509796))
* rewrite the README around the demo, the token measurement and the roadmap ([#42](https://github.com/anatolykoptev/oxmcp/issues/42)) ([7199abb](https://github.com/anatolykoptev/oxmcp/commit/7199abbd246c563bd2807199ef08cb356e6a6546))

## [0.4.0](https://github.com/anatolykoptev/oxmcp/compare/v0.3.2...v0.4.0) (2026-12-09)


### ⚠ BREAKING CHANGES

* one oxmcp binary, rename to OxMCP, attribute upstreams ([#9](https://github.com/anatolykoptev/oxmcp/issues/9))

### Added

* unify timeout and filter flags; keep --tool-timeout and --exclude-tool as deprecated aliases ([#7](https://github.com/anatolykoptev/oxmcp/issues/7)) ([0f88db2](https://github.com/anatolykoptev/oxmcp/commit/0f88db2abdc1c4519322c67b0ad35fc1cb920735))


### Fixed

* recover the HTTP session after a server restart without replaying a call ([#11](https://github.com/anatolykoptev/oxmcp/issues/11)) ([891da40](https://github.com/anatolykoptev/oxmcp/commit/891da40bdc483e10de8ca587e2b72556eccca94f))


### Changed

* one oxmcp binary, rename to OxMCP, attribute upstreams ([#9](https://github.com/anatolykoptev/oxmcp/issues/9)) ([36422a7](https://github.com/anatolykoptev/oxmcp/commit/36422a75699d68491a41af9534fb5f5c727d6cd1))
