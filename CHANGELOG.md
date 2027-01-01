# Changelog

All notable changes to OxMCP are listed here, newest first.

## [0.6.4](https://github.com/anatolykoptev/oxmcp/compare/v0.6.3...v0.6.4) (2027-01-01)


### Fixed

* **macos:** report saturated mount calls as busy ([#175](https://github.com/anatolykoptev/oxmcp/issues/175)) ([a1c0dea](https://github.com/anatolykoptev/oxmcp/commit/a1c0dea1032328b1336b17614d8c42b500092856))
* **vfs:** distinguish proven non-dispatch from unknown outcomes ([#169](https://github.com/anatolykoptev/oxmcp/issues/169)) ([27c3771](https://github.com/anatolykoptev/oxmcp/commit/27c3771d53e58cf040f8756e62df1db1f2d4a560))

## [0.6.3](https://github.com/anatolykoptev/oxmcp/compare/v0.6.2...v0.6.3) (2026-12-31)


### Fixed

* **vfs:** keep loopback requests off HTTP proxies ([#172](https://github.com/anatolykoptev/oxmcp/issues/172)) ([1e1cd00](https://github.com/anatolykoptev/oxmcp/commit/1e1cd00b9db1466ed294bb5500c7738fbc9f196f))

## [0.6.2](https://github.com/anatolykoptev/oxmcp/compare/v0.6.1...v0.6.2) (2026-12-30)


### Added

* **linux:** serve selected fields from read-only FUSE tools ([#167](https://github.com/anatolykoptev/oxmcp/issues/167)) ([c16998a](https://github.com/anatolykoptev/oxmcp/commit/c16998aa9afa5001ba0323db59366d47839ff009))

## [0.6.1](https://github.com/anatolykoptev/oxmcp/compare/v0.6.0...v0.6.1) (2026-12-30)


### Added

* **macos:** select JSON fields on mounted routes ([#166](https://github.com/anatolykoptev/oxmcp/issues/166)) ([9913ce3](https://github.com/anatolykoptev/oxmcp/commit/9913ce38b19d3f8182234e33c08e029045338e9b))


### Fixed

* **vfs:** refresh tool names on servers that send no notifications ([#164](https://github.com/anatolykoptev/oxmcp/issues/164)) ([d705e72](https://github.com/anatolykoptev/oxmcp/commit/d705e72aa862d3ad6c5b15b038dadd8e8c9dde4e))

## [0.6.0](https://github.com/anatolykoptev/oxmcp/compare/v0.5.5...v0.6.0) (2026-12-30)


### Added

* **mount:** defer uncached discovery with --lazy-start ([07d6e57](https://github.com/anatolykoptev/oxmcp/commit/07d6e57c2ba88b2dec073865b3818b9fe8a1a979))
* **vfs:** refresh tool names without rebinding existing commands ([#162](https://github.com/anatolykoptev/oxmcp/issues/162)) ([7b7dd32](https://github.com/anatolykoptev/oxmcp/commit/7b7dd32f90d98bf20bfd29c431e2f5005a869685))


### Fixed

* **ci:** use the release bot client ID ([#160](https://github.com/anatolykoptev/oxmcp/issues/160)) ([db0b572](https://github.com/anatolykoptev/oxmcp/commit/db0b5728db3126c18fd22b962d70af708d0bae23))

## [0.5.5](https://github.com/anatolykoptev/oxmcp/compare/v0.5.4...v0.5.5) (2026-12-29)


### Documentation

* **macos:** verify release archives before running OxMCP ([#157](https://github.com/anatolykoptev/oxmcp/issues/157)) ([850c9e3](https://github.com/anatolykoptev/oxmcp/commit/850c9e36f5db99ffd75ba4699971b4657d7104d2))

## [0.5.4](https://github.com/anatolykoptev/oxmcp/compare/v0.5.3...v0.5.4) (2026-12-29)


### Fixed

* **macos:** keep LaunchAgent mounts responsive during startup and unmount ([#154](https://github.com/anatolykoptev/oxmcp/issues/154)) ([98b56c0](https://github.com/anatolykoptev/oxmcp/commit/98b56c08a71dde48ef863bc40eecd02bc1aa4663))

## [0.5.3](https://github.com/anatolykoptev/oxmcp/compare/v0.5.2...v0.5.3) (2026-12-29)


### Fixed

* **vfs:** report closed connections without claiming the server exited ([#151](https://github.com/anatolykoptev/oxmcp/issues/151)) ([efecaf9](https://github.com/anatolykoptev/oxmcp/commit/efecaf91e9ed33721280193e34a8263b4de11621))

## [0.5.2](https://github.com/anatolykoptev/oxmcp/compare/v0.5.1...v0.5.2) (2026-12-29)


### Fixed

* **ci:** preview PR triage with read-only access ([#127](https://github.com/anatolykoptev/oxmcp/issues/127)) ([eb80c02](https://github.com/anatolykoptev/oxmcp/commit/eb80c02053c042fd11beaaec80d44c94b473a686))
* **ci:** refresh PR exemptions after the description grace period ([#129](https://github.com/anatolykoptev/oxmcp/issues/129)) ([2bfa39c](https://github.com/anatolykoptev/oxmcp/commit/2bfa39c23fa445876a03a70afab2e103a616e610))
* **http:** redact reflected credentials in streamed errors and data keys ([#132](https://github.com/anatolykoptev/oxmcp/issues/132)) ([b796971](https://github.com/anatolykoptev/oxmcp/commit/b7969715fdcf3ac252850da0e827005dd8f68be5))
* **macos:** invoke a mounted command through its open script ([#145](https://github.com/anatolykoptev/oxmcp/issues/145)) ([83de9a0](https://github.com/anatolykoptev/oxmcp/commit/83de9a0349857b61e253090767a4df00acaa4f53))
* **mount:** share argument parsing and label unmatched filters ([#142](https://github.com/anatolykoptev/oxmcp/issues/142)) ([afdc8ed](https://github.com/anatolykoptev/oxmcp/commit/afdc8ed43490487e59cc9bc85556bb0d3aad7523))
* **npm:** preserve repaired installs and enforce one redirect deadline ([#141](https://github.com/anatolykoptev/oxmcp/issues/141)) ([286fb72](https://github.com/anatolykoptev/oxmcp/commit/286fb72894fae36fb2dccdf2fef72acad9010d04))
* **package:** include the search CLI test and replace yanked versions ([#146](https://github.com/anatolykoptev/oxmcp/issues/146)) ([ac2c096](https://github.com/anatolykoptev/oxmcp/commit/ac2c09600ffe152e063e79e45c29262f5e4c24fb))
* **release:** compare fork contents with the published crate ([#138](https://github.com/anatolykoptev/oxmcp/issues/138)) ([2542412](https://github.com/anatolykoptev/oxmcp/commit/25424125057e40fb32e31ab5f04d4b02ba23b85b))
* **release:** identify the source commit in standalone macOS notices ([#133](https://github.com/anatolykoptev/oxmcp/issues/133)) ([d8c1d83](https://github.com/anatolykoptev/oxmcp/commit/d8c1d833c16df990f2a86c8fbaa5af6cb70e1314))
* **release:** preserve published assets and verify Linux compatibility ([#140](https://github.com/anatolykoptev/oxmcp/issues/140)) ([50ec8c8](https://github.com/anatolykoptev/oxmcp/commit/50ec8c866eb7e73ddf82346e86db587fa12ab250))
* **release:** start builds only for published releases ([#137](https://github.com/anatolykoptev/oxmcp/issues/137)) ([e6f385a](https://github.com/anatolykoptev/oxmcp/commit/e6f385ac1b9f3b7fd194924b829aab83b8837493))
* **tool:** generate reserved option dispatch from one declaration ([#143](https://github.com/anatolykoptev/oxmcp/issues/143)) ([be3d335](https://github.com/anatolykoptev/oxmcp/commit/be3d3358a4eed1abd0933b7dfa7e81b5eaba0470))
* **vfs:** keep only complete catalog listings on refresh ([#136](https://github.com/anatolykoptev/oxmcp/issues/136)) ([462bb4a](https://github.com/anatolykoptev/oxmcp/commit/462bb4a976841edbc6a194e4cc94fc73dea359c1))
* **vfs:** keep the stale catalog notice after idle stop ([#147](https://github.com/anatolykoptev/oxmcp/issues/147)) ([882e88a](https://github.com/anatolykoptev/oxmcp/commit/882e88a6159f3a29ba5f747ed43483d57b806cb8))
* **vfs:** resolve Windows token aliases against the startup snapshot ([#135](https://github.com/anatolykoptev/oxmcp/issues/135)) ([4173b92](https://github.com/anatolykoptev/oxmcp/commit/4173b929ba8817694bfafaecddd5e58f9d58bbb4))
* **vfs:** validate the negotiated version before acknowledging a session ([#131](https://github.com/anatolykoptev/oxmcp/issues/131)) ([4010081](https://github.com/anatolykoptev/oxmcp/commit/401008187ed6b23a5b58f1e91314a8487ca9bf75))
* **windows:** restrict saved tool results to the current user ([#144](https://github.com/anatolykoptev/oxmcp/issues/144)) ([ac55e0c](https://github.com/anatolykoptev/oxmcp/commit/ac55e0c1efcf09bfd6b4a4e93ec158cf08b2a942))


### Performance

* **http:** avoid parsing ordinary escaped SSE results twice ([#134](https://github.com/anatolykoptev/oxmcp/issues/134)) ([cfec270](https://github.com/anatolykoptev/oxmcp/commit/cfec27059ca06fa5eaccf5710f61e0df8cf214a2))
* **macos:** reduce helper startup for mounted commands ([#148](https://github.com/anatolykoptev/oxmcp/issues/148)) ([f41eb86](https://github.com/anatolykoptev/oxmcp/commit/f41eb861a8717d2d0dd51b761fd4f6ab71278a69))


### Documentation

* apply the OxMCP wordmark and palette to the README ([#125](https://github.com/anatolykoptev/oxmcp/issues/125)) ([c5f3f0e](https://github.com/anatolykoptev/oxmcp/commit/c5f3f0ea32b09a25629d9da6da6247f9ebe4e512))
* compare tool discovery, response sizes and cold latency ([#149](https://github.com/anatolykoptev/oxmcp/issues/149)) ([0e83e23](https://github.com/anatolykoptev/oxmcp/commit/0e83e2325c9de21286fa20b400147dc15c1148ec))
* give conduct reports a private first contact ([#130](https://github.com/anatolykoptev/oxmcp/issues/130)) ([48b4945](https://github.com/anatolykoptev/oxmcp/commit/48b4945510b06161154f33b2bcd38af2ddc8b616))
* show the mounted docs search in a terminal demo ([#123](https://github.com/anatolykoptev/oxmcp/issues/123)) ([637090a](https://github.com/anatolykoptev/oxmcp/commit/637090af1843155dad0a6739de03701031326e8b))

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
