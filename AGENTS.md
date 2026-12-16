# ShardBrowser Agent Instructions

## 沟通与协作

- 始终使用简体中文回复。
- 用户已经明确要求直接推送时，直接向 `origin/main` 执行 fast-forward 推送；禁止擅自创建分支、推送临时分支、创建 PR 或把 GitHub 自动显示的 PR 链接当作交付结果。
- 除非用户明确要求，不创建 PR、不推送、不提交。
- 执行任何外部 GitHub 操作前，遵循本机网络路由规则；推送前先 `fetch origin main` 并确认只能 fast-forward，禁止 force-push。
- 一次性例外：用户授权清除原 Fork `CarterLeeAlt/ShardBrowser` 分叉点之后历史中的两处个人路径。仅允许对本次核定受影响的 `main` 和 28 个标签做带明确远端预期对象的原子强推；先在独立副本验证，保持分叉点、其他引用和 Release 资产不变。该次操作以外仍禁止强推。
- 不触碰未跟踪的 `.zcode/`；不要把它或其他未关联的本地文件纳入提交。

## 发布与版本

- 启动构建前，自动清理本仓库 GitHub Actions 中已结束且 `conclusion` 为 `failure` 的历史运行记录；删除前核对 workflow 名称、run ID 和关联 artifact，保留本次诊断所需的失败日志到项目 `.tmp/`，删除后核对运行记录及关联 artifact 的清理结果。范围仅限失败运行记录，成功、取消、排队或运行中的记录以及工作流定义文件均保留；权限不足按下述权限规则处理。
- 一次 Release 只有在所有 job 都成功时才算发布成功，必须包含：版本解析、质量门禁、portable EXE 构建、runtime archive 快照下载（硬依赖 `sync-runtime-archive.yml` 工作流预先播种的 `runtime-archive` Release，缺任一必需资产即失败）、自包含包 `ShardX-Launcher-selfcontained-win-x64.zip` 构建、artifact 上传、GitHub Release 创建/上传（portable EXE 与自包含 zip 两份资产，`fail_on_unmatched_files: true`）。
- 按用户明确要求，发布版本由源码声明确定，构建和发布流程保持源码版本不变；版本调整由用户指定，避免自动递增产生无对应发布的版本号。
- GitHub Release 或部分资产已创建但仍有 job 失败时，整次 Release 仍是失败状态。禁止因此直接推进到下一个版本。
- 失败发布的恢复顺序：先精确确认错误版本对应的 Release、tag、公开资产和 Actions artifact；删除错误 Release、tag 与公开资产；将源码版本恢复到原发布版本；使用修复后的流程重新构建并重新发布相同版本。不要跳过失败版本。
- GitHub Actions artifact 的删除和 run 取消需要令牌拥有 Actions 写权限。遇到 `403 Resource not accessible by personal access token` 时，如实报告权限不足；不得声称已取消或已删除，也不得尝试绕过权限。
- 用户指定版本调整时同步所有声明：`package.json`、根 `package-lock.json` 的根版本与 `packages[""]` 版本、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`。提交前必须执行 `node scripts/check-version-consistency.mjs`。
- 版本处理逻辑改动须在隔离副本中实际验证，并核对显式 tag、源码版本和发布后版本保持不变；不要只凭阅读 workflow 就推送。
- Tauri release 构建直接调用本地 CLI：`.\node_modules\.bin\tauri.cmd build --no-bundle --target x86_64-pc-windows-msvc -- --locked`。不要使用 `npx` 或 `npm exec` 传递内部 `-- --locked`，它们会重新解析或丢失参数分隔符。

## 工具链与清理

- 编译、测试和依赖安装只能使用仓库内 `.cache/` 的 Node、Rust、Python、Cargo 与 npm 缓存；不得回退到用户级或系统级开发工具链。
- 代理自行创建的普通临时测试目录放在项目 `.tmp/`；**例外**：`ShardX Launcher.exe` 启动时强校验所在路径的各级目录名只能包含 ASCII 字母、数字、空格、连字符（`-`）和下划线（`_`），禁止含 `.` 或非 ASCII 字符（见 `src-tauri/src/startup_path.rs`）。凡是要实际运行 `ShardX Launcher.exe` 的本地验收（如执行 `scripts/check-release-runtime.mjs` 验证便携版或自包含包），**严禁把解包/运行目录放在 `.tmp/` 或任何含 `.` 的路径下**，须使用仓库根下无点号临时目录（如 `release-acceptance/`、`portable-acceptance/`，与 `.github/workflows/release.yml` 一致）。验证结束后，上述临时目录均须先确认目标路径和内容，再使用 Windows 回收站 API 清理，不得纳入提交；禁止使用 `rm`、`del` 或 `Remove-Item` 永久删除。
- 用户要求清理本项目时，默认按“只保留纯净 Git 源码”执行：先确保改动已提交，再用 `git status --ignored -s` 核对，将未追踪的临时目录、构建产物、依赖与本地工具链缓存全部移入回收站（不得改动任何 Git 追踪文件）：
  - 临时与缓存目录：`.tmp/`、`release-acceptance/`、`portable-acceptance/`、`.cache/`、`coverage/`、`.pytest_cache/`、`.mypy_cache/`、`__pycache__/`、`*.tsbuildinfo`
  - 构建与运行产物：`dist/`、`dist-ssr/`、`src-tauri/target/`、`src-tauri/gen/`、`sdks/python/build/`、`ShardX-Windows/`
  - 依赖目录：根 `node_modules/`、SDK `node_modules/`、SDK `dist/`、`mcp/node_modules/`
  - **必须保留**：未跟踪的 `.zcode/` 以及 `.env` / `.env.*` 等本地密钥与环境配置。
- 清理后核对 `git status --ignored -s` 仅保留上述受保护项（若存在），不触碰仓库外路径；后续恢复本地构建时再重新准备 `.cache/` 工具链与依赖。

## 已确认的安全与产品边界

- 同机进程均可信；MCP HTTP 不增加 Bearer Token、mTLS 或额外客户端认证。
- 本地敏感数据优先使用 Windows DPAPI。跨 Windows 用户无法解密时，API secret 重新生成且旧 JWT 失效；代理凭据标记为不可用并要求重新录入。
- 运行时浏览器、Widevine、指纹库和 MCP 压缩包均由上游提供，默认信任上游。不要额外增加签名验真、SHA-256 工件验真、未验证提示或供应链流程改造。
