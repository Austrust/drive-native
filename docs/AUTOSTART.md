# 登录自启：登录恢复 + 后台同步 + 托盘

本文说明登录后自动挂载/同步与托盘的实际链路、GUI「全局界面设置 → 启动」里的**登录自启**开关做什么、事实源在哪、如何手工验证和清理。
适用 Fedora KDE Plasma 6 / GNOME 等遵循 XDG autostart 的桌面；不涉及系统级 systemd 服务。

本版登录自启有**两层**，不要再把它们混为一件事：

1. **包级登录恢复入口**：软件包安装 `/etc/xdg/autostart/drive-native-login.desktop`，桌面登录时执行
   `/usr/bin/drive-native --login-recovery`。它只负责把**已 enabled** 的挂载用户单元启动/恢复，并在 fsd
   已运行时重启解锁辅助单元；它不 enable 单元、不打开主窗口、不启动托盘，也不访问系统钥匙环。
2. **用户自启开关**：设置页开关对每个已配置挂载执行 `systemctl --user enable/disable`，并写/删用户级托盘入口
   `~/.config/autostart/drive-native-tray.desktop`。关闭时还会写一个用户级覆盖文件
   `~/.config/autostart/drive-native-login.desktop`（`Hidden=true`），用于停用第 1 层的包级入口。

凭据、KWallet/Secret Service、后台只读钱包、300 s/330 s 解锁窗口与升级迁移见
[FEDORA_KDE_KEYRING.md](FEDORA_KDE_KEYRING.md)。

## 用户可见行为

- 开关文案：**「登录时自动启动 Drive Native（后台同步 + 托盘）」**，三态显示（实时读取）：
  - **已启用**（选中）：所有已配置挂载单元都是 enabled，**并且**托盘入口文件有效（没有已配置挂载时仅需有效托盘入口）；
  - **部分启用**（半选）：至少一个但并非全部已配置单元 enabled，或全部单元 enabled 但托盘入口缺失/无效，或有有效托盘入口但并非全部单元 enabled；描述中会注明 unknown 单元数量；
  - **未启用**（未选中）：没有有效托盘入口，且所有已配置单元都明确未 enabled（或没有已配置挂载且无托盘入口）；
  - **状态未知**（半选）：存在已配置单元但没有一个确认 enabled，查询结果含 unknown 且没有有效托盘入口；常见于没有用户 systemd 会话或总线尚未就绪。
- 启用动作（全部执行）：
  1. 对每个已配置挂载执行 `systemctl --user enable <单元>`：
     - 单挂载（legacy）：`drive-native.service`
     - 多挂载实例：`drive-native@<slot>.service`（`<slot>` 为 32 位十六进制任务标识）
  2. 写入用户级 XDG 托盘入口，登录后执行 `/usr/bin/drive-native --tray`（只驻留托盘，不弹主窗口）；
  3. 如果 `~/.config/autostart/drive-native-login.desktop` 正是本应用写入的禁用覆盖，删除它。
- 关闭动作（全部执行）：
  1. 对同一批单元执行 `systemctl --user disable`；
  2. 删除托盘入口文件；
  3. 若用户级 `drive-native-login.desktop` 覆盖不存在，写入 `Hidden=true` 的禁用覆盖。
  **关闭不会停止当前正在运行的同步服务**，只撤销“登录时自动启动”；它也会阻止包级登录恢复入口再启动已 enabled 的单元。
- 单元缺失（例如只配置了实例挂载、没有 legacy 单元）不会中断其余单元；错误会显示在设置页与主界面消息栏。
  托盘文件写入失败也会以可读错误显示。
- 状态不写进 `gui-settings.json`；打开设置页、切换挂载集合或点开关后都会重新查询。

### 关键边界

- **“部分启用”不等于登录后不挂载。** 只要某个挂载单元是 enabled，包级登录恢复入口仍会在登录时启动它；
  “部分启用”里的“托盘自启未配置”只表示没有托盘图标。若设置页显示「N/N 个挂载服务已启用；托盘自启未配置」，
  点一次开关即可同时写入托盘入口（开关在三态不是「已启用」时点击都表示开启）。
- **仅删除托盘文件或仅关闭托盘，不再等于关闭登录挂载恢复。** 要完整关闭登录自启，请使用设置页开关，
  让单元被 disable 并写入 `Hidden=true` 覆盖；旧版仅删除托盘文件的做法若没有 disable 单元，登录恢复入口仍会启动它们。
- **手工自定义覆盖优先。** 本应用只删除自己写入的禁用覆盖（内容完全等于内置的 `Hidden=true` 模板）；
  用户自己写的同名覆盖不会被设置开关删除。此时设置页的三态只看单元与托盘文件，可能显示「已启用」，
  但登录恢复仍会被该覆盖阻止；手工删除/修正 `~/.config/autostart/drive-native-login.desktop` 后再试。
- **新增挂载**：完成配置时，如果用户没有明确关闭登录自启（没有登录禁用覆盖，且托盘文件不存在，或托盘文件
  可读且未被 `Hidden=true`/`X-GNOME-Autostart-enabled=false` 禁用），会为新挂载单元执行 `enable --now`；
  否则只启动当前会话。新增挂载**不会自动创建托盘文件**；需要托盘时在设置页开启一次。
  新挂载完成后若显示「部分启用（托盘自启未配置）」，按上面的说明点一次开关即可。
- **启动/重试按钮不改变登录自启。** 主界面的「启动挂载」、历史重试、概览操作只启动当前会话的单元
  （`start`，不 enable），不会覆盖用户已关闭的自启选择；只有新挂载配置和设置页开关会改变单元的 enabled 状态。
- 若用户只把托盘文件改成 `Hidden=true`/`X-GNOME-Autostart-enabled=false` 或删除它，而没有设置页的关闭动作，
  `should_enable_new_mount()` 会尊重该托盘禁用，不再自动 enable 新挂载；但这不等于停用包级登录恢复入口。

## 事实源与文件位置

| 内容 | 位置 | 说明 |
| --- | --- | --- |
| 包级登录恢复入口 | `/etc/xdg/autostart/drive-native-login.desktop` | 软件包安装（RPM `%config(noreplace)`，deb 由 debhelper 按 `/etc` 自动作为 conffile）；桌面登录时执行 `drive-native --login-recovery` |
| 用户级登录禁用覆盖 | `$XDG_CONFIG_HOME/autostart/drive-native-login.desktop`（默认 `~/.config/autostart/…`） | `Hidden=true` 或 `X-GNOME-Autostart-enabled=false` 时压制系统级入口；**不是**自启开关的常规状态源 |
| 后台单元启用状态 | `systemctl --user is-enabled drive-native.service` / `drive-native@<slot>.service` | 登录恢复入口只启动其中真正 enabled（含 `enabled-runtime`）的单元 |
| 托盘自启入口 | `$XDG_CONFIG_HOME/autostart/drive-native-tray.desktop` | KDE、GNOME 等桌面登录时执行 `--tray` |
| GUI 偏好 | `$XDG_CONFIG_HOME/drive-native/gui-settings.json` | **不保存**自启开关，避免两份真相 |

系统级登录恢复入口（源文件 `desktop/drive-native-login.desktop`）：

```ini
[Desktop Entry]
Type=Application
Name=Drive Native login recovery
Name[zh_CN]=Drive Native 登录后恢复挂载
Exec=/usr/bin/drive-native --login-recovery
TryExec=/usr/bin/drive-native
Icon=drivenative
Terminal=false
NoDisplay=true
X-GNOME-Autostart-enabled=true
```

关闭自启时写入的用户级覆盖（仅当目标文件不存在时由 GUI 写入；用户自定义覆盖会保留）：

```ini
[Desktop Entry]
Type=Application
Name=Drive Native
Hidden=true
X-Drive-Native-Managed=true
```

托盘入口由 GUI 原子写入（临时文件 + `rename`，权限 `0644`），样例：

```ini
[Desktop Entry]
Type=Application
Version=1.0
Name=Drive Native
Comment=登录后自动启动后台同步服务与系统托盘
Exec=/usr/bin/drive-native --tray
Icon=drivenative
Terminal=false
Categories=Network;FileTransfer;
StartupNotify=false
X-GNOME-Autostart-enabled=true
X-KDE-autostart-after=panel
X-KDE-autostart-phase=2
X-Drive-Native-Managed=true
```

- 托盘入口的 `Exec` 使用固定的 `/usr/bin/drive-native`（发行包 wrapper，会透传参数到 GUI 可执行文件）；
  该文件不存在时回退到当前 GUI 可执行文件路径，并按 Desktop Entry 规范加引号、转义
  `"` `` ` `` `$` `\`，字面 `%` 写成 `%%`。
- `X-GNOME-Autostart-enabled=true` 供 GNOME 识别；`X-KDE-autostart-after=panel` /
  `X-KDE-autostart-phase=2` 仅保留给读取这些键的启动器。Plasma 6 由 systemd-xdg-autostart-generator
  处理 XDG autostart 时并不识别这两个键，因此**不承诺托盘一定晚于面板出现**；登录挂载恢复也不依赖托盘先启动。
- 自启目录为当前用户私有（不存在时以 `0700` 创建）；文件仅属于当前用户。

## 登录恢复入口的行为（`--login-recovery`）

`desktop/drive-native-login.desktop` 调用 `scripts/gui-entry.py` 的 `--login-recovery` 分支，进入
`startup.login_main()`；不创建窗口、不打开钱包、不写配置或自启文件：

1. 若环境里有 `DRIVE_NATIVE_BIN_DIR`（开发/非托管启动），直接返回 0，不做任何事。
2. 若没有 `DBUS_SESSION_BUS_ADDRESS` 且 `XDG_RUNTIME_DIR` 是绝对路径，会先补上
   `unix:path=$XDG_RUNTIME_DIR/bus`，避免登录过早时 Qt/D-Bus/SecretStorage 看到不同总线。
3. 读取用户级 `drive-native-login.desktop`；有 `Hidden=true`（或 `X-GNOME-Autostart-enabled=false`）就退出。
4. 扫描配置：legacy `profile.json` 与 `profiles/*.json` 中同时有非空 `task_id`/`host`/`username` 的条目；
   损坏、软链、权限不符或无效 profile 会被跳过，不阻塞其他挂载。
5. 对每个配置，若对应单元不是 enabled（`static`、`disabled`、`masked`、`not-found` 等）则**不启动它**；
   若单元已 enabled：
   - fsd 已是 `active`：只 `--no-block restart` 对应的解锁辅助单元（不重启正在运行的文件系统；用户管理器若在
     登录前很久就启动了 fsd，旧解锁窗口可能已过期）；
   - fsd 为 `inactive`/`failed`/`activating`：`--no-block start` 该挂载单元；其 `ExecStartPost` 会在 fsd 取得
     D-Bus 名称后调度解锁单元；
   - fsd 为 `deactivating`：保持不动，不撤销用户正在进行的停止。
6. 用户总线尚未就绪或单元查询返回 `unknown` 时，按 0、1、2、4、8、15 秒退避重试，直到请求被接受或约 30 s
   窗口结束；期间每次重试前都重新检查登录禁用覆盖。已被接受的 start/restart 不会被反复提交，因此不会在用户
   手动停止后“复活”服务。窗口结束仍未确认时向 stderr 输出不含账号/密钥的诊断并返回 1；否则返回 0。

该入口**不会**：enable/disable 单元、启动托盘、打开/激活/迁移 KWallet 或 Secret Keyring、弹任何钱包解锁框、
重启正在运行的挂载文件系统。托盘只由用户级 `drive-native-tray.desktop` 启动；解锁只由挂载单元的
`ExecStartPost` 或登录恢复触发的解锁辅助单元负责。

## 后台解锁与只读钱包（摘要）

- 解锁辅助单元 `drive-native-unlock.service` / `drive-native-unlock@<slot>.service` 以
  `--unlock-service` 运行，内部等待上限 **300 s**，单元 `TimeoutStartSec=330`（留出启动/停止余量）。
- 内部每 2、4、8、15 秒退避检查；读取凭据时固定 `allow_unlock=False`，即**只读**：不调用 KWallet `open()`、
  不激活未运行的 kwalletd、不迁移旧凭据、不弹窗；只读取已经由 PAM 解锁且打开的 `kdewallet`，或非交互读取
  Secret Service。后台失败/超时会写入不含凭据的诊断；超时本身以 0 退出（避免 unit 反复失败重启），
  凭据被拒绝或 Unlock 结果不明确则以 1 退出并停止自动尝试。
- 首次升级迁移必须由 GUI 完成一次：在 GUI 手动输入 NAS 密码并成功解锁后才会写入 KWallet；
  GUI 自动读取允许解锁首选后端，在条件满足时可把 Secret Service 中的旧密码 best-effort 迁移到 KWallet。
  详见 [FEDORA_KDE_KEYRING.md](FEDORA_KDE_KEYRING.md)。

## GUI 内操作

1. 打开主窗口 → 左侧导航「全局设置」（快捷键 `Ctrl+,`）→「启动」分组。
2. 勾选/取消「登录时自动启动 Drive Native（后台同步 + 托盘）」。
3. 状态行显示「已启用（N 个挂载）」「部分启用：…」「未启用…」或「状态未知…」；失败原因显示在设置页底部与主界面消息栏。
4. 新增/删除挂载后，已配置单元集合会变化：重新打开设置页会显示真实状态。新挂载在未明确关闭自启时会自动启用
   其单元（不自动创建托盘文件）；若显示「部分启用」且希望有托盘，再点一次开关即可把托盘入口与所有单元一起启用。
5. 开关处于「部分启用/未启用/状态未知」时点击表示**开启**；处于「已启用」时点击才表示**关闭**。
   因此要在“部分启用”状态下关闭自启，需先点一次开启（变为已启用），再点一次关闭；或使用下方手工命令。
   若存在用户自定义的登录禁用覆盖，设置开关不会删除它，需手工处理。

托盘自启模式（`--tray` / `--autostart` 等价）：

- 启动后只创建托盘图标并保持后台轮询，**不显示主窗口**；
- 若本会话已有 Drive Native 界面实例，托盘实例**安静退出**（退出码 0），不会把已有窗口弹到前台；
- 双击托盘图标或从菜单选择「打开主窗口」仍会正常打开界面；
- 若系统托盘不可用（例如没有托盘实现或托盘后端异常）或没有桌面会话总线，`--tray`
  模式会**立即回退显示主窗口**，并在状态消息里提示“托盘不可用，已打开主窗口”/“无法连接
  桌面会话总线，已打开主窗口”，不会出现既没有窗口也没有托盘入口的不可访问进程；
  极端情况下窗口/托盘初始化抛错时给出可见错误提示而不是静默退出；
- `--tray` 本身不恢复挂载，也不 enable 单元；登录恢复由第 1 层入口独立完成。

## 手工命令与验证

查询单元（把 `<slot>` 换成真实任务标识）：

```sh
systemctl --user is-enabled drive-native.service
systemctl --user is-enabled drive-native@<slot>.service
systemctl --user list-unit-files 'drive-native*.service'
```

检查安装的登录恢复入口与用户覆盖：

```sh
cat /etc/xdg/autostart/drive-native-login.desktop
# 应含 Exec=/usr/bin/drive-native --login-recovery；RPM 包内还可用 rpm -qf 定位
ls -l "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-login.desktop" 2>/dev/null || true
ls -l "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop" 2>/dev/null || true
```

手工开关（与 GUI 行为等价，仅在明确需要时执行）：

```sh
# 开启
systemctl --user enable drive-native.service                   # legacy 单挂载
systemctl --user enable 'drive-native@<slot>.service'          # 启用某个实例
cat "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop"
# 关闭（同时写 Hidden 覆盖；若已有覆盖则不覆盖，避免抹掉用户自定义设置）
systemctl --user disable drive-native.service 'drive-native@<slot>.service'
rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop"
override="${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-login.desktop"
[ -e "$override" ] || printf '[Desktop Entry]\nType=Application\nName=Drive Native\nHidden=true\nX-Drive-Native-Managed=true\n' > "$override"
```

端到端验证（无需重启）：

```sh
# 1) 在 GUI 打开自启后确认事实源
systemctl --user is-enabled drive-native.service
test -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop" && echo tray-ok
test -f /etc/xdg/autostart/drive-native-login.desktop && echo login-entry-ok
# 2) 手工执行登录恢复入口（不打开窗口/托盘，不访问钱包；已有界面实例也不受影响）
/usr/bin/drive-native --login-recovery; echo "login-recovery rc=$?"
# 3) 看用户服务状态和登录恢复诊断（诊断以 "Drive Native:" 开头，不含账号/密钥）
systemctl --user status drive-native.service
journalctl --user -b | grep -F 'Drive Native:' | tail -20
journalctl --user -u drive-native-unlock@<slot>.service -b --no-pager
# 4) 模拟托盘（已有界面实例时应安静退出）
/usr/bin/drive-native --tray &
```

真机登录验证：启用并写入托盘入口后注销并重新登录，应看到后台服务随登录恢复（enabled 单元）、
托盘图标出现（需要托盘文件）、主窗口不自动弹出。若只启用了单元而没有托盘文件，挂载仍应恢复，
但不会出现托盘；若启用了单元且托盘文件存在但登录后仍未恢复，先检查用户级 `drive-native-login.desktop`
是否是 `Hidden=true` 覆盖，再检查 journal。若登录后服务已启动但处于锁定/提示输入密码，属于凭据解锁流程，
不是自启开关问题（见 FEDORA_KDE_KEYRING.md）。

## 兼容性说明

- **KDE Plasma 6**：读取 `/etc/xdg/autostart` 与 `$XDG_CONFIG_HOME/autostart/*.desktop`；用户级
  `Hidden=true` 覆盖会压制系统级入口。`X-KDE-autostart-after=panel` / `X-KDE-autostart-phase=2`
  在 systemd-xdg-autostart-generator 路径下不生效，不承诺托盘先于/晚于面板；登录恢复入口与托盘相互独立。
- **GNOME**：同样读取 XDG autostart；`X-GNOME-Autostart-enabled=true` 明确表示启用。GNOME 下凭据仍走 Secret Service。
- 其他遵循 XDG Desktop Entry / autostart 规范的桌面（XFCE、Cinnamon 等）行为相同。
- 只使用**用户级** systemd（`systemctl --user`），不会写 `/etc/systemd`、不需要 root/sudo，也不启用系统级服务。
  软件包安装的 `/etc/xdg/autostart` 是桌面登录入口，不是 systemd 系统服务。
- 单元本身的 `[Install] WantedBy=default.target` 由软件包提供；设置开关只做 `enable/disable`。
- **主机 systemctl 环境隔离**：PyInstaller 冻包运行时会设置 `LD_LIBRARY_PATH`，直接继承可能让宿主
  `/usr/bin/systemctl` 加载 bundle 内的 OpenSSL 等库。GUI 的 `LoginAutostart`/`ServiceLauncher`/停止操作
  与登录恢复的 `systemctl` 调用统一通过 `prepare_systemctl()`/`systemctl_environment()` 清理该变量
  （frozen 时恢复 `LD_LIBRARY_PATH_ORIG` 或移除），避免 systemctl 失败却只显示泛化错误。可只读检查：

  ```sh
  env LD_LIBRARY_PATH=/usr/lib/drive-native/gui/_internal /usr/bin/systemctl --version
  ```

  若目标机的 systemd 不依赖更高版本 OpenSSL，该命令仍可能成功；清理仍是避免未来升级后失败的必要隔离。
- **KDE 钱包自动解锁前提**：Fedora 的 KWallet 登录解锁依赖 `pam-kwallet`（PAM 模块 `pam_kwallet5.so`）
  与对应登录管理器 PAM 配置；主包不声明该依赖，详见 FEDORA_KDE_KEYRING.md。

## 升级、卸载与清理（不会删除用户配置）

- **从旧版升级**：包会安装新的系统级 `/etc/xdg/autostart/drive-native-login.desktop`。旧版已 enabled 的单元
  不需要托盘文件也会在登录时恢复；旧版通过删除托盘文件“关闭”但单元仍 enabled 的用户，升级后这些单元会被恢复，
  如不希望如此，请在设置页执行一次关闭（写入 Hidden 覆盖并 disable 单元）。
- 升级后 `.3` 及更早的旧托盘文件若仍写着 `Icon=drive-native`，包内只提供 `drivenative.svg`；在设置页重新开启一次
  自启可刷新托盘入口。旧的 `nemo`/`gnome-keyring` 包不会被自动卸载，按需手工清理。
- 软件包卸载脚本只清理系统安装文件（以及 GIO 模块缓存），**不删除**用户的
  `$XDG_CONFIG_HOME/drive-native/**`、挂载中的数据或自启配置。卸载后系统级登录入口随包移除；用户级
  `drive-native-tray.desktop` 仍可能在登录时尝试执行不存在的程序，对系统无副作用，建议手工清理。
  如需清理：

  ```sh
  # 1) 先关闭所有挂载，再从 GUI 关闭自启（或手工执行上面的关闭命令）
  # 2) 删除用户级自启入口与覆盖（只删除这两项，不影响其他应用）
  rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop" \
        "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-login.desktop"
  # 3) 可选：删除本应用的配置（会丢失已保存挂载设置；缓存/本地数据另行确认）
  rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/drive-native"
  ```

## 故障排查

| 现象 | 检查 |
| --- | --- |
| 登录后挂载没有启动 | 对应单元是否 `is-enabled`；`cat ~/.config/autostart/drive-native-login.desktop` 是否有 `Hidden=true`/`X-GNOME-Autostart-enabled=false`；`journalctl --user -b \| grep -F 'Drive Native:'`；确认用户配置路径与 `%E`（用户 systemd 的 `XDG_CONFIG_HOME`）一致；确认环境没有 `DRIVE_NATIVE_BIN_DIR`/`DRIVE_NATIVE_INSTANCE` 等开发变量 |
| 设置页显示「已启用」但登录后未恢复 | 是否存在用户自定义的登录禁用覆盖（设置页只反映单元与托盘）；是否单元实际 `masked`/`not-found`；`systemctl --user show <unit> -p ConditionResult` |
| 设置页显示「部分启用：N/N 个挂载服务已启用；托盘自启未配置」 | 单元已 enabled，登录恢复入口仍会启动挂载；只是没有托盘。点一次开关（三态非「已启用」时点击均为开启）写入托盘入口 |
| 登录后无托盘 | 检查 `~/.config/autostart/drive-native-tray.desktop` 是否存在、`Exec` 是否可执行、`Hidden`/`X-GNOME-Autostart-enabled`；注意 `--login-recovery` 不会创建托盘；Plasma 6 不保证启动顺序 |
| 点开关无法关闭（显示部分启用） | 开关在非「已启用」状态点击表示开启；先点亮为「已启用」，再点一次关闭；或使用手工关闭命令。若存在用户自定义覆盖，需手工删除 |
| 状态显示「状态未知」 | `systemctl --user status` 是否可用；SSH/无桌面会话下没有用户 systemd 属正常现象 |
| 开关无法完全生效 / 出现 systemctl 报错 | 查看设置页错误行；`systemctl --user is-enabled <unit>`；检查是否运行冻结包且 systemctl 被 bundle 的 `LD_LIBRARY_PATH` 影响（见上）；确认 `%E` 与 GUI 的 `XDG_CONFIG_HOME` 一致 |
| 已有界面时再次启动无反应 | 预期行为：普通启动会激活已有窗口；`--tray` 模式会安静退出；`--login-recovery` 不显示窗口 |
| 登录后服务已启动但要求密码/界面显示未解锁提示 | 不是自启问题，检查 KWallet/Secret Service 与迁移；见 [FEDORA_KDE_KEYRING.md](FEDORA_KDE_KEYRING.md) |

## 回归测试

- 纯标准库（不需要 PySide6，宿主机可跑）：

  ```sh
  PYTHONPATH=desktop python3 desktop/tests/autostart_test.py
  ```

  覆盖：Exec 引号/转义、原子写入 0644、禁用删除、目录权限/符号链接拒绝、状态聚合、
  enable/disable 命令序列、`login_disabled`/`should_enable_new_mount`、隐藏覆盖保留与清理、
  `systemctl_environment`、异常收集。

- GUI offscreen（需要锁定 venv 的 PySide6；由 `scripts/test-gui.sh` 统一运行）：

  ```sh
  GUI_PYTHON=/path/to/venv/bin/python bash scripts/test-gui.sh
  ```

  其中 `autostart_test`、`autostart_gui_tests`、`login_recovery_test` 覆盖登录自启开关、QProcess 异步
  enable/disable、托盘入口、登录恢复入口（伪造 systemctl/总线/钥匙环，不触碰真实用户单元或
  `~/.config/autostart`）、无托盘升级恢复、忙碌总线重试、用户停止/关闭被尊重、禁用覆盖与升级迁移边界。
  登录自启/登录恢复相关测试通过 `DRIVE_NATIVE_SYSTEMCTL` 注入 fake systemctl，并使用临时
  `XDG_CONFIG_HOME`。
