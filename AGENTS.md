# AGENTS.md

给在本仓库里工作的 AI 代理和自动化工具的约定。开始任何任务前先读完这份文件。

## 仓库

- 两个 crate：`pluginkit`（核心，只依赖 rhai，不依赖任何界面库）和 `pluginkit-gpui`（GPUI 绑定层）。核心 crate 面向任意宿主，不放某个宿主专属的语义。
- 计划和进度都在 `docs/extension-roadmap.md`：各项的现状、「没做的部分」、文末的「推进记录」表。

## 开发范围

- 只做本项目的功能：`docs/extension-roadmap.md` 里列出的各项（含各项「没做的部分」和第七、八节），以及用户直接指派的任务和为它们写的单元测试、集成测试。
- 不跳出项目范围去追查第三方库的问题。rhai、kdl、gpui-kit、zip、redb、rhai-httpx 这类依赖内部的行为、bug 和实现细节，不属于这里的开发内容：不为它们做调查、打补丁、翻源码求证，也不做像素级、字体级的比对。
- 遇到疑似第三方库的问题：能用库的公开接口或扩展点绕开就绕开，继续推进。绕不开时，在报告或提交说明里用一两句话记下现象和最小的复现条件，然后换做法或上报，不要停下来定位。
- 只有明确的上游修复任务才例外：由用户点名指派"去修某个库的某个问题"时，才去定位和修复，并且修在那个库自己的仓库里，不修在本项目里。
- 依赖的版本由用户决定，不主动升级。升级后重跑现有测试；升了 gpui-kit 还要重测 `rust-version`（根 `Cargo.toml` 里注明 1.98 是实测能编过的最低版本）。

## 工作方式

- 一个任务一次提交，提交说明写成「主题：做了什么」，一项路线图条目（或其中一批）对应一个提交。
- 提交后更新 `docs/extension-roadmap.md`：「推进记录」表的状态列，正文里记下这一批的规则和「没做的部分」。对宿主的默认行为有改变时，写进「已做的部分对宿主的行为变化」。
- 每次开发只验证和这次改动相关的部分，不跑全量：
  - 测试只跑改动涉及的 crate：`cargo test -p pluginkit` 或 `cargo test -p pluginkit-gpui`；只动了某个集成测试时再加 `--test <name>`。
  - 静态检查同理：`cargo clippy -p <crate> --all-targets`，外加 `cargo fmt --check`。
  - 用 `cargo check --workspace --all-targets` 确认没有把别的 crate 改坏。这一步只做编译检查，不跑测试。
- 全量只在两种时候跑：发布之前；改动波及两个 crate 共用的公开接口时（pluginkit-gpui 用到的 pluginkit API）。全量的命令是 `cargo test --workspace --all-features --locked`，`--all-features` 是为了带上默认关闭的 `tray`。
- 版本和发布走 `justfile`：`just bump x.y.z` 改版本号（只改文件，不提交），提交后 `just publish`。两个 crate 同号，先发 pluginkit 再发 pluginkit-gpui；`cargo publish` 一律带 `--registry crates-io`。是否发布、是否推送给远端由用户决定。
- 派给子代理的任务要小，并在指令里写明时间上限和到点后放弃什么。

## 运行测试和脚本

- 运行前先估时间：编译时间加运行时间。超时取预估的三倍以上；可能触发编译的命令至少给 10 分钟，全新检出至少给 20 分钟。
- 每条测试命令都必须带超时，没有超时不算跑过。Claude Code 的 Bash 工具用 `timeout` 参数；脚本和别的地方用 `scripts/with-timeout.sh <秒数> <命令...>`，超时的退出码是 124。
- 现有测试的耗时参考：每个测试套件都在 1 秒以内；全量 `cargo test --workspace --all-features --locked` 编译完之后十几秒，编译缓存已热时连编译一共十几秒。耗时主要在首次编译 gpui 那一组依赖。
- 多步脚本必须出错即停：`set -euo pipefail`，每一步检查退出码，耗时的步骤各自带超时。管道不能吞掉失败，`cargo test | grep` 这类写法要开 `pipefail`，或者先把输出存下来、检查退出码再看输出。
- 测试卡住或超时按失败处理：记下是哪一条、停在哪一步，然后继续推进，不要反复重跑等它。

## 验证的边界

- 会弹窗口的验证（`pluginkit-gpui` 的 `plugin_demo` 示例、带界面的测试）先说明，再限定次数，每次必须自动退出。

## 代码约定

- 优先用依赖库自带的扩展点，只写粘合代码。
- 注释只在原因不明显时写，一行以内。界面文字用中文。
- 权限靠"函数不存在"落实：没申请（或宿主没授予）的权限，对应的宿主函数在引擎构建期就不注册，不是注册了再拦。
- 新增宿主 API 有三处要一起改（清单见 `crates/pluginkit/src/host_api.rs` 文件头）：能力域的 `register_*`、`capabilities::CAPABILITIES`、`tests/api_surface.rs` 快照。
- 锁序固定为 插件表 → 插件执行锁 → 共享表，脚本不在持有表锁时运行。宿主函数里要先取出数据、放掉锁，再跑宿主自己的代码。
- 宿主的某次调用归属一个扩展点（命令、界面、hook 事件）时带归属（`call_plugin_fn_at`），出错只熔断那个扩展点；不带归属的调用出错按整个插件计。
- 清单以 KDL 为先：`plugin.kdl` 用于新写的示例、文档和脚手架，`plugin.toml` 只是兼容写法，不主动提议删除。宿主描述文件 `pluginkit-host.toml` 仍只有 TOML。
