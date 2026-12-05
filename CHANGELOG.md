# Changelog

## [0.8.5](https://github.com/CCherry07/pi-rs/compare/v2.0.0...v0.8.5) (2026-12-05)


### ⚠ BREAKING CHANGES

* unify agent/session plugins and consolidate native tooling

### Features

* **acp:** add opt-in tool permission requests ([690142c](https://github.com/CCherry07/pi-rs/commit/690142c0f53a94ad899ce902f84d5e9831abfc5e))
* add bounded turn inheritance for subagent forks ([518b9b9](https://github.com/CCherry07/pi-rs/commit/518b9b95b5b7857b988986c01a6c2ab86b09099c))
* add comprehensive compaction tests and refactor session management ([b35cd1a](https://github.com/CCherry07/pi-rs/commit/b35cd1aded63f20facf71fa3be35750624250804))
* Add comprehensive tests and enhancements for UI command handling and session transfer ([f12552b](https://github.com/CCherry07/pi-rs/commit/f12552b88164554171b72fa597d5c3f5ab3c5a9e))
* add MCP and skill management to desktop settings ([5914f0c](https://github.com/CCherry07/pi-rs/commit/5914f0ce14f53655ae675240c08f1671b5cd5fa9))
* add model-backed evaluation harness and CLI ([5fd160d](https://github.com/CCherry07/pi-rs/commit/5fd160db3cd372b91f640cf54ebcac2cf03c8aa4))
* add multi-root projects with session-scoped workspaces ([8ccec73](https://github.com/CCherry07/pi-rs/commit/8ccec73fc8b24a1b38f3701d20af8dd398f2c2a3))
* add pi-utils as a dependency in multiple packages ([d603b58](https://github.com/CCherry07/pi-rs/commit/d603b58d59d51923f3243e29659d3f939a5f1468))
* add PowerShell plugin and enhance existing tools ([a04d677](https://github.com/CCherry07/pi-rs/commit/a04d677970a08c5f8ee7cd38f652f3a12571783d))
* add private MCP server diagnostics ([b888cd8](https://github.com/CCherry07/pi-rs/commit/b888cd8837bfb1f5135870aa8874c73f737e5e2c))
* add React extension framework for Pi Desktop ([f24ad09](https://github.com/CCherry07/pi-rs/commit/f24ad09d9be4ceaacd5bbd1b4b612093feaff477))
* add reusable agent collaboration and embedded child chats ([b2177d5](https://github.com/CCherry07/pi-rs/commit/b2177d568704e450fde221eaca31b60dcf5d9fdf))
* add runtime feature switches for memory, subagents, scheduling, skills, prompt templates, and session transfer ([f00af56](https://github.com/CCherry07/pi-rs/commit/f00af568d7beb536b2211eb51d996e60a83c3eed))
* add scoped skill curation, scheduling and image input ([dc757e5](https://github.com/CCherry07/pi-rs/commit/dc757e52daae9add9df33dd1430436346929cdfe))
* add supervised subagents and native desktop commands ([f72ad06](https://github.com/CCherry07/pi-rs/commit/f72ad06f2cd364e027fcac77cc34f2f163a43ada))
* add tests and implement functionality for new model operations ([f09db38](https://github.com/CCherry07/pi-rs/commit/f09db389616d461802bee3481cbc1cbca5128278))
* Add tests for availability and credential handling in PI plugins ([3e40060](https://github.com/CCherry07/pi-rs/commit/3e4006070f0ccc9514c5dd53e463ee2eea80f407))
* align Hermes memory behavior ([5ebcb84](https://github.com/CCherry07/pi-rs/commit/5ebcb84849941f3e71e10f637da272be8a842fd7))
* attribute and display subagent token usage ([1d02590](https://github.com/CCherry07/pi-rs/commit/1d0259013d64ac03bf657c56d840f206ded5f2ed))
* **ci:** enhance whitespace checking and remove redundant tests ([2b267d1](https://github.com/CCherry07/pi-rs/commit/2b267d103f42afca7a63112a171f859e877e8efe))
* **cli,sdk,coding:** align pi-cli with legacy Pi TUI and consolidate domain-neutral pi SDK ([d9c2f18](https://github.com/CCherry07/pi-rs/commit/d9c2f18aa9c102f3cd82102a25aae5c55049b6db))
* **cli,subagents:** modularize pi-cli architecture, enrich TUI surfaces, and decouple subagents onto ABI 38 ([6f287d2](https://github.com/CCherry07/pi-rs/commit/6f287d2e0e8a8fff02f45c944120b8b29c9a8df4))
* **cli:** add --tools allowlist flag for initial active tool selection ([c34b9c2](https://github.com/CCherry07/pi-rs/commit/c34b9c29cbe8eca3f6d70bdb87a2482d1de4353a))
* **cli:** add RPC, ACP, and session migration ([065c012](https://github.com/CCherry07/pi-rs/commit/065c0125862dbaa63b3e42297b423957cd70317a))
* **cli:** add session import export and share ([c7c9123](https://github.com/CCherry07/pi-rs/commit/c7c9123e3b1c16d31411f5cc9d8133bfdf8116d2))
* **desktop:** add multi-root workspaces and managed worktree delivery ([f5a1446](https://github.com/CCherry07/pi-rs/commit/f5a1446639918d2462c89cede4013c12314779b3))
* **desktop:** add native Pi desktop application ([39f7308](https://github.com/CCherry07/pi-rs/commit/39f73081b27d3d621507a973947324961de2690a))
* **desktop:** add native plugin management settings ([23cdc7d](https://github.com/CCherry07/pi-rs/commit/23cdc7dd64ef4cd12392485fa73223b0ea88b82c))
* **desktop:** add session-aware multi-root file browsing and mentions ([b503753](https://github.com/CCherry07/pi-rs/commit/b50375356f2d38088273ca4c356256ee389b3f47))
* **desktop:** compact sidebar rows with accessible hover cards ([efb1344](https://github.com/CCherry07/pi-rs/commit/efb13440ee98a07f8d094a4dcb1e2f6587191283))
* enhance context handling in extension host and plugins ([4a78bb5](https://github.com/CCherry07/pi-rs/commit/4a78bb565d778432618076d05d5a403f5134252b))
* Enhance Extension UI with Pi Component Integration ([75f99c3](https://github.com/CCherry07/pi-rs/commit/75f99c3f8bfe43becd8618a3adf78413fee41a56))
* Enhance MCP tests and implement cleanup trace functionality ([244aa30](https://github.com/CCherry07/pi-rs/commit/244aa3066afefe4b88623d6546a2fb42c8bd7d7f))
* Enhance OpenRouter plugin with model catalog and support for Anthropics API ([e74d283](https://github.com/CCherry07/pi-rs/commit/e74d2830e02b85d90ea7b9f2e0994257e7f907e8))
* enhance replay validation and add tests for tool call results ([d260cde](https://github.com/CCherry07/pi-rs/commit/d260cde1d61fe75acb47fceeee8f613ce08d864a))
* enhance RPC integration, session controls and auth checks ([1fcf29a](https://github.com/CCherry07/pi-rs/commit/1fcf29a2af360e7f50768c070667e9f4d06d7ca1))
* enhance session management with RwLock for operation gating and add thinking level to subagent profiles ([9e513b6](https://github.com/CCherry07/pi-rs/commit/9e513b6e6f9e5c4be0ce85d631ee72430ab7b5cd))
* enhance session management with session ID support ([accca9d](https://github.com/CCherry07/pi-rs/commit/accca9d1dd8ed9d24b78ea753b08bd6b6a11e0c9))
* Enhance thinking level management and update related components ([dcffc57](https://github.com/CCherry07/pi-rs/commit/dcffc57f7b452a67488bce34889e0e7f93491dfe))
* Enhance thread management with unarchive event and session summary integration ([5932bce](https://github.com/CCherry07/pi-rs/commit/5932bce169d741cb93459d6bd598181caaae5ae4))
* **extensions:** expand Pi runtime compatibility ([dece4ca](https://github.com/CCherry07/pi-rs/commit/dece4ca6ae1c2c61ffcd513fbc9a230de3da43f2))
* **extensions:** support dynamic provider registration ([8dcfca4](https://github.com/CCherry07/pi-rs/commit/8dcfca49cb3537b5bc3adef8944c1a039b70c783))
* Implement Codex authentication with token rotation and update OAuth handling ([4e08084](https://github.com/CCherry07/pi-rs/commit/4e08084bba404b47e80836ec6de6c8d64d4cbcfc))
* improve desktop history, dynamic hooks, and MCP integration ([303fe1e](https://github.com/CCherry07/pi-rs/commit/303fe1eb1c880925f979ae8998515aeef80eac8b))
* integrate supervised MCP generations and selection recovery ([bbdb115](https://github.com/CCherry07/pi-rs/commit/bbdb115e9f47993ba494d3c49aaca68edcf25c6e))
* introduce pi-plugin-tools for native plugin authoring and release management ([44cfeb3](https://github.com/CCherry07/pi-rs/commit/44cfeb3e340b63110a6335df6a89521a5b3ddd88))
* Introduce xAI provider with dynamic model loading ([e74d283](https://github.com/CCherry07/pi-rs/commit/e74d2830e02b85d90ea7b9f2e0994257e7f907e8))
* js plugin ([#21](https://github.com/CCherry07/pi-rs/issues/21)) ([8df724b](https://github.com/CCherry07/pi-rs/commit/8df724bff3271cc2141eeb6b583b9cb1862926a2))
* **js-extensions:** activate custom provider callbacks and Provider overload ([0016e84](https://github.com/CCherry07/pi-rs/commit/0016e846636b59aa0df519a2fc14198296d079a9))
* **js-extensions:** activate project_trust hook ([c8149b5](https://github.com/CCherry07/pi-rs/commit/c8149b5471691241333010d380fa4578c11c3c1f))
* **js-extensions:** activate resources_discover hook ([07867bb](https://github.com/CCherry07/pi-rs/commit/07867bb3055267b59a0ad2aa11b88af2f3cda6fc))
* persist and restore subagent sessions across restarts ([dca6a1b](https://github.com/CCherry07/pi-rs/commit/dca6a1b690bb939278522155438f5952b5e3385f))
* **pi-core:** add bounded JSON copy helpers ([70f2a21](https://github.com/CCherry07/pi-rs/commit/70f2a2110bd3f216b774c02b1146fa2f7675ebbe))
* **pi-core:** add budgeted raw JSON equality ([03a03e4](https://github.com/CCherry07/pi-rs/commit/03a03e4d201eafbf9f390685e71050e888a4063b))
* **pi-core:** add depth-independent raw JSON documents ([852fb35](https://github.com/CCherry07/pi-rs/commit/852fb35afb2bfbc2730a288effbd8f16d74241f5))
* **pi-core:** add iterative raw JSON operations ([3dff078](https://github.com/CCherry07/pi-rs/commit/3dff078d64a29fd575f6290622af3d150e61cc40))
* **pi-plugin-codemode:** prepare raw bridge and store codecs ([28c67ad](https://github.com/CCherry07/pi-rs/commit/28c67adc9affe59fc2179923e281c493de9e7d6c))
* **pi-plugin-mcp:** add pi-owned peer lifecycle ([ad868f0](https://github.com/CCherry07/pi-rs/commit/ad868f06a5ec38f02cb12b6924a23be6ae978912))
* **pi-plugin-mcp:** add pi-owned protocol codec ([d458cb6](https://github.com/CCherry07/pi-rs/commit/d458cb6eae71535fb70c5b96c54df1c294a36bbf))
* **pi-plugin-mcp:** add pi-owned transports ([277116f](https://github.com/CCherry07/pi-rs/commit/277116f0285d28ce5d10c8148d41be2137cfc08b))
* **pi-plugin:** prepare raw plugin frame codecs ([b0c3070](https://github.com/CCherry07/pi-rs/commit/b0c3070289d1c6741f053175089b605f9c2e9402))
* **pi-session:** prepare raw session wire codecs ([2c530ab](https://github.com/CCherry07/pi-rs/commit/2c530abd1e8f6ed74188ba18eae9afe9d3e4e02f))
* **plugins:** add Hermes memory and subagent workflows ([0ebee3e](https://github.com/CCherry07/pi-rs/commit/0ebee3ec2298f5148740f72eba0dfcb64339d2f9))
* **plugins:** add rust-first session transfer ([e839807](https://github.com/CCherry07/pi-rs/commit/e839807a752f1dff5ee3ddc949e145c9744d2a18))
* prepare raw provider and RPC codecs ([b313dcf](https://github.com/CCherry07/pi-rs/commit/b313dcfdde3910ae569295aec6e0ceb87791bfb1))
* preserve deferred tool selection intent ([0a39767](https://github.com/CCherry07/pi-rs/commit/0a39767851d4a2ef90328a2a78baf0a13cf481c2))
* **providers:** add pi-messages protocol, Radius dynamic gateway, and Meta/Radius OAuth ([e9ea650](https://github.com/CCherry07/pi-rs/commit/e9ea650e84e2235bc148c37cc08985f1b3d63997))
* **providers:** expand Pi provider coverage ([38ef6f7](https://github.com/CCherry07/pi-rs/commit/38ef6f77675f0202f08891fcb946f5534deaacad))
* reconcile MCP selection across pending discovery ([5051a45](https://github.com/CCherry07/pi-rs/commit/5051a4522abe491f973ea9f77f7ba2a082724321))
* Refactor AgentHarnessBuilder to own configuration and implement SessionGenerationFactory ([4fc85f7](https://github.com/CCherry07/pi-rs/commit/4fc85f7b6db35b6562aebcbe69ea6c84757da9e6))
* Refactor code for improved readability and maintainability across multiple files ([b9f873a](https://github.com/CCherry07/pi-rs/commit/b9f873ae2d3efaa9fe584ede5639380cca9735ae))
* Refactor subagent desktop functionality and remove unused code ([1c9f5fd](https://github.com/CCherry07/pi-rs/commit/1c9f5fda5e4165b8db1100483f4e91c09f45936f))
* **rpc:** add oracle generation and preflight scripts ([7918843](https://github.com/CCherry07/pi-rs/commit/7918843df7d811a2292cb031620ca3f64e4b90a4))
* **schedule:** update tool parameters and enhance job management actions ([9f183f7](https://github.com/CCherry07/pi-rs/commit/9f183f7e8b161448601b9c00bcc9661d41b4f995))
* **sdk:** add runtime feature flags and rename ProductConfig to Config ([650c6c9](https://github.com/CCherry07/pi-rs/commit/650c6c9e573ce5815874a2bd31b93c01171ef37c))
* **session:** add legacy session import compatibility ([3e06c37](https://github.com/CCherry07/pi-rs/commit/3e06c37f515ceee6c041ac9dc5cf7683134d4adf))
* **session:** enforce native v4 session boundaries ([e70f134](https://github.com/CCherry07/pi-rs/commit/e70f134d7e03824333296a8d26310bd089d043e7))
* **session:** materialize persistent sessions on first user message ([a916701](https://github.com/CCherry07/pi-rs/commit/a91670184da8853ade2ae02c168a00f88f837f73))
* **session:** resume legacy history through staged copy ([4d3020b](https://github.com/CCherry07/pi-rs/commit/4d3020ba6e6970db8648af9d6481857fbc308170))
* **settings:** implement current non-UI runtime settings ([6a4cbcb](https://github.com/CCherry07/pi-rs/commit/6a4cbcb7a768d639ab61b59bf9eb3a5ccceae8d4))
* **stability:** add panic containment, stream idle timeouts, flight recorder, and pi doctor ([8f3d837](https://github.com/CCherry07/pi-rs/commit/8f3d8371002248b6047e05ecea46348aebaccaf4))
* **subagents:** add bounded workflow orchestration ([2d2a69a](https://github.com/CCherry07/pi-rs/commit/2d2a69a0327f622ea3884edeee460edd686508c1))
* **subagents:** persist collaboration messages durably ([d4190fa](https://github.com/CCherry07/pi-rs/commit/d4190fadc439d47177bbd0a295a4a2f465dd5d0d))
* supervise MCP connections and refresh tool inventory ([8f4565c](https://github.com/CCherry07/pi-rs/commit/8f4565cf9d8ba65396fec802c552f11b065db896))
* update release process to support glibc 2.36+ and enhance npm publish validation ([2639bf2](https://github.com/CCherry07/pi-rs/commit/2639bf244599d2c2ca9b788f901023c0d36ce908))
* upgrade CI workflows to use Ubuntu 24.04 runners ([e9688ef](https://github.com/CCherry07/pi-rs/commit/e9688ef4ead788594368571957ffc9c77a4f8940))


### Bug Fixes

* admit provider payload bytes before raw accounting ([c7a61a6](https://github.com/CCherry07/pi-rs/commit/c7a61a682ef8ff336e645d28a71a613578e9f647))
* align coding prompts and tools with current Pi ([469b923](https://github.com/CCherry07/pi-rs/commit/469b923f26097141e5e08f4dee3773ea624976b5))
* **cli:** preserve ACP permission flags in Node host ([c38c869](https://github.com/CCherry07/pi-rs/commit/c38c8699328d88029824311585d257920d9937b3))
* **cli:** return non-zero error from print mode on failed assistant turns ([7db04d5](https://github.com/CCherry07/pi-rs/commit/7db04d5e85de07606d7f7dc1b7e8de9da8db2ac5))
* complete raw provider and RPC codec foundations ([75a367b](https://github.com/CCherry07/pi-rs/commit/75a367b400504e8c91cfaeba52a675eefa1c38c9))
* **conformance:** align manifest schema matrix ([15184fb](https://github.com/CCherry07/pi-rs/commit/15184fb6b0cc4da53baf12e60593b3fc0813b2c9))
* **conformance:** await MCP transport after preparation ([b361669](https://github.com/CCherry07/pi-rs/commit/b36166995e80690f97b7621c205a92b3f6ceab70))
* **conformance:** bind product run evidence ([e6375ab](https://github.com/CCherry07/pi-rs/commit/e6375abd174848d92efac6741f9137d72f93ac4e))
* **conformance:** bind scenario publication identity ([7f195a6](https://github.com/CCherry07/pi-rs/commit/7f195a6b5985a4e7aeefd43382af5e958cd0df82))
* **conformance:** close normalizer edge cases ([6f0109d](https://github.com/CCherry07/pi-rs/commit/6f0109d946f69903a2961351abae61f0d061a451))
* **conformance:** close sandbox process gaps ([d1b2527](https://github.com/CCherry07/pi-rs/commit/d1b25274221efcf696192b6d22f61f15a2163283))
* **conformance:** compare stable C11 cleanup evidence ([53d761f](https://github.com/CCherry07/pi-rs/commit/53d761f91758a8c121105a7236bd8ad6bad98408))
* **conformance:** derive lifecycle inventory from host ([ad795e9](https://github.com/CCherry07/pi-rs/commit/ad795e9fca3cdadb8b4ee24dcf19887cfed5b05f))
* **conformance:** harden immutable receipt evidence ([b72f543](https://github.com/CCherry07/pi-rs/commit/b72f54327d254a47a23c7eca400c4af1debff9ee))
* **conformance:** harden semantic normalization ([61997b2](https://github.com/CCherry07/pi-rs/commit/61997b2cc3c66b2e9faf175ce065b14e62fae4b6))
* **conformance:** isolate git configuration ([9a73ff4](https://github.com/CCherry07/pi-rs/commit/9a73ff4b70f44d1a4ab5f99964c7339c7e6d0be7))
* **conformance:** keep C11 scenarios self-contained ([bfe4838](https://github.com/CCherry07/pi-rs/commit/bfe4838fb33941faeed1b85bc6b35095b0e42874))
* **conformance:** observe lifecycle owner transitions ([5041fd0](https://github.com/CCherry07/pi-rs/commit/5041fd007b23c22b13ad1a36d3b21ef1c2a3d72f))
* **conformance:** scope lifecycle evidence by generation ([dd2bcab](https://github.com/CCherry07/pi-rs/commit/dd2bcab987d23ec61c8d8711b60368be11c1d8ed))
* **conformance:** stabilize artifact verification ([4a7cde1](https://github.com/CCherry07/pi-rs/commit/4a7cde10af548886dedb3e38a629eb904133585e))
* **memory:** fall back from empty mutation batches ([7eb5715](https://github.com/CCherry07/pi-rs/commit/7eb5715722094ff989b3d2b4e4bca9f05aa3a8e4))
* **models:** resolve stored credentials when models.json dispatches directly ([3469d40](https://github.com/CCherry07/pi-rs/commit/3469d40b3c8c60d231d5834a1f0bcd5743697182))
* **pi-core:** bound shared custom message transforms ([791c19e](https://github.com/CCherry07/pi-rs/commit/791c19e06d404b3b1f81d9b380a5f129a8b615ff))
* **pi-core:** enforce atomic budgeted JSON publication ([e7fe50d](https://github.com/CCherry07/pi-rs/commit/e7fe50d1d749c7b0ec2c7f1d6c8a818508151a04))
* **pi-core:** make semantic equality cooperatively budgeted ([2f740a6](https://github.com/CCherry07/pi-rs/commit/2f740a673cffb6621ab6b28f6628b6a14220bb97))
* **pi-plugin-codemode:** bound transaction chunk count ([420bbf2](https://github.com/CCherry07/pi-rs/commit/420bbf27bb78d39909f5b61ad734dab961e0768d))
* **pi-plugin-codemode:** validate transaction prefixes ([f571092](https://github.com/CCherry07/pi-rs/commit/f571092a18530a3ea273bd36328189b8602b0907))
* **pi-plugin-mcp:** align HTTP common-stream, discovery fallback, and step-up OAuth with MCP conformance ([3261166](https://github.com/CCherry07/pi-rs/commit/3261166586169a02c09639d3e9d4cf859fae5b44))
* **pi-plugin-mcp:** preserve request id correlation ([4722fb0](https://github.com/CCherry07/pi-rs/commit/4722fb07c970388149adbb86570f19cbce805788))
* **pi-plugin:** bound shared session adapter values ([2cf9455](https://github.com/CCherry07/pi-rs/commit/2cf9455b2707113bb6579add4d468aa532f6b31a))
* **pi-session:** address private codec review findings ([3ea9b28](https://github.com/CCherry07/pi-rs/commit/3ea9b28c1638d6270544a0c0abcb150ab48f48a4))
* **pi-session:** order batches and accept custom summaries ([2ccd71d](https://github.com/CCherry07/pi-rs/commit/2ccd71d020f70beffe9c43a1e661694fb28e161a))
* preserve command display text and harden memory indexing ([719e2d7](https://github.com/CCherry07/pi-rs/commit/719e2d71e0656e9578ecf7d62cd4bc66bc995258))
* preserve owned prompt and tool conformance components ([c88e3bb](https://github.com/CCherry07/pi-rs/commit/c88e3bb787b6cd7c5178e1dd354841c5417a42a5))
* preserve session state and plugin history across reloads ([52e65b2](https://github.com/CCherry07/pi-rs/commit/52e65b2fcd48aab6cb00f42561b4d1ab0386a731))
* retry transient MCP connection setup ([dec9962](https://github.com/CCherry07/pi-rs/commit/dec9962891be1107ef26df299367bb7313aa0267))
* **session:** align token accounting with Pi ([79582c1](https://github.com/CCherry07/pi-rs/commit/79582c105d95df1429ccc2e65430ee063fa8b9c6))
* **session:** defer import validation until confirmation ([eaf0cdb](https://github.com/CCherry07/pi-rs/commit/eaf0cdb7a40a83038da8be245c26d2139bea3771))
* **session:** keep legacy resume observation monotonic ([7984465](https://github.com/CCherry07/pi-rs/commit/79844653b0f4a21501e16d2a3aa13afc680247ff))
* **session:** omit interrupted assistant turns from provider projection ([455f3f8](https://github.com/CCherry07/pi-rs/commit/455f3f8e811eff1c0e1114da435dc7df3b8bc708))
* **session:** preserve legacy resume migration notices ([6d7fabe](https://github.com/CCherry07/pi-rs/commit/6d7fabe2a1c36aa5570d9b2613d055cba8eb1bd0))
* **tools:** prefer explicit edit replacements ([a911fb0](https://github.com/CCherry07/pi-rs/commit/a911fb012d86922a8fb61f2f74aefdae3f0c9342))


### Performance Improvements

* optimize TUI rendering, startup/journal paths, and tool discovery with benchmarks ([b96461e](https://github.com/CCherry07/pi-rs/commit/b96461e620228de7e684e86e4a65437a8365c727))
* **session:** optimize large session persistence ([1d20b4e](https://github.com/CCherry07/pi-rs/commit/1d20b4e5f828547f92ed21634380626557c2d449))
* **test:** reduce workspace test startup and fixture build overhead ([65c3133](https://github.com/CCherry07/pi-rs/commit/65c31334d46ca2ca10bef72a32f9a9efcf1e4f05))


### Miscellaneous Chores

* release 0.8.1 ([05e6182](https://github.com/CCherry07/pi-rs/commit/05e6182c3691aebcf8fffc2e77dbc2c8ebe04107))
* release 0.8.2 ([0edb8f8](https://github.com/CCherry07/pi-rs/commit/0edb8f8231145b9add5e5295d2e6ea809a64f1bf))


### Code Refactoring

* unify agent/session plugins and consolidate native tooling ([13667a4](https://github.com/CCherry07/pi-rs/commit/13667a4ea04283d3fd2f2177feb374f2c5560d9c))

## [0.8.6](https://github.com/CCherry07/pi-rs/compare/v0.8.5...v0.8.6) (2026-10-01)


### Bug Fixes

* **cli:** preserve ACP permission flags in Node host ([c38c869](https://github.com/CCherry07/pi-rs/commit/c38c8699328d88029824311585d257920d9937b3))


### Performance Improvements

* **test:** reduce workspace test startup and fixture build overhead ([65c3133](https://github.com/CCherry07/pi-rs/commit/65c31334d46ca2ca10bef72a32f9a9efcf1e4f05))

## [0.8.5](https://github.com/CCherry07/pi-rs/compare/v0.8.4...v0.8.5) (2026-10-01)


### Features

* **acp:** add opt-in tool permission requests ([690142c](https://github.com/CCherry07/pi-rs/commit/690142c0f53a94ad899ce902f84d5e9831abfc5e))
* add runtime feature switches for memory, subagents, scheduling, skills, prompt templates, and session transfer ([f00af56](https://github.com/CCherry07/pi-rs/commit/f00af568d7beb536b2211eb51d996e60a83c3eed))

## [0.8.4](https://github.com/CCherry07/pi-rs/compare/v0.8.3...v0.8.4) (2026-09-22)


### ⚠ BREAKING CHANGES

* unify agent/session plugins and consolidate native tooling

### Features

* add multi-root projects with session-scoped workspaces ([8ccec73](https://github.com/CCherry07/pi-rs/commit/8ccec73fc8b24a1b38f3701d20af8dd398f2c2a3))
* **desktop:** add multi-root workspaces and managed worktree delivery ([f5a1446](https://github.com/CCherry07/pi-rs/commit/f5a1446639918d2462c89cede4013c12314779b3))
* **desktop:** add session-aware multi-root file browsing and mentions ([b503753](https://github.com/CCherry07/pi-rs/commit/b50375356f2d38088273ca4c356256ee389b3f47))
* **desktop:** compact sidebar rows with accessible hover cards ([efb1344](https://github.com/CCherry07/pi-rs/commit/efb13440ee98a07f8d094a4dcb1e2f6587191283))
* **sdk:** add runtime feature flags and rename ProductConfig to Config ([650c6c9](https://github.com/CCherry07/pi-rs/commit/650c6c9e573ce5815874a2bd31b93c01171ef37c))


### Code Refactoring

* unify agent/session plugins and consolidate native tooling ([13667a4](https://github.com/CCherry07/pi-rs/commit/13667a4ea04283d3fd2f2177feb374f2c5560d9c))

## [0.8.3](https://github.com/CCherry07/pi-rs/compare/v0.8.2...v0.8.3) (2026-09-16)


### Performance Improvements

* **session:** optimize large session persistence ([1d20b4e](https://github.com/CCherry07/pi-rs/commit/1d20b4e5f828547f92ed21634380626557c2d449))

## [0.8.2](https://github.com/CCherry07/pi-rs/compare/v0.8.1...v0.8.2) (2026-09-15)


### Miscellaneous Chores

* release 0.8.2 ([0edb8f8](https://github.com/CCherry07/pi-rs/commit/0edb8f8231145b9add5e5295d2e6ea809a64f1bf))

## [0.8.1](https://github.com/CCherry07/pi-rs/compare/v0.8.0...v0.8.1) (2026-09-14)


### Features

* update release process to support glibc 2.36+ and enhance npm publish validation ([2639bf2](https://github.com/CCherry07/pi-rs/commit/2639bf244599d2c2ca9b788f901023c0d36ce908))


### Miscellaneous Chores

* release 0.8.1 ([05e6182](https://github.com/CCherry07/pi-rs/commit/05e6182c3691aebcf8fffc2e77dbc2c8ebe04107))

## [0.8.0](https://github.com/CCherry07/pi-rs/compare/v0.7.0...v0.8.0) (2026-09-14)


### Features

* add bounded turn inheritance for subagent forks ([518b9b9](https://github.com/CCherry07/pi-rs/commit/518b9b95b5b7857b988986c01a6c2ab86b09099c))
* add MCP and skill management to desktop settings ([5914f0c](https://github.com/CCherry07/pi-rs/commit/5914f0ce14f53655ae675240c08f1671b5cd5fa9))
* add model-backed evaluation harness and CLI ([5fd160d](https://github.com/CCherry07/pi-rs/commit/5fd160db3cd372b91f640cf54ebcac2cf03c8aa4))
* add pi-utils as a dependency in multiple packages ([d603b58](https://github.com/CCherry07/pi-rs/commit/d603b58d59d51923f3243e29659d3f939a5f1468))
* add React extension framework for Pi Desktop ([f24ad09](https://github.com/CCherry07/pi-rs/commit/f24ad09d9be4ceaacd5bbd1b4b612093feaff477))
* add reusable agent collaboration and embedded child chats ([b2177d5](https://github.com/CCherry07/pi-rs/commit/b2177d568704e450fde221eaca31b60dcf5d9fdf))
* add scoped skill curation, scheduling and image input ([dc757e5](https://github.com/CCherry07/pi-rs/commit/dc757e52daae9add9df33dd1430436346929cdfe))
* add supervised subagents and native desktop commands ([f72ad06](https://github.com/CCherry07/pi-rs/commit/f72ad06f2cd364e027fcac77cc34f2f163a43ada))
* align Hermes memory behavior ([5ebcb84](https://github.com/CCherry07/pi-rs/commit/5ebcb84849941f3e71e10f637da272be8a842fd7))
* attribute and display subagent token usage ([1d02590](https://github.com/CCherry07/pi-rs/commit/1d0259013d64ac03bf657c56d840f206ded5f2ed))
* **cli:** add RPC, ACP, and session migration ([065c012](https://github.com/CCherry07/pi-rs/commit/065c0125862dbaa63b3e42297b423957cd70317a))
* **cli:** add session import export and share ([c7c9123](https://github.com/CCherry07/pi-rs/commit/c7c9123e3b1c16d31411f5cc9d8133bfdf8116d2))
* **desktop:** add native Pi desktop application ([39f7308](https://github.com/CCherry07/pi-rs/commit/39f73081b27d3d621507a973947324961de2690a))
* **desktop:** add native plugin management settings ([23cdc7d](https://github.com/CCherry07/pi-rs/commit/23cdc7dd64ef4cd12392485fa73223b0ea88b82c))
* enhance session management with RwLock for operation gating and add thinking level to subagent profiles ([9e513b6](https://github.com/CCherry07/pi-rs/commit/9e513b6e6f9e5c4be0ce85d631ee72430ab7b5cd))
* enhance session management with session ID support ([accca9d](https://github.com/CCherry07/pi-rs/commit/accca9d1dd8ed9d24b78ea753b08bd6b6a11e0c9))
* Enhance thinking level management and update related components ([dcffc57](https://github.com/CCherry07/pi-rs/commit/dcffc57f7b452a67488bce34889e0e7f93491dfe))
* Enhance thread management with unarchive event and session summary integration ([5932bce](https://github.com/CCherry07/pi-rs/commit/5932bce169d741cb93459d6bd598181caaae5ae4))
* **extensions:** expand Pi runtime compatibility ([dece4ca](https://github.com/CCherry07/pi-rs/commit/dece4ca6ae1c2c61ffcd513fbc9a230de3da43f2))
* **extensions:** support dynamic provider registration ([8dcfca4](https://github.com/CCherry07/pi-rs/commit/8dcfca49cb3537b5bc3adef8944c1a039b70c783))
* introduce pi-plugin-tools for native plugin authoring and release management ([44cfeb3](https://github.com/CCherry07/pi-rs/commit/44cfeb3e340b63110a6335df6a89521a5b3ddd88))
* persist and restore subagent sessions across restarts ([dca6a1b](https://github.com/CCherry07/pi-rs/commit/dca6a1b690bb939278522155438f5952b5e3385f))
* **plugins:** add Hermes memory and subagent workflows ([0ebee3e](https://github.com/CCherry07/pi-rs/commit/0ebee3ec2298f5148740f72eba0dfcb64339d2f9))
* **plugins:** add rust-first session transfer ([e839807](https://github.com/CCherry07/pi-rs/commit/e839807a752f1dff5ee3ddc949e145c9744d2a18))
* **providers:** expand Pi provider coverage ([38ef6f7](https://github.com/CCherry07/pi-rs/commit/38ef6f77675f0202f08891fcb946f5534deaacad))
* **settings:** implement current non-UI runtime settings ([6a4cbcb](https://github.com/CCherry07/pi-rs/commit/6a4cbcb7a768d639ab61b59bf9eb3a5ccceae8d4))
* **subagents:** add bounded workflow orchestration ([2d2a69a](https://github.com/CCherry07/pi-rs/commit/2d2a69a0327f622ea3884edeee460edd686508c1))
* **subagents:** persist collaboration messages durably ([d4190fa](https://github.com/CCherry07/pi-rs/commit/d4190fadc439d47177bbd0a295a4a2f465dd5d0d))
* upgrade CI workflows to use Ubuntu 24.04 runners ([e9688ef](https://github.com/CCherry07/pi-rs/commit/e9688ef4ead788594368571957ffc9c77a4f8940))


### Bug Fixes

* **memory:** fall back from empty mutation batches ([7eb5715](https://github.com/CCherry07/pi-rs/commit/7eb5715722094ff989b3d2b4e4bca9f05aa3a8e4))
* preserve command display text and harden memory indexing ([719e2d7](https://github.com/CCherry07/pi-rs/commit/719e2d71e0656e9578ecf7d62cd4bc66bc995258))
* preserve session state and plugin history across reloads ([52e65b2](https://github.com/CCherry07/pi-rs/commit/52e65b2fcd48aab6cb00f42561b4d1ab0386a731))
* **session:** align token accounting with Pi ([79582c1](https://github.com/CCherry07/pi-rs/commit/79582c105d95df1429ccc2e65430ee063fa8b9c6))
* **tools:** prefer explicit edit replacements ([a911fb0](https://github.com/CCherry07/pi-rs/commit/a911fb012d86922a8fb61f2f74aefdae3f0c9342))

## [0.7.0](https://github.com/CCherry07/pi-rs/compare/v0.6.0...v0.7.0) (2026-08-26)


### Features

* align agent runtime with Pi behavior ([b9e3bc5](https://github.com/CCherry07/pi-rs/commit/b9e3bc5fcf6489b8ef02dd170d7805fc27a099de))
* route agent plugin hooks by derived interests ([616063b](https://github.com/CCherry07/pi-rs/commit/616063b74205999cde605c405663375c5ca60737))

## [0.6.0](https://github.com/CCherry07/pi-rs/compare/v0.5.1...v0.6.0) (2026-08-26)


### Features

* expand JavaScript extension and TUI compatibility ([2e1b050](https://github.com/CCherry07/pi-rs/commit/2e1b050737c862241fe3ea7066ac8bbf987b3b2a))

## [0.5.1](https://github.com/CCherry07/pi-rs/compare/v0.5.0...v0.5.1) (2026-08-26)


### Bug Fixes

* align Pi extension module compatibility ([9c6f5cc](https://github.com/CCherry07/pi-rs/commit/9c6f5cc28af18b19c106d3b4e2b6459c36c5392e))

## [0.5.0](https://github.com/CCherry07/pi-rs/compare/v0.4.1...v0.5.0) (2026-08-25)


### Features

* expand Pi-compatible extension runtime ([7ebb29d](https://github.com/CCherry07/pi-rs/commit/7ebb29d1cf8204bbe348cb63c8b68d3bc43662bf))


### Bug Fixes

* **release:** wait for npm registry propagation ([85d1d7f](https://github.com/CCherry07/pi-rs/commit/85d1d7f8a61396c4f58ee03ea0f3552bf15e506d))

## [0.4.1](https://github.com/CCherry07/pi-rs/compare/v0.4.0...v0.4.1) (2026-08-24)


### Bug Fixes

* **tui:** keep working indicator active during tools ([749dfae](https://github.com/CCherry07/pi-rs/commit/749dfae9c912ec863dad9ff4afe2556b7e31b709))

## [0.4.0](https://github.com/CCherry07/pi_rs/compare/v0.3.0...v0.4.0) (2026-08-24)


### Features

* **packages:** add JavaScript package management ([cf47850](https://github.com/CCherry07/pi_rs/commit/cf47850eeb39ba992e2a7e93c940a93e71e01c82))


### Bug Fixes

* **package:** handle missing native npm packages ([6415f88](https://github.com/CCherry07/pi_rs/commit/6415f884f304d0c1c2bd0d6273ddb81bd4a9afc0))

## [0.3.0](https://github.com/CCherry07/pi_rs/compare/v0.2.1...v0.3.0) (2026-08-24)


### Features

* **models:** support Pi models.json configuration ([8839680](https://github.com/CCherry07/pi_rs/commit/88396800a7ae4fca1bea3d7fb754522bea2b83c4))
* **providers:** sync Google and Anthropic catalogs ([53685ac](https://github.com/CCherry07/pi_rs/commit/53685ac6e87e1e3556948c8c62be884c695fe50c))


### Bug Fixes

* **session:** preserve explicit custom model selections ([67b1cbf](https://github.com/CCherry07/pi_rs/commit/67b1cbfcdf86084f65eee3f2f9dc5a5676e6793b))

## [0.2.1](https://github.com/CCherry07/pi_rs/compare/v0.2.0...v0.2.1) (2026-08-23)


### Bug Fixes

* make releases version independent ([7dec46f](https://github.com/CCherry07/pi_rs/commit/7dec46fe10e526d78f1741ab0df9bf036e4a43b5))

## [0.2.0](https://github.com/CCherry07/pi_rs/compare/v0.1.0...v0.2.0) (2026-08-23)


### Features

* add provider authentication and Pi-aligned tools ([5f7fed2](https://github.com/CCherry07/pi_rs/commit/5f7fed209d671d0848607f788d49e38adc80761c))

## 0.1.0 (2026-08-23)


### Features

* add native plugin package management ([62662fa](https://github.com/CCherry07/pi_rs/commit/62662fa005fdba21adafda05eceec40d0e0b0bab))
* add native plugin support and refine TUI integration ([db705fa](https://github.com/CCherry07/pi_rs/commit/db705fa0f016aca77a1649663c1cf1477844784a))
* add README ([3d57d71](https://github.com/CCherry07/pi_rs/commit/3d57d71e6747ad4ccb8f5bb4a3bb703278047c7d))
* add TypeScript extension host ([ec41d26](https://github.com/CCherry07/pi_rs/commit/ec41d2655a3a14819a4bb8c6c3c66eaf04c2d531))
* establish Pi-compatible Rust agent baseline ([12d6b9a](https://github.com/CCherry07/pi_rs/commit/12d6b9a05e4d676c009b5e026aa1c823c951ff0c))
* restructure frontend and automate releases ([3b0ec73](https://github.com/CCherry07/pi_rs/commit/3b0ec73b4bb653304aba3b8f4f3be8954509d61b))

## Changelog

Release Please maintains this file from Conventional Commits merged into `main`.
