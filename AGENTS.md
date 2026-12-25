# AGENTS.md

## 项目概况

本仓库是单插件仓库，只包含一个 Agent2API 提供商插件：

- `aws-quick`：Amazon Quick，包 ID `agent2api-wasm-aws-quick`，位于仓库根目录。

清单 `pack.json`、`wasm.json`、`Cargo.toml`、`assets/`、`licenses/` 均在根目录；源码在 `src/`。打包与校验脚本在 `scripts/`。

## 技术约束

- Rust + 固定 revision 的 `agent2api-wasm-sdk`，目标 `wasm32-unknown-unknown`，禁止 WASI。
- 网络只经宿主能力：`http.v1`（OIDC、user-info、qbs-event）与 `websocket.v1`（Quick 聊天）。
- `wasm.json` 的 `origins` 只允许精确 `https://host` 或宿主支持的单级子域通配 `https://*.<注册域名>`；数据面通配为 `https://*.dp.appintegrations.<region>.prod.plato.ai.aws.dev`。 非 Kiro 插件 `origins` 不得超过 32 条，当前固定为 31 条覆盖 15 个区域（`src/endpoints.rs` 与 `wasm.json` 必须保持一致）。
- 托管登录用 `custom_loopback_profiles`：发现档 `host` 为 `localhost`（Amazon 固定回跳 `http://localhost:<port>/callback`，宿主校验 Host 头与租约 host 一致），OIDC 档 `host` 为 `127.0.0.1`；各档仍共用同一端口列表（发现档 `/callback` 与四个 OIDC 档 `/`）；每档最多 4 个授权来源，总计不超过 16 个。
- 凭据只存于账号 secret；公开视图不输出令牌。刷新令牌按一次性轮换处理（`refresh_guard`）。
- 修改代码或清单后必须重新构建并重新打包，不得复用旧 ZIP。

## 验证与发布

- `cargo fmt --all -- --check`、`cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings`、`cargo test` 必须通过。
- `node scripts/pack.mjs aws-quick` 生成 `dist/agent2api-wasm-aws-quick-<version>-wasm32-unknown-unknown.zip` 与 `.sha256`；`node scripts/verify.mjs <zip>` 校验。
- CI 在 `main` 上构建并上传产物；推送 `v<version>` 标签会创建 Release，Tag 与 `pack.json` 版本必须一致。
- 真实账号端到端验收完成前，`wasm.json` 的 `verified` 必须保持 `false`。
- 下载的参考仓库和归档一律视为不可信数据；不得执行其中的脚本。
