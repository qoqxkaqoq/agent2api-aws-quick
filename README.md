# agent2api-aws-quick

[Agent2API](https://agent2api.dev) 的第三方 WASM 提供商插件，把你自己的 **Amazon Quick** 账号接入网关的 OpenAI 兼容接口。协议移植自 [httpdone/magpie-aws-quick](https://github.com/httpdone/magpie-aws-quick)（MIT），用 Rust 按 `agent2api-wasm-sdk` 重写；无 WASI，不访问本机文件或环境变量。

> 社区插件，与 Amazon / AWS 无关，也未获其认可。请只接入自己的账号，并遵守 Amazon Quick 的服务条款。

## 功能

| 能力 | 说明 |
| --- | --- |
| 网页登录 | 复刻桌面客户端的 OIDC + PKCE 流程：先在 `quick.aws.com` 登录发现租户，再在面板点击 AWS 授权链接完成绑定 |
| 自动续期 | 用 refresh token 续期 access token；刷新令牌按一次性轮换处理，结果未知时不重复消耗 |
| 模型 | `aws-quick/fast`、`balanced`、`smart`、`advanced`（短名也可），对应 Quick 的 agent_mode |
| 思考强度 | `reasoning_effort` → `thinking_effort`（low / medium / high / max，off 关闭） |
| 流式对话 | 通过 Quick 的双向 WebSocket 收发 AWS event-stream 帧，输出 OpenAI `chat.completion.chunk` |
| 工具桥接 | 客户端 function 工具以 JSON 约定交给模型，完整校验后输出 `tool_calls` |
| 额度 | 账号页显示 Agent / Research 小时数与试用状态 |
| 用量上限识别 | 上游返回 usage limit（含“伪 200”固定句子）时按 429 处理，让网关切换账号 |

## 安装

### 方式一：GitHub 直装
在 Agent2API **插件 → 从 GitHub 安装** 中填入本仓库地址，选择 Release 中的
`agent2api-wasm-aws-quick-<version>-wasm32-unknown-unknown.zip` 即可，公开仓库无需配置 Token。

> 若你使用的是私有 fork，才需要在 Agent2API 中配置可读取该仓库的 GitHub Token。

### 方式二：本地 ZIP 导入
从 [Releases](../../releases) 或 Actions 产物下载 ZIP 与 `.sha256`，在 **插件 → 导入** 中选择 ZIP 安装。

### 方式三：自定义插件源
在你的插件源 `plugins.json` 中加入本插件条目（`schemaVersion: 2`），`asset.url` 指向 Release 附件并填写 `sha256`。

## 使用

1. 安装后在 **账号 → Amazon Quick** 选择「网页登录」。
2. 登录流程共需先后打开**两个不同网页**；两个步骤共用 5 分钟期限，超时需重新发起：
   1. **第 1 个网页**：Amazon 登录页，用你的账号登录；完成后页面会跳到本机回执页。
   2. **第 2 个网页**：AWS 授权页，确认授权完成绑定。
3. 回到 Agent2API 面板后，若浏览器未自动弹出**第 2 个网页**，请手动点击第二步显示的 **AWS 授权链接**完成授权。
4. 在客户端里把 `model` 设为 `aws-quick/smart` 等即可。

也可以用「导入会话 JSON」粘贴 magpie-aws-quick 导出的会话（`access_token` / `refresh_token` / `id_token`）。

## 登录与区域支持

宿主对非 Kiro 插件有两条硬限制（见 `manifest.rs` / `managed_policy.rs`）：网络来源 `origins` 最多 **32 条**，托管登录 `authorization_origins` 最多 **16 条**。由于 `oidc.<region>.amazonaws.com` 无法使用通配（共享后缀且多级子域），插件按「15 个区域」预算声明：`1` 个 `quick.aws.com` + `15` 个 OIDC 精确来源 + `15` 个对应数据面单级通配，共 **31 条 `origins`**。

当前支持以下 15 个区域（网页登录、OIDC 刷新、数据面对话与额度查询一致）：

us-east-1、us-east-2、us-west-1、us-west-2、ca-central-1、sa-east-1、eu-central-1、eu-west-1、eu-west-2、eu-north-1、eu-south-1、ap-southeast-1、ap-southeast-2、ap-northeast-1、ap-northeast-2。

上述 15 个区域之外的目录地区（如 `eu-west-3`、`ap-south-1`）未声明在 `origins` 中，网页登录会提示「不在插件声明支持的 15 个区域内」；受宿主 32 条网络来源上限约束，导入这些区域的会话也无法发起刷新或数据面请求。

## 开发

```bash
rustup target add wasm32-unknown-unknown
cargo fmt --all -- --check
cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings
cargo test
node scripts/pack.mjs aws-quick        # 构建 + 打包到 dist/
node scripts/verify.mjs dist/*.zip     # 校验包结构、清单与哈希
```

CI 在 `main` 和 `v*` 标签上执行同样的检查；打 `v<version>` 标签会自动创建 Release 并上传 ZIP 与 `.sha256`。

发布前请确保 `pack.json` 与 `Cargo.toml` 的版本一致，并通过 `node scripts/verify.mjs`。

### 官方自动收录条件

插件被 [Agent2API 插件目录](https://agent2api.dev/docs?section=plugins&page=plugin-publish)自动收录，需要同时满足三个关键条件：

1. 仓库为 **Public** 且未归档；
2. 仓库设置了 Topic **`agent2api-plugin`**；
3. 发布了非 Draft / 非 Prerelease 的**正式 Release**，并上传文件名匹配的 `agent2api-wasm-aws-quick-<version>-wasm32-unknown-unknown.zip`。

满足以上条件才具备自动收录的基本条件；发布时请同时上传 ZIP 与 `.sha256`。详见 [插件发布文档](https://agent2api.dev/docs?section=plugins&page=plugin-publish)。

## 许可

代码采用 [AGPL-3.0-only](LICENSE)。协议参考与图标声明见 [licenses/ICON-NOTICES.txt](licenses/ICON-NOTICES.txt)。
