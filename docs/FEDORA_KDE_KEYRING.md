# Fedora KDE 凭据自动解锁（KWallet 后端）

本文说明 Fedora 45 KDE Plasma 上「每次开机后应用窗口要求重新输入 NAS 密码」问题的
根因、修复方案、KWallet D-Bus 接口约束，以及可复现的验证方法。KWallet 后端自
drive-native 0.1.0~dev20261203.1 引入；本文档已包含 0.1.0~dev20261222.1 的登录恢复、
后台只读钱包与 300 s/330 s 解锁窗口（§3.6）。

## 1. 现象

- Fedora 45 KDE Plasma 桌面（SDDM 登录）上，后台服务 `drive-native@<task>.service`
  开机后保持 `locked`，不会自动解锁；用户每次都要在 GUI 的「解锁 / 重新登录」中
  重新输入 NAS 密码。
- 同一台机器上，如果登录 GNOME 会话，则后台服务能自动解锁（说明保存与解锁逻辑本身
  可用，问题只在 KDE 会话的钥匙环环境）。

## 2. 根因

旧实现（≤ 0.1.0~dev20261118.1）的凭据读写只访问 freedesktop Secret Service
（`org.freedesktop.secrets`）。Fedora KDE 上：

1. Secret Service 由 **gnome-keyring** 提供（历史上由 RPM 的 Recommends 弱依赖拉入），
   但 Fedora KDE 的 SDDM/Plasma 登录流程**没有** `pam_gnome_keyring`，且
   `gnome-keyring-pam` 未安装。因此 gnome-keyring 的 login keyring 登录后保持锁定。
2. 后台 `drive-native-unlock@` 使用的正是旧版 `secret_job(..., allow_unlock=False)`
   路径，它按设计不会触发解锁，于是读取失败并重试到旧版 120 s 超时退出（本版为 300 s）；GUI 随后要求
   手动输入密码。
3. KDE 自己有一套钱包：`kdewallet`，由 `pam_kwallet`（Fedora 包 `pam-kwallet`）在
   登录时自动解锁。实测 `org.kde.kwalletd6`（kf6-kwallet 6.32）在会话总线上可用，
   `kdewallet` 的 `isOpen()` 为 `true`，且 `localWallet()` 返回 `kdewallet`。
   KWallet 服务同时以 `org.kde.kwalletd5` 名称暴露，兼容旧调用方。

所以 KDE 会话里「能自动解锁的钱包」是 KWallet，而旧实现从未访问它。

## 3. 实现概览

| 文件 | 改动 |
| --- | --- |
| `desktop/drive_native_gui/kwallet.py` | KWallet 后端（jeepney）；本版在 `allow_unlock=False` 时跳过未运行的服务、不激活钱包，并缩短打开超时 |
| `desktop/drive_native_gui/credentials.py` | 后端选择、KWallet/Secret Service 读写、旧数据迁移回退；本版只在 `allow_unlock=True`（GUI）时迁移，后台保持只读 |
| `desktop/drive_native_gui/startup.py` | 登录恢复 `--login-recovery`（`login_main`）与后台解锁 `--unlock-service`（300 s 上限、只读读取、退避与诊断） |
| `desktop/drive_native_gui/autostart.py` | 登录禁用覆盖、`should_enable_new_mount()`、`systemctl_environment()` 及严格单元状态判断 |
| `desktop/drive_native_gui/lifecycle.py`、`manager.py`、`window.py` | systemctl QProcess 环境清理；GUI keyring 提示与手动解锁后的 best-effort 保存；登录自启开关与单元状态 |
| `desktop/drive-native-login.desktop`、`scripts/gui-entry.py` | 包级 XDG 登录恢复入口与 `--login-recovery` 分支 |
| `desktop/tests/kwallet_test.py`、`kwallet_fake.py`、`kwallet_credentials_test.py`、`kwallet_unlock_save_test.py` | KWallet 协议、后端选择/回退/迁移、GUI 保存路径测试 |
| `desktop/tests/autostart_test.py`、`login_recovery_test.py` | 登录禁用覆盖/新挂载策略、systemctl 环境；登录恢复与后台解锁测试（不需要真实 systemd、钥匙环、NAS 或 D-Bus） |
| `desktop/tests/secret_service_test.py` | 既有真实 gnome-keyring 回归 |

`secret_job(task_id, callback, password=None, allow_unlock=True)`、回调 `(value, error)` 与
中文错误文案「系统钥匙环不可用或尚未解锁，请手动输入密码。」保持兼容；`wizard.py` 的保存语义不变。
`startup.py` 的 `--unlock-service` 行为已扩展为 300 s 只读重试，并新增 `--login-recovery`；两者均不写
钥匙环，详见 §3.6。

### 3.1 KWallet 数据布局

- 钱包：`localWallet()` 的返回值，取不到时回退 `kdewallet`（KWallet 默认本地钱包）。
- 文件夹（folder/namespace）：`Drive Native`
- 条目键（key）：配置里的 `task_id`（每个挂载任务一个条目）
- 应用标识（appid）：`drive-native`

与旧版 Secret Service 条目属性等价：`{"application": "drive-native", "task": task_id}`。

### 3.2 后端选择

`credentials.backend_order()` 决定顺序：

1. **KDE 会话**（`XDG_CURRENT_DESKTOP` / `XDG_SESSION_DESKTOP` 含 `KDE`/`PLASMA`，
   或 `KDE_FULL_SESSION` 存在）→ KWallet 优先；
2. 否则若 **KWallet 守护进程正在运行**（对 `org.kde.kwalletd6`/`d5` 调
   `org.freedesktop.DBus.NameHasOwner` 为真；只查所有者、**不激活**服务）→ KWallet 优先；
3. 其余（GNOME 等）→ Secret Service 优先。

`NameHasOwner` 而不是直接调用 `localWallet()` 的原因：KWallet 是 D-Bus 可激活服务，
直接调用会在 GNOME 用户从未使用 KWallet 时偷偷启动 kwalletd，从而把非 KDE 会话也
带进 KWallet 分支。因此只用无副作用的 NameHasOwner 探测。

### 3.3 读取（含旧数据迁移）

1. 首选后端：`allow_unlock=True`（GUI 自动/手动路径）时可解锁/弹窗；`allow_unlock=False`
   （后台解锁 `drive-native-unlock*` 与登录恢复）时**只读**：绝不调用 KWallet `open()`，
   钱包未打开直接按失败处理；若 kwalletd 未运行，读取时会跳过该服务而不激活它
   （不再只依赖 `NameHasOwner` 探测）。后台不弹窗、不写入、不迁移。
2. 首选后端有条目 → 直接返回。
3. 首选后端可用但无条目 → 以**非交互**方式读另一后端：
   - 首选是 KWallet 时回退 Secret Service（读旧安装保存的密码；若 Secret Service 锁定且
     `allow_unlock=False`，该回退读取失败，不会弹窗）；
   - 首选是 Secret Service 时，只有 KWallet 守护进程已运行才回退读取（避免激活/弹窗）。
4. 迁移读取成功后，仅当 `allow_unlock=True`、首选后端当前可用且读到的是回退后端值时，
   才 **best-effort 非交互**地把密码写回首选后端（KDE 上即写入 KWallet）；后台
   `allow_unlock=False` 永不迁移，迁移留给 GUI 完成。
5. 首选后端不可用（未解锁/服务缺失）而回退也没有结果 → 返回
   「系统钥匙环不可用或尚未解锁，请手动输入密码。」；全部后端都可用但确实没有条目 →
   返回 `(None, None)`（与旧行为一致，不误报钥匙环故障）。

### 3.4 写入

- 首选后端优先（GUI 中允许它解锁/弹窗），失败后**非交互**尝试另一后端，两者都失败
  才报错，`wizard.py` 现有提示「配置已保存，但钥匙环尚不可用。本次仍可连接，下次需要
  输入密码。」仍然准确。
- 写入成功时回调值仍为 `True`，与旧契约一致。
- 写入只发生在 GUI/向导路径（`allow_unlock=True`）；后台解锁与登录恢复从不写钥匙环。

### 3.5 手动解锁后的保存（升级迁移）

自动读取不会把首选后端读出的密码再次写回；GUI 自动读取在首选后端可用、从回退后端读到
旧密码时，可按 §3.3 迁移到首选后端（仅 `allow_unlock=True`）。此外，**用户在 GUI
明确输入密码并成功 Unlock** 后，会 best-effort 写入首选后端：

- 触发路径：
  1. 概览页「解锁 / 重新登录」的密码输入框（`configure_account`；用户没有勾选框，
     输入即视为希望保留）；
  2. 设置向导提交后的 pending-password 解锁——仅当向导里「在系统钥匙环中保存登录
     凭据」保持勾选时（向导已保存成功则幂等替换；向导保存失败则借此重试）。用户
     明确取消勾选时**不会**写入。
- 写入复用 `credentials.write_credential`：KDE→KWallet、否则 Secret Service，
  `allow_unlock=True`（GUI 语义，允许解锁钱包）。
- 成功后状态区温和提示：「已保存到系统钥匙环，下次登录将自动解锁。」
- 保存失败不影响本次解锁、不弹错误对话框，状态区提示：
  「本次可连接；密码未能保存到系统钥匙环，下次登录可能需要重新输入。」
- 当 GUI 自动读取没有可用密码且当前挂载处于 `locked` 时，本版会显示提示：
  「没有可用的已保存密码。请解锁系统钥匙串，或点击“解锁 / 重新登录”保存 NAS 密码。」
- 密码只传给 `secret_job` 的既有异步存储路径；不写日志、不打印、任务完成后即清空。

升级迁移的实际时间线（`0.1.0~dev20261222.1`）：

- 后台解锁与登录恢复只读：若 KWallet 还没有条目、旧密码只在 gnome-keyring 中，登录恢复仍会启动
  已 enabled 的挂载单元，但后台解锁不会打开/激活钱包，也不会迁移，最长重试 300 s 后在 journal
  记录未解锁原因并退出；这期间不会弹窗。GUI 会按上面的提示显示没有可用密码。
- 用户打开 GUI 并手动输入一次 NAS 密码、Unlock 成功后，密码写入 KWallet；若 GUI 自动读取时
  回退后端能提供旧密码且首选后端可用，也会 best-effort 迁移。**后台进程永远不会迁移或写入。**
- 保存成功后，下一次重启 fsd/重新登录即可零输入自动解锁。若用户取消保存或从未在 GUI 手动解锁，
  KWallet 仍为空，每次登录都需要 GUI 干预。

### 3.6 登录恢复、300 s/330 s 与宿主机 systemctl 隔离

- **登录恢复**：软件包安装 `/etc/xdg/autostart/drive-native-login.desktop`，桌面登录时执行
  `/usr/bin/drive-native --login-recovery`，进入 `startup.login_main()`。它不创建窗口、不启动托盘、
  不访问或打开钱包、不 enable/disable 单元。它只处理已 enabled 的挂载单元：fsd 已 active 时
  `--no-block restart` 对应 `drive-native-unlock*`；fsd 为 inactive/failed/activating 时
  `--no-block start` 挂载单元，由 fsd 的 `ExecStartPost` 调度解锁；deactivating 保持不动。
  用户总线/管理器过早时按 0、1、2、4、8、15 秒退避重试（约 30 s 窗口），已被接受的请求不重复提交；
  若用户在这期间关闭登录自启（写入用户级 `drive-native-login.desktop` 的 `Hidden=true`），后续重试立即停止。
  仍未确认时向 stderr 输出不含账号/密钥的诊断并返回 1，否则返回 0。
- **后台解锁（`--unlock-service`）**：内部上限 **300 s**，按 2、4、8、15 秒退避；只有任务/配置一致、当前
  仍为 `locked` 时才读取凭据，且固定 `allow_unlock=False`。读取成功后调用 `Unlock`；若 Unlock 返回错误
  或结果不明确，停止自动尝试、记录诊断并返回 1；若 300 s 超时，记录当前等待原因并退出 0（避免 unit
  反复失败重启）。诊断只包含固定中文原因，不包含密码、账号、任务标识或原始异常文本。
  两个解锁单元 `drive-native-unlock.service` / `drive-native-unlock@.service` 的
  `TimeoutStartSec=330`（比内部 300 s 多 30 s 余量）。`drive-native.service` / `drive-native@` 的
  `ExecStartPost` 会在 fsd 取得 D-Bus 名称后 `--no-block restart` 对应的解锁单元。
- **GUI 自动解锁**：`window.py` 自动读取使用 `secret_job` 的默认 `allow_unlock=True`，与后台相反；
  无可用密码时显示 §3.5 的提示。保存只在用户明确输入密码并成功解锁（或向导勾选保存）时发生。
- **登录入口与自启开关**：设置关闭时 disable 所有已配置单元、删除托盘入口，并写入用户级
  `drive-native-login.desktop` 的 `Hidden=true` 覆盖（应用只清理自己模板的覆盖，用户自定义覆盖保留）。
  仅删除托盘文件不再等于关闭登录挂载恢复；完整行为见 [AUTOSTART.md](AUTOSTART.md)。
- **宿主机 systemctl 环境隔离**：PyInstaller 冻包会设置 `LD_LIBRARY_PATH`，可能让宿主
  `/usr/bin/systemctl` 加载 bundle 内的 OpenSSL 等库而失败（构建机上只读复现过 ABI 错误）。本版在
  `autostart.systemctl_environment()` 中为 frozen 子进程恢复 `LD_LIBRARY_PATH_ORIG` 或移除
  `LD_LIBRARY_PATH`，登录恢复的 `run_command` 直接使用它；GUI 的 `LoginAutostart` QProcess、
  `lifecycle.ServiceLauncher` 与主窗口停止操作使用 `prepare_systemctl()` 设置 QProcess 环境。
  目标机上可只读复核：

  ```sh
  env LD_LIBRARY_PATH=/usr/lib/drive-native/gui/_internal /usr/bin/systemctl --version
  env LD_LIBRARY_PATH=/usr/lib/drive-native/gui/_internal /usr/bin/systemctl --user is-enabled 'drive-native@<slot>.service'
  ```

  若目标机的 systemd/OpenSSL 组合不触发该 ABI 错误，结果可能成功；清理仍是对未来发行版升级的隔离。

## 4. KWallet D-Bus 契约（Fedora 45 / kf6-kwallet 6.32 实测）

服务名：`org.kde.kwalletd6`，对象路径 `/modules/kwalletd6`，接口 `org.kde.KWallet`；
回退兼容服务名/路径 `org.kde.kwalletd5` / `/modules/kwalletd5`。

用 `busctl --user call org.kde.kwalletd6 /modules/kwalletd6 org.freedesktop.DBus.Introspectable Introspect`
得到的**参数名**（不是仅类型）：

| 方法 | 签名 | 参数含义 |
| --- | --- | --- |
| `open` | `sxs` → `i` | wallet, wId(int64 窗口 id，无人值守用 0), appid；返回 handle（<0 失败/取消） |
| `isOpen` | `s` → `b` | wallet |
| `localWallet` | `—` → `s` | 本地钱包名 |
| `close` | `ibs` → `i` | handle, force(bool), appid |
| `hasFolder` | `iss` → `b` | **handle, folder, appid** |
| `createFolder` | `iss` → `b` | handle, folder, appid |
| `removeFolder` | `iss` → `b` | handle, folder, appid |
| `hasEntry` | `isss` → `b` | handle, folder, key, appid |
| `readPassword` | `isss` → `s` | handle, folder, key, appid |
| `writePassword` | `issss` → `i` | handle, folder, key, value, appid；返回 0 成功、-1 失败 |
| `removeEntry` | `isss` → `i` | handle, folder, key, appid |

两个关键约束（实现与测试都必须遵守）：

1. **folder 级方法没有 wallet 参数**。钱包由 `handle` 隐含。把 wallet 名当 folder
   （或把密码当 appid）在真实环境会写错位置/失败；`desktop/tests/kwallet_fake.py`
   会按参数名做语义校验并记录 violation，防止回归。
2. **handle 绑定在打开它的 D-Bus 连接上**。必须在同一个连接内完成
   `open()` → 读/写/删除；换连接/换进程使用旧 handle 会返回 -1（读为空）。
   `KWalletSession` 固定持有「一条连接 + 一个 handle」，整个凭据任务在其上下文内完成。
   真实联调里用第二个连接 + 第一连接的 handle 读取必须失败，已作为回归项验证。

`jeepney` 是 `secretstorage` 的既有依赖，已随 GUI 的 PyInstaller bundle 一起打入，
本改动**没有新增任何构建/运行时依赖**。`kwallet.py` 在函数内延迟导入 jeepney：
即使 frozen bundle 异常缺模块，也只是 KWallet 后端不可用并回退 Secret Service，
不会影响 GUI 启动。

## 5. 失败降级矩阵

| 场景 | 后台（allow_unlock=False） | GUI（allow_unlock=True） |
| --- | --- | --- |
| KDE，KWallet 已打开且有凭据 | 立即读取并解锁 | 立即读取并解锁 |
| KDE，KWallet 已打开但无凭据 | 重试至 300 s 上限后记录原因并退出（不弹窗） | 显示「没有可用的已保存密码…」提示，等待用户手动解锁/重新登录 |
| KDE，KWallet 未打开 | 不开 `open()`、不激活守护进程、不弹窗；按失败处理并重试 | 允许 `open()` 触发 KDE 钱包解锁，失败给同一中文提示 |
| KWallet 服务缺失/未运行 | 回退 Secret Service（非交互）；只读模式不会激活 KWallet | 回退 Secret Service；必要时允许打开钱包 |
| 两个后端都不可用 | 中文错误提示，重试不超过 300 s | 中文错误提示 |
| 保存失败 | 不发生（后台不写） | wizard 现有「钥匙环尚不可用」提示 |

登录恢复入口（`--login-recovery`）不读取上述任何后端：它只启动/恢复已 enabled 的挂载单元或重启解锁辅助单元；
解锁统一由 `--unlock-service` 按“后台”列执行。

## 6. 验证方法

### 6.1 单元测试（不需要真实钥匙环）

```sh
# 纯协议层（只需 jeepney，可在任意 python3 环境跑）
PYTHONPATH=desktop python3 desktop/tests/kwallet_test.py
#   18 tests OK：KDE 探测、NameHasOwner 不激活、v6/v5 回退、
#   同连接写读删、钱包未打开不 open、GUI 解锁、取消解锁、写失败、fake 语义校验

# 后端选择/回退/迁移 + secret_job 契约（需要 PySide6）
PYTHONPATH=desktop python3 desktop/tests/kwallet_credentials_test.py
#   16 tests OK

# GUI 手动解锁保存（需要 PySide6 + offscreen，fake secret_job）
PYTHONPATH=desktop QT_QPA_PLATFORM=offscreen python3 desktop/tests/kwallet_unlock_save_test.py
#   覆盖对话框/向导勾选路径保存、保存失败温和提示且不影响 Unlock、
#   自动读钥匙环路径不写、未勾选不覆盖、任务不匹配不发送密码（计数以实际输出为准）

# 登录恢复与后台解锁（需要 PySide6；伪造 systemctl/总线/钥匙环，不需要真实 systemd、钥匙环或 NAS）
PYTHONPATH=desktop QT_QPA_PLATFORM=offscreen python3 desktop/tests/login_recovery_test.py

# 登录自启策略与 systemctl 环境清理（纯标准库）
PYTHONPATH=desktop python3 desktop/tests/autostart_test.py
```

### 6.2 GUI 全量回归

```sh
GUI_PYTHON=/opt/venv/bin/python bash scripts/test-gui.sh
```

本版 `scripts/test-gui.sh` 已把 `autostart_test`、`login_recovery_test` 纳入模块列表，新增登录恢复、
后台解锁与 systemctl 环境用例；完整模块数与通过数以本次运行输出为准，本文件不预填。
`desktop/tests/secret_service_test.py`（隔离 gnome-keyring + dbus-run-session）保持通过：
写入/替换/读取/删除、单条目、后台锁定不弹窗等检查全部为 true。

### 6.3 真实 KWallet 联调（cao-emhd，rootless podman + 宿主会话总线）

容器镜像（Fedora 45 + `python3` + `python3-jeepney`）与探针脚本放在 `/tmp`，不进入仓库。
探针脚本导入仓库里的 `drive_native_gui/kwallet.py` 原件（另复制一份到探针目录的
`drive_native_gui/` 包内），因此验证的是真实实现而不是副本逻辑：

```sh
podman run --rm --userns=keep-id --security-opt label=disable \
  -v /run/user/1000/bus:/run/user/1000/bus \
  -v /tmp/keyring-kde-probe:/probe:ro \
  -e XDG_RUNTIME_DIR=/run/user/1000 \
  -e DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus \
  -e PYTHONDONTWRITEBYTECODE=1 \
  localhost/dn-probe:1 python3 /probe/probe_kwallet.py
```

要点：

- `--userns=keep-id` 让容器 UID 与宿主桌面用户一致，D-Bus EXTERNAL 认证才能通过；
- 必须挂载宿主会话总线 socket `/run/user/1000/bus` 并设置
  `DBUS_SESSION_BUS_ADDRESS` 与 `XDG_RUNTIME_DIR`；
- Fedora SELinux 默认拒绝容器连接宿主 D-Bus socket，需要 `--security-opt label=disable`
  （挂载目录用 `:z`）；
- 测试数据只用专用 folder `drive-native-test` 和 `probe-*` 前缀键，canary 随机生成、
  不打印内容，结束后删除条目并删除整个测试 folder；不读写真实用户 folder。

实测结果（JSON 摘要，canary 值不外泄）：

```json
{
  "kwallet_service_wallet": "kdewallet",
  "kwallet_available": true,
  "missing_key_reads_none": true,
  "wallet_open": true,
  "write_ok": true,
  "entry_present": true,
  "read_matches_canary": true,
  "foreign_handle_read_denied": true,
  "cleanup_entry_removed": true,
  "cleanup_folder_removed": true,
  "v5_open": true,
  "v5_write_ok": true,
  "v5_read_matches_canary": true,
  "v5_cleanup_entry_removed": true,
  "v5_cleanup_folder_removed": true,
  "passed": true
}
```

结束后二次复核：`folderList` 中不存在 `drive-native-test`，也不存在生产 folder
`Drive Native`（应用尚未保存过真实凭据），即测试未留下任何条目。

同一容器里还跑了**生产凭据层**的只读验证（`credentials.read_credential`，不写入、不弹窗）：

```json
{
  "background_missing_task_returns_none": true,
  "background_no_error_when_wallet_usable": true,
  "gui_missing_task_returns_none": true,
  "gui_no_error": true,
  "order": ["kwallet", "secret-service"],
  "passed": true
}
```

环境里没有 `XDG_CURRENT_DESKTOP`，仅凭「KWallet 守护进程正在运行」也会优先 KWallet，
说明后端选择的服务探测分支在真实会话总线上有效。

### 6.4 PyInstaller frozen bundle 校验

真实 GUI bundle（`--onedir`，entry `scripts/gui-entry.py`，PyInstaller 6.22.3）构建后：

- `drive-native-gui --verify-runtime`：
  `{"passed": true, "qt": "6.12.0", "dbus": true, "secretstorage_imported": true, "account_accessed": false}`
  —— `secretstorage` 导入检查未回退；
- `pyi-archive_viewer -l -r` 的 PYZ 列表包含
  `drive_native_gui.kwallet`、`jeepney`、`jeepney.io.blocking`（后者正是 KWallet 后端
  延迟导入用到的模块）；
- 另构建一个仅导入 `drive_native_gui.credentials`/`kwallet` 的临时 frozen 探针，运行输出
  `{"kwallet_module": true, "secretstorage": true, "jeepney_blocking": true, "backend_order_kde": true}`，
  证明冻结后延迟导入与 KDE 后端选择都可用。

容器镜像可直接用 `fedora:45` 加：
`dnf install -y python3 python3-pip dbus-daemon dbus-tools gnome-keyring binutils`，
再用 `scripts/prepare-gui-build.sh /opt/venv`（或等价 pip 命令）安装锁定依赖。

### 6.5 本版新增行为的验证清单（`0.1.0~dev20261222.1`）

§6.3/§6.4 的联调与 frozen 结论来自 `0.1.0~dev20261203.x` 基线。本版新增的登录恢复、
后台只读钱包、300 s/330 s 解锁窗口与宿主机 systemctl 环境隔离，以及候选包本身，应在发布验证时
于目标机/容器按下列只读项核对并补充结论：

```sh
# 1) 包内登录入口与单元超时（RPM 或从 .deb/包管理查询）
rpm -ql drive-native | grep '/etc/xdg/autostart/drive-native-login.desktop'
cat /etc/xdg/autostart/drive-native-login.desktop
systemctl --user cat 'drive-native-unlock@<slot>.service' | grep -E 'TimeoutStartSec|ExecStart='
systemctl --user cat 'drive-native@<slot>.service' | grep -E 'ExecStartPost|ConditionPathExists'

# 2) 只读登录恢复与 300 s/330 s（先确保至少一个 unit enabled；不要手工 enable 未配置任务）
systemctl --user is-enabled 'drive-native@<slot>.service'
journalctl --user -b | grep -F 'Drive Native:' | tail -20
journalctl --user -u 'drive-native-unlock@<slot>.service' -b --no-pager

# 3) 后台只读路径 / 登录禁用覆盖（见 §3.3、AUTOSTART.md）
test -f "$HOME/.config/autostart/drive-native-login.desktop" && cat "$HOME/.config/autostart/drive-native-login.desktop"

# 4) systemctl 环境隔离（只读；Fedora 上若 systemd 不依赖更高 OpenSSL 也可能成功）
env LD_LIBRARY_PATH=/usr/lib/drive-native/gui/_internal /usr/bin/systemctl --version
```

登录恢复入口、用户禁用覆盖、开关三态与升级迁移边界的完整行为见 [AUTOSTART.md](AUTOSTART.md)。

## 7. 已知限制与剩余风险

1. **旧安装迁移需要一次手动输入，且只能由 GUI 完成迁移**：KDE 上 gnome-keyring 登录后不解锁，
   若旧密码只存在于锁定的 gnome-keyring，后台/GUI 非交互读取都读不到，因此首次启动新版本需要手动输入
   一次 NAS 密码。后台解锁/登录恢复是只读的，不会迁移或写入；只有 GUI 自动读取（条件满足时）或用户
   手动输入并成功解锁后，密码才会写入 KWallet（见 §3.5），之后重启 fsd/重新登录起零输入。
   若用户取消向导的「保存」勾选且从未手动解锁保存，则仍每次需要输入。
2. 非 KDE 会话（GNOME 等）行为与旧版一致，仍走 Secret Service。
3. GUI 路径在 KWallet 未打开时可能触发 KDE 钱包解锁对话框（预期行为）；后台服务永远
   不会触发任何弹窗。
4. KWallet 服务不可用/被禁用（例如用户从未启用 KDE 钱包）时，KDE 会话会回退
   Secret Service；此情况下 KDE 的 gnome-keyring 锁定问题依旧存在，需要用户安装/启用
   KWallet 或一次手动输入。KDE 的登录自动解锁还需要系统已安装 Fedora 包 **`pam-kwallet`**
   （PAM 模块 `pam_kwallet5.so`）并在登录管理器 PAM 栈中生效；
   本项目的包不声明该依赖，缺失时按上述回退处理。
5. RPM 主包自 `0.1.0~dev20261203.1` 起不再 `Recommends: gnome-keyring`；旧版升级残留的
   `gnome-keyring`/`nemo` 包不会被自动卸载，但不阻塞本链路，可按 RPM_INTEGRATION.md §6 手工清理。
6. **300 s 超时的可见性与退出码**：后台解锁内部 300 s 超时后会记录当前等待原因并以 0 退出
   （避免单元失败后反复重启）；凭据被拒绝或 Unlock 结果不明确时以 1 退出并停止自动尝试。
   若需要用户干预，GUI 会显示无可用密码/解锁失败提示；后台不会弹窗。
7. **登录禁用覆盖的边界**：设置开关只清理自己模板的 `Hidden=true` 覆盖；用户自定义同名覆盖会压制
   系统级登录恢复入口，但设置页三态只反映单元与托盘文件，可能不同步显示；仅删除托盘文件也不再
   等价于关闭登录挂载恢复。升级用户如曾以旧方式关闭，应在设置页重新执行一次关闭或手工创建覆盖。
8. **Fedora 真机/候选包验证**：本版新增的登录恢复入口、systemctl 环境隔离、300 s/330 s 与只读后台
   尚需在候选包和真实 Fedora KDE 会话中验证（RPM_INTEGRATION.md §8.6）。

## 8. 相关文件

- `desktop/drive_native_gui/kwallet.py`
- `desktop/drive_native_gui/credentials.py`
- `desktop/drive_native_gui/startup.py`（登录恢复 `--login-recovery`、后台解锁 `--unlock-service`）
- `desktop/drive_native_gui/autostart.py`（登录禁用覆盖、`should_enable_new_mount`、`systemctl_environment`）
- `desktop/drive_native_gui/lifecycle.py`、`manager.py`、`window.py`（systemctl QProcess 环境、自启开关、GUI 钥匙环提示/保存）
- `desktop/drive-native-login.desktop`（包级 XDG 登录恢复入口）
- `scripts/gui-entry.py`、`scripts/stage-linux.sh`（`--login-recovery` 分支与安装）
- `desktop/tests/kwallet_test.py`
- `desktop/tests/kwallet_fake.py`
- `desktop/tests/kwallet_credentials_test.py`
- `desktop/tests/kwallet_unlock_save_test.py`
- `desktop/tests/autostart_test.py`、`desktop/tests/login_recovery_test.py`
- `desktop/tests/secret_service_test.py`（既有回归）
- 登录自启/托盘完整说明：[AUTOSTART.md](AUTOSTART.md)
