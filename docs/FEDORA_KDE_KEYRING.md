# Fedora KDE 凭据自动解锁（KWallet 后端）

本文说明 Fedora 45 KDE Plasma 上「每次开机后应用窗口要求重新输入 NAS 密码」问题的
根因、修复方案、KWallet D-Bus 接口约束，以及可复现的验证方法。适用于
drive-native 0.1.0~dev20261203.1 及之后版本。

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
   路径，它按设计不会触发解锁，于是读取失败并重试到 120 s 超时退出；GUI 随后要求
   手动输入密码。
3. KDE 自己有一套钱包：`kdewallet`，由 `pam_kwallet`（Fedora 包 `pam-kwallet`）在
   登录时自动解锁。实测 `org.kde.kwalletd6`（kf6-kwallet 6.32）在会话总线上可用，
   `kdewallet` 的 `isOpen()` 为 `true`，且 `localWallet()` 返回 `kdewallet`。
   KWallet 服务同时以 `org.kde.kwalletd5` 名称暴露，兼容旧调用方。

所以 KDE 会话里「能自动解锁的钱包」是 KWallet，而旧实现从未访问它。

## 3. 实现概览

| 文件 | 改动 |
| --- | --- |
| `desktop/drive_native_gui/kwallet.py` | **新增**：纯 Python KWallet 后端（jeepney，尚未引入构建依赖） |
| `desktop/drive_native_gui/credentials.py` | 后端选择、KWallet/Secret Service 读写、旧数据迁移回退；`secret_job` 契约不变 |
| `desktop/tests/kwallet_test.py` | **新增**：KWallet 协议层单元测试（注入 fake 会话总线） |
| `desktop/tests/kwallet_fake.py` | **新增**：fake KWallet 总线（按真实 D-Bus 参数语义校验） |
| `desktop/tests/kwallet_credentials_test.py` | **新增**：后端选择/回退/迁移/`secret_job` 契约测试 |
| `desktop/tests/kwallet_unlock_save_test.py` | **新增**：GUI 手动解锁成功→保存首选后端、保存失败不影响解锁、自动路径不写 |
| `desktop/drive_native_gui/window.py` | 仅 keyring 相关段：手动解锁成功后 best-effort 保存；自动读钥匙环路径不写 |
| `desktop/tests/secret_service_test.py` | 不变，继续作为真实 gnome-keyring 回归 |

`startup.py`（后台解锁服务）、`wizard.py`（保存凭据）行为与调用契约不变；
`secret_job(task_id, callback, password=None, allow_unlock=True)`、回调 `(value, error)`、
中文错误文案「系统钥匙环不可用或尚未解锁，请手动输入密码。」均保持。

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

1. 首选后端：`allow_unlock=True`（GUI）时可解锁/弹窗；`allow_unlock=False`（后台
   `drive-native-unlock@`）时绝不调用 KWallet `open()`，钱包未打开直接按失败处理。
2. 首选后端有条目 → 直接返回。
3. 首选后端可用但无条目 → 以**非交互**方式读另一后端：
   - 首选是 KWallet 时回退 Secret Service（读旧安装保存的密码）；
   - 首选是 Secret Service 时，只有 KWallet 守护进程已运行才回退读取（避免激活/弹窗）。
4. 迁移读取成功后，若首选后端当前可用，则 **best-effort 非交互**地把密码写回首选
   后端（KDE 上即写入 KWallet），下次开机后台即可直接读 KWallet。
5. 首选后端不可用（未解锁/服务缺失）而回退也没有结果 → 返回
   「系统钥匙环不可用或尚未解锁，请手动输入密码。」；全部后端都可用但确实没有条目 →
   返回 `(None, None)`（与旧行为一致，不误报钥匙环故障）。

### 3.4 写入

- 首选后端优先（GUI 中允许它解锁/弹窗），失败后**非交互**尝试另一后端，两者都失败
  才报错，`wizard.py` 现有提示「配置已保存，但钥匙环尚不可用。本次仍可连接，下次需要
  输入密码。」仍然准确。
- 写入成功时回调值仍为 `True`，与旧契约一致。

### 3.5 手动解锁后的保存（升级迁移）

自动从钥匙环读取的密码不会再次写回（避免无意义写入与覆盖）。只有**用户在 GUI
明确输入密码并成功 Unlock** 后，才 best-effort 写入首选后端：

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
- 密码只传给 `secret_job` 的既有异步存储路径；不写日志、不打印、任务完成后即清空。

升级迁移的实际时间线：旧版用户首次启动新版本时，旧密码可能只存在于未解锁的
gnome-keyring 中，因此仍需手动输入一次 NAS 密码；这次输入成功后会写入 KWallet，
**第二次开机（重启 fsd）起即可零输入自动解锁**。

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
| KDE，KWallet 已打开但无凭据 | 重试至 120 s 上限后退出（既有节奏） | 不报错、等待用户手动解锁/重新登录 |
| KDE，KWallet 未打开 | 不开 `open()`、不弹窗，报钥匙环不可用并重试 | 允许 `open()` 触发 KDE 钱包解锁，失败给同一中文提示 |
| KWallet 服务缺失 | 回退 Secret Service（非交互） | 回退 Secret Service |
| 两个后端都不可用 | 中文错误提示，重试不超 120 s | 中文错误提示 |
| 保存失败 | 不发生（后台不写） | wizard 现有「钥匙环尚不可用」提示 |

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
#   10 tests OK：对话框/向导勾选路径保存、保存失败温和提示且不影响 Unlock、
#   自动读钥匙环路径不写、未勾选不覆盖、任务不匹配不发送密码
```

### 6.2 GUI 全量回归（隔离基线快照）

为避免混入同批次其他修复的在途改动，回归使用「基线 commit 79e0b1d + 本任务 5 个
文件」的隔离快照（`git archive HEAD` 后覆盖 `credentials.py`、`kwallet.py` 和 3 个新
测试文件）。Fedora 45 容器内按 `scripts/gui-requirements.lock` 建 venv
（PySide6 6.12.0、SecretStorage 3.5.0、jeepney 0.9.0）：

```sh
GUI_PYTHON=/opt/venv/bin/python bash scripts/test-gui.sh
# 27/27 模块 OK，354 tests，0 FAILED
```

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

## 7. 已知限制与剩余风险

1. **旧安装迁移需要一次手动输入**：KDE 上 gnome-keyring 登录后不解锁，若旧密码只存在
   于锁定的 gnome-keyring，后台/GUI 非交互读取都读不到，因此首次启动新版本需要手动输入
   一次 NAS 密码。手动解锁成功后密码会写入 KWallet（见 §3.5），第二次重启起零输入。
   若用户取消向导的「保存」勾选且从未手动解锁保存，则仍每次需要输入。
2. 非 KDE 会话（GNOME 等）行为与旧版一致，仍走 Secret Service。
3. GUI 路径在 KWallet 未打开时可能触发 KDE 钱包解锁对话框（预期行为）；后台服务永远
   不会触发任何弹窗。
4. KWallet 服务不可用/被禁用（例如用户从未启用 KDE 钱包）时，KDE 会话会回退
   Secret Service；此情况下 KDE 的 gnome-keyring 锁定问题依旧存在，需要用户安装/启用
   KWallet 或一次手动输入。
5. RPM 侧历史弱依赖 `gnome-keyring` 与 KWallet 后端并存；KDE 用户不再依赖
   gnome-keyring，但打包依赖调整由打包任务单独负责，本文件不涉及。

## 8. 相关文件

- `desktop/drive_native_gui/kwallet.py`
- `desktop/drive_native_gui/credentials.py`
- `desktop/drive_native_gui/startup.py`（后台解锁，未改行为）
- `desktop/drive_native_gui/window.py`（GUI 自动解锁 + 手动解锁成功后 best-effort 保存）
- `desktop/tests/kwallet_test.py`
- `desktop/tests/kwallet_fake.py`
- `desktop/tests/kwallet_credentials_test.py`
- `desktop/tests/kwallet_unlock_save_test.py`
- `desktop/tests/secret_service_test.py`（既有回归）
