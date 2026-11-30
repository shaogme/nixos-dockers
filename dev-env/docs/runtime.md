# dev-env 运行时与 CLI

本页说明进程边界和命令行为。配置加载顺序见 [配置与部署](configuration.md)，DSL 字段见 [DSL 参考](dsl.md)。

## 1. Backend 和一次 Prepare

生产容器只启动一个 `dev-env backend run`。该进程由 `container-init` 以 root supervisor
身份 handoff，backend 在 startup/reload 读取 profile，创建
不可变 snapshot，并持有 materializer、provider supervisor 和内存 cache。control plane 在
profile、snapshot、materializer、identity broker 检查和 endpoint 初始化完成后进入 `serving`；
初始 shell/service 的准备和 spawn 由独立状态机报告，不阻塞 control plane。`exec`、`shell`、
`login-shell`、shim 和 `print` 都是短命 client，只发送请求上下文，不读取 profile，也不
直接启动 provider：

initial shell/service 是 `dev-env backend` 直接启动并等待的子进程。容器级 `container-init`
只等待 handoff 及 Linux 重新托管给它的子进程；仍有存活父进程的 shell/service 后代不属于它的
wait 范围。父进程退出后，内核才会按最近的 child subreaper 规则重新托管后代，届时 outer
backend 才能回收这些状态。

```text
client 采集 cwd、shell、identity、runtime inputs 和允许的 ambient env
  ↓
连接 Linux abstract endpoint @dev-env.backend.v5；身份通过共享的
@container-init.backend.v4 PrepareIdentity RPC 解析
  ↓
backend 校验 peer 和 snapshot policy
  ↓
规范化 context，生成 MaterializationKey
  ↓
single-flight/cache 命中，或执行一次 Materializer
  ↓
创建 RuntimeContext(workspace, cwd, shell, user, ambient env)
  ↓
生成初始 environment 和结构化 PATH
  ↓
应用 conditional environment variables
  ↓
按依赖顺序执行 provider
  ↓
应用 shellenv delta、fingerprint、receipt 和 diagnostics
  ↓
exec 目标命令或输出诊断
```

相同 key 的并发请求共享一次 materialization；成功结果包含 provider receipt 和 diagnostics，
并按 generation、workspace、cwd、identity、runtime input、ambient value 和 detect-file
fingerprint 缓存。`reload` 替换 snapshot 并清空旧 cache。没有 backend 时 client 返回
`DEVENV-E-BACKEND-UNAVAILABLE`，不会隐式启动实例。任何命令如需离线读取文件，必须显式传入
`--offline`；生产入口默认不会回退到本地 profile。

初始 runtime 物化期间，`backend status --json` 会显示 `control_plane: serving` 和
`initial_runtime: preparing`；成功 spawn 后显示 `initial_runtime: running`。普通 `Prepare`
请求可在初始 runtime 准备期间并行进入 materializer，同 key 请求共享 single-flight 结果。
`backend status` 保持即时返回；`backend wait-ready` 等到 control plane 可服务并输出当前
初始 runtime 状态。

backend coordinator 是 snapshot、control plane、计数器、initial runtime 状态及 materialization
cache/in-flight 表的唯一所有者。connection reader 只认证 peer、解析请求并发送消息；物化任务
在 worker 中运行，完成事件回到 coordinator 后再更新 cache 和回复所有 waiter。provider 命令
通过 backend 共享的 `ProviderProcessSupervisor` actor 排队，每条命令由同目录的
`dev-env-provider-worker` 子进程执行和监督。worker 独占 subreaper 初始化、provider 后代信号
发送及 `waitpid(-1)` 回收；backend 只管理自己直接创建的 worker，因此 initial shell/service 与
provider 后代具有不同的回收边界。停止 backend 时，actor 通过 out-of-band 控制通道取消当前
worker，并等待其清理完成；worker 路径固定为真实 `dev-env` 可执行文件旁的 helper。

因此 `dev-env backend` 负责等待自己的 initial shell/service 和直接创建的 worker；provider
worker 负责运行期间的 provider 进程组、超时/取消清理及自己收养的后代。若 worker 退出时仍有
后代存活，这些进程只有在 Linux 将它们重新托管给 `container-init` 后才由容器级 reaper 等待；
任何一层都不能 `wait` 仍有其他存活父进程的进程。

## 2. 命令总览

```text
dev-env exec [--] <command> [args...]
dev-env shell [--shell <id>] [--login] [--] [shell-args...]
dev-env login-shell [--] [shell-args...]
dev-env shim --shell <id> --real <path> [--] [shell-args...]
dev-env print [--format dotenv|json|shell] [--shell <id>]
dev-env explain [<config.path>]
dev-env doctor [--json]
dev-env trust <path|sha256>
dev-env backend run [OPTIONS] --initial-shell
dev-env backend run [OPTIONS] --initial-exec -- <command> [args...]
dev-env backend status [--json]
dev-env backend wait-ready [--startup-timeout MS]
dev-env backend reload [--wait]
dev-env backend stop
dev-env version
```

`backend run` 在读取 profile 前绑定固定的 Linux abstract endpoint
`@dev-env.backend.v5`，提供 protocol v5 请求，错误 envelope 使用 `error_version = 2`。
Linux 对同名 abstract socket 的重复 `bind` 会失败；第二个 `backend run` 尝试查询现有实例，
查询失败时返回 `BACKEND-INSTANCE-CONFLICT`。endpoint 随 backend 进程退出自动释放，不创建
lock 文件或 filesystem socket。客户端连接不访问 `/run/dev-env`，也不依赖 supplementary
groups。backend protocol 版本常量仍为 v5 和 v2；部署时应一起升级匹配的 dev-env client 与
server，不应混用不同发布版本的二进制。

`backend reload` 进入 `reloading` 后拒绝新的 Prepare，等待已开始的物化任务完成再加载候选
snapshot。成功后替换 snapshot、递增 generation 并清空旧 cache；加载失败时恢复 `serving`，
继续使用旧 snapshot 和 cache。

服务端在读取 frame 前通过 Linux `SO_PEERCRED` 取得 peer UID。root 与启动时固定的
`CONTAINER_INIT_HANDOFF_UID` 可以使用普通请求；`Trust`、`Reload` 和 `Stop` 仍仅允许 root。
UID 不匹配时返回 `BACKEND-PEER-REJECTED`，不解析客户端 payload。无法建立连接时报告
`BACKEND-TRANSPORT-UNAVAILABLE`；协议版本不符时报告 `BACKEND-PROTOCOL-MISMATCH`。
`dev-env doctor` 的 `backend_transport` 字段显示 endpoint、v5 握手结果和当前 peer UID
授权状态。identity broker 复用 container-init v4 endpoint，并读取
`CONTAINER_INIT_BACKEND_ENDPOINT` 与 `CONTAINER_INIT_BACKEND_PEER_UID`。它连接后先用
`SO_PEERCRED` 精确验证预期 UID，再发送 Hello 或 PrepareIdentity；NixOS runtime 将 endpoint
设为 `container-init.backend.v4`、peer UID 设为 `0`。

通用选项可以放在 command 前，也可在支持它的子命令中使用：

```text
--profile ID
--profiles-dir PATH
--admin-profiles-dir PATH
--default-profile-file PATH
--workspace PATH
--cwd PATH
--config PATH
--set PATH=VALUE
--unset PATH
--offline
--startup-timeout MS
```

profile、overlay、`--set`、`--unset` 和 workspace 选项只允许用于 `backend run`/`reload`
或显式 `--offline`；普通 client 从 backend snapshot 获取配置。

`DEVENV_STARTUP_TIMEOUT_MS` 默认是 `60000`。支持 backend 的客户端命令可用
`--startup-timeout MS` 覆盖该次等待；deadline 只覆盖 endpoint 出现和 control plane 进入
`serving` 的时间，不限制之后的 provider/materialization 请求。

### `exec`

`exec` 用最终 materialized environment 执行非 shell 命令：

```bash
dev-env exec -- cargo test --all
dev-env exec -- env
```

`--` 用于明确结束 `dev-env` 参数解析；没有 command 是参数错误。Unix 上 CLI 使用 `CommandExt::exec` 替换当前进程，所以目标程序的正常退出码直接成为 `dev-env` 的退出码。

### `shell`

```bash
dev-env shell
dev-env shell --shell bash
dev-env shell --login
dev-env shell --shell bash -- -c 'printf "%s\\n" "$PATH"'
```

不指定 `--shell` 时使用 `config.shell.default`。`--login` 会走 `login_args`；无额外参数时还会加入 `interactive_args`。参数在 `--` 后原样转发。

### `login-shell`

这是给 SSH passwd shell launcher 使用的入口，也可以手动调用：

```bash
dev-env login-shell -- -c 'printf "%s\\n" "$HOME"'
/usr/bin/dev-env-login-shell -c 'printf "%s\\n" "$PATH"'
```

argv0 为 `dev-env-login-shell` 时，CLI 会自动切换到 login-shell 模式。`-c`、`-l`、`-i` 等参数属于真实 shell argv，不会被 dev-env 当作自己的未知选项吞掉。

### `shim`

shim 用于兼容 Docker/IDE 直接调用 shell 的场景：

```bash
dev-env shim \
  --shell bash \
  --real /usr/local/libexec/dev-env/real/bash \
  -- -lc 'echo "$PATH"'
```

非 root shim 只负责：请求 backend Prepare → 使用不可递归的绝对 real path → 原样转发 argv。
镜像中的 `/bin/bash` 和 `/usr/bin/bash` 是指向 `dev-env` 的 symlink；CLI 根据
argv0 把它识别为 Bash shim，并使用 `DEVENV_REAL_SHELL` 或默认
`/usr/local/libexec/dev-env/real/bash`。root shim 先以继承环境调用
`container-init exec -- real-bash ...`；container-init 的 runtime handoff prefix 将其
转换为 `dev-env exec -- real-bash ...`，完成目标 UID/GID 后再由 dev-env backend
Prepare 注入环境。它不重新读取 profile，也不会触发启动 action 或覆盖启动 receipt。

`--real` 与配置的 shim 路径必须分离。直接将 real shell 配置成 `/bin/bash` 会导致 `/bin/bash` 再回到 dev-env，应该把真实 executable 放在 profile 明确的非 shim 路径。

### `print`

`print` 默认输出 JSON；`--json` 是 JSON 的别名：

```bash
dev-env print
dev-env print --json
dev-env print --format json
dev-env print --format dotenv
dev-env print --format shell --shell bash
```

输出格式：

- `json`：JSON object，所有 value 是字符串；
- `dotenv`：`NAME='value'` 行；
- `shell`：`export NAME='value'` 行。

变量按稳定顺序输出。非 public 的值默认显示为 `<redacted>`；`print --show-secrets` 才输出实际值。脱敏只影响打印，不影响注入给目标子进程的环境。

### `explain`

```bash
dev-env explain
dev-env explain environment.variables.PATH
dev-env explain --json features.sample_tool.auto_init
```

报告包含：profile id、profile chain、workspace、cwd、merge policy、config fingerprint、可选路径值和 provenance。指定路径不存在时失败。敏感路径值显示 `<redacted>`；当前实现的 explain 以最终成功配置为主，不会启动 provider，也不会列出所有被拒绝的候选 input。

### `doctor`

```bash
dev-env doctor
dev-env doctor --json
```

当前检查：

- workspace 是否存在、是否为目录、是否可写；
- 每个配置 shell 的真实 executable 是否存在且可执行；
- 没有 `detect_files` 的 provider 是否能找到 executable；
- 带 `detect_files` 的 provider 会标为“适用性依赖 workspace 文件”的 warning，不执行实际 provider。

`provider.missing = error` 且 executable 找不到时 doctor 为 fail；`warn` 为 warning；`ignore` 不影响成功状态。存在 fail 时退出码为 65。

### `trust`

```bash
dev-env trust .dev-env.toml
dev-env trust 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
```

文件参数会计算 SHA-256；64 位十六进制参数直接作为哈希。哈希会追加到：

1. `DEVENV_TRUST_FILE`；
2. `${XDG_DATA_HOME}/dev-env/trusted-hashes`；
3. `$HOME/.local/share/dev-env/trusted-hashes`；
4. `.dev-env-trusted-hashes`。

重复 hash 不重复写入。当前 CLI loader 尚未读取该 store 进行自动准入判断；该命令提供的是哈希登记能力，不等于运行时自动信任 workspace provider。

## 3. 环境注入边界

`MaterializedEnv` 生成后，shell 和 command 都通过 `CommandLine::command_with_environment`：

```text
env_clear()
envs(MaterializedEnv.values)
current_dir(loaded.cwd)
exec(program, original argv)
```

因此：

- `inherit_process = false` 时，宿主环境不会意外泄漏；
- 当前 CLI 只把符合大写环境变量命名规则的 ambient 变量纳入上下文；
- 声明的 runtime input 在配置层更新 `ResolvedConfig`，不是普通 ambient 覆盖；
- conditional variable 条件为假时会从最终环境删除同名 ambient/configured 值；
- provider 继承的是 materialized environment，不是 CLI 进程完整 env；
- command argv 中的 `$()`、分号等只是普通参数，不会重新解析；
- provider shellenv 的 shell 语法只经过受限 parser，不会执行。

## 4. 容器、docker exec 和 SSH

### Docker 默认入口

镜像的 Docker 配置为：

```dockerfile
ENTRYPOINT ["/usr/bin/container-init", "run", "--"]
```

`container-init` backend 先做一次 bootstrap namespace 的 identity/filesystem/SSH action，
然后通过 `@container-init.backend.v4` 为后续 handoff 提供同一份 snapshot：

```text
无显式 command: /usr/bin/dev-env backend run --initial-shell
SSH service: /usr/bin/dev-env backend run --initial-exec -- /bin/sshd -D -e
container-init exec: /usr/bin/dev-env exec -- <command> <args...>
```

开发环境 provider 在 handoff 后才执行。

Compose 传入的 `CARGO_INCREMENTAL`、`CARGO_TARGET_DIR`、`SCCACHE_DIR`、
`SCCACHE_DISABLE` 和 `ENABLE_SCCACHE` 会随 handoff 保留，并由 Rust profile
声明的 runtime inputs 解析。`SCCACHE_DISABLE=1` 或 `ENABLE_SCCACHE=0` 时，
`RUSTC_WRAPPER` 不会出现在最终交给 Cargo 的环境中；sccache 启用时，
`CARGO_INCREMENTAL` 也会被 profile 条件变量移除，以免 sccache 看到增量编译标志。

### `docker exec`

Docker daemon 不会重新运行原 entrypoint，因此推荐：

```bash
docker exec -it <container> dev-env shell
docker exec <container> dev-env exec -- cargo test
docker exec <container> dev-env print --format json
```

如果镜像安装 Bash shim，root 的 `docker exec -it <container> bash -lc ...` 和
`docker exec -it <container> /bin/bash -lc ...` 会先重新进入身份 Bootstrap，再
通过 dev-env backend materialize；非 root 调用则直接 materialize。需要保留 root 身份时显式传入
`RUN_AS_ROOT=1`。直接指定 `/nix/store/.../bash`、
`/bin/sh` 或任意非 shell binary 不会自动注入开发环境；此时请显式写
`dev-env exec --`。

### SSH

SSH 用户的 passwd shell 是 `/usr/bin/dev-env-login-shell`：

```text
sshd → dev-env login-shell -c "..."
     → backend Prepare（当前用户、cwd、login shell argv）
     → 真实 shell -c "..."
```

`/etc/environment` 只应包含构建期静态值。动态 provider 变量由 SSH session 重新产生，因此 SSH、`docker exec` 和默认 handoff 能共享同一 materializer。

## 5. 退出码和错误族

CLI 的常见退出码：

| 退出码 | 类型 |
| --- | --- |
| `64` | CLI 参数错误 |
| `65` | 配置、model、shell、context 或 doctor 失败 |
| `66` | trust/source policy violation 或 trust 操作失败 |
| `70` | provider 运行失败 |
| `74` | 文件或输出 I/O 失败 |
| `127` | 目标 command 无法启动 |

错误会带稳定前缀，例如 `DEVENV-E-CONFIG`、`DEVENV-E-CONFLICT`、`DEVENV-E-PROVIDER`、`DEVENV-E-SHELL`、`DEVENV-E-SHIM`。子命令自己的非零退出码在 Unix `exec` 路径中不被包装为通用错误。

## 6. 常见问题

### `print` 报缺少默认 profile

检查 `/etc/dev-env/default-profile` 或显式指定：

```bash
dev-env --profile nixos-docker print --format json
```

### `shell` 报 default shell 不存在

检查 `config.shell.default` 是否与 `config.shells.<id>` 完全相同，并用 `doctor` 检查真实 executable：

```bash
dev-env doctor --json
```

### `docker exec ... /bin/sh` 看不到 provider 变量

这是预期的低层入口行为。改为：

```bash
docker exec <container> dev-env exec -- /bin/sh -c 'env'
```

### provider 缺失或输出被拒绝

使用 `doctor` 检查 executable，使用 `explain` 检查 profile 和 provider 配置；再查看 [Provider 失败诊断](providers.md#8-provider-失败诊断)。不要通过 `eval` 绕过 shellenv parser。
