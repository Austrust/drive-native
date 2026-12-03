# 登录自启：后台同步 + 托盘

本文说明 GUI「全局界面设置 → 启动」里的**登录自启**开关做什么、事实源在哪、如何手工验证和清理。
适用 Fedora KDE Plasma 6 / GNOME 等遵循 XDG autostart 的桌面；不涉及系统级 systemd 单元。

## 用户可见行为

- 开关文案：**「登录时自动启动 Drive Native（后台同步 + 托盘）」**，三态显示：
  - **已启用**（选中）：所有已配置挂载的后台同步服务与托盘都会随登录启动；
  - **部分启用**（半选）：只有部分挂载服务已启用，或托盘入口缺失/部分单元状态未知；
  - **未启用**（未选中）：登录后不会自动启动后台同步或托盘；
  - **状态未知**（半选）：读不到 `systemctl --user` 状态（例如没有用户 systemd 会话）。
- 启用动作（两项都做）：
  1. 对每个已配置挂载执行 `systemctl --user enable <单元>`：
     - 单挂载（legacy）：`drive-native.service`
     - 多挂载实例：`drive-native@<slot>.service`（`<slot>` 为 32 位十六进制任务标识）
  2. 写入用户级 XDG autostart 文件，登录后执行 `/usr/bin/drive-native --tray`（只驻留托盘，不弹主窗口）。
- 关闭动作：对同一批单元执行 `systemctl --user disable`，并删除 autostart 文件。
  **关闭不会停止当前正在运行的同步服务**，只撤销“登录时自动启动”。
- 单元缺失（例如只配置了实例挂载、没有 legacy 单元）不会中断其余单元；错误会显示在设置页
  与主界面消息栏。托盘文件写入失败也会以可读错误显示。
- 状态是**实时读取**的：打开设置页、切换挂载集合或点开关后都会重新查询，不会把状态写进
  `gui-settings.json`。

## 事实源与文件位置

| 内容 | 位置 | 说明 |
| --- | --- | --- |
| 后台单元启用状态 | `systemctl --user is-enabled drive-native.service` / `drive-native@<slot>.service` | 唯一事实源，登录由 systemd 用户实例拉起 |
| 托盘自启入口 | `$XDG_CONFIG_HOME/autostart/drive-native-tray.desktop`（默认 `~/.config/autostart/drive-native-tray.desktop`） | KDE、GNOME 等桌面登录时读取 |
| GUI 偏好 | `$XDG_CONFIG_HOME/drive-native/gui-settings.json` | **不保存**自启开关，避免两份真相 |

托盘自启文件由 GUI 原子写入（临时文件 + `rename`，权限 `0644`），样例：

```ini
[Desktop Entry]
Type=Application
Version=1.0
Name=Drive Native
Comment=登录后自动启动后台同步服务与系统托盘
Exec=/usr/bin/drive-native --tray
Icon=drive-native
Terminal=false
Categories=Network;FileTransfer;
StartupNotify=false
X-GNOME-Autostart-enabled=true
X-KDE-autostart-after=panel
X-KDE-autostart-phase=2
X-Drive-Native-Managed=true
```

- `Exec` 使用固定的 `/usr/bin/drive-native`（发行包 wrapper，会透传参数到 GUI 可执行文件）；
  该文件不存在时回退到当前 GUI 可执行文件路径，并按 Desktop Entry 规范加引号、转义
  `"` `` ` `` `$` `\`，字面 `%` 写成 `%%`。
- `X-GNOME-Autostart-enabled=true` 供 GNOME 识别；`X-KDE-autostart-after=panel` /
  `X-KDE-autostart-phase=2` 让 KDE 在 Plasma 面板就绪后再启动托盘（避免托盘图标竞争）。
- 文件仅属于当前用户；自启目录为当前用户私有（不存在时以 `0700` 创建）。

## GUI 内操作

1. 打开主窗口 → 左侧导航「全局设置」（快捷键 `Ctrl+,`）→「启动」分组。
2. 勾选/取消「登录时自动启动 Drive Native（后台同步 + 托盘）」。
3. 状态行显示「已启用（N 个挂载）」「部分启用：…」「未启用…」或「状态未知…」；
   失败原因显示在设置页底部与主界面消息栏。
4. 新增/删除挂载后，已配置单元集合会变化：重新打开设置页会显示真实状态；若新增挂载后
   显示「部分启用」，再点一次开关即可把新挂载的单元一起启用。

托盘自启模式（`--tray` / `--autostart` 等价）：

- 启动后只创建托盘图标并保持后台轮询，**不显示主窗口**；
- 若本会话已有 Drive Native 界面实例，托盘实例**安静退出**（退出码 0），不会把已有窗口
  弹到前台；
- 双击托盘图标或从菜单选择「打开主窗口」仍会正常打开界面；
- 若系统托盘不可用（例如没有托盘实现或托盘后端异常）或没有桌面会话总线，`--tray`
  模式会**立即回退显示主窗口**，并在状态消息里提示“托盘不可用，已打开主窗口”/“无法连接
  桌面会话总线，已打开主窗口”，不会出现既没有窗口也没有托盘入口的不可访问进程；
  极端情况下窗口/托盘初始化抛错时给出可见错误提示而不是静默退出。

## 手工命令与验证

查询单元（把 `<slot>` 换成真实任务标识）：

```sh
systemctl --user is-enabled drive-native.service
systemctl --user is-enabled drive-native@<slot>.service
systemctl --user list-unit-files 'drive-native*.service'
```

手工开关（与 GUI 行为等价）：

```sh
systemctl --user enable drive-native.service                   # 启用 legacy 单挂载
systemctl --user enable 'drive-native@<slot>.service'          # 启用某个实例
systemctl --user disable drive-native.service 'drive-native@<slot>.service'
cat "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop"
```

端到端验证（无需重启）：

```sh
# 1) 在 GUI 打开自启后确认两处事实源
systemctl --user is-enabled drive-native.service
test -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop" && echo tray-ok
# 2) 模拟登录入口（会启动托盘实例；已有界面实例时应安静退出）
/usr/bin/drive-native --tray &
# 3) 看用户服务状态
systemctl --user status drive-native.service
journalctl --user -u drive-native.service --since '5 min ago'
```

真机登录验证：启用后注销并重新登录，应直接出现托盘图标、后台服务为 `active (running)`，
主窗口不会自动弹出。若启用后登录仍提示解锁/重输密码，属于凭据解锁流程问题，不是自启开关问题。

## 兼容性说明

- **KDE Plasma 6**：读取 `$XDG_CONFIG_HOME/autostart/*.desktop`；`X-KDE-autostart-after=panel`
  保证面板已就绪，托盘图标不会因面板尚未加载而丢失。
- **GNOME**：同样读取 XDG autostart；`X-GNOME-Autostart-enabled=true` 明确表示启用。
- 其他遵循 XDG Desktop Entry / autostart 规范的桌面（XFCE、Cinnamon 等）行为相同。
- 只使用**用户级** systemd（`systemctl --user`），不会写 `/etc/systemd`、不需要 root/sudo，
  也不启用系统级服务。
- 单元本身的 `[Install] WantedBy=default.target` 由软件包提供；本开关只做 `enable/disable`。

## 卸载与清理（不会删除用户配置）

软件包卸载脚本只清理系统安装文件（以及 GIO 模块缓存），**不删除**用户的
`$XDG_CONFIG_HOME/drive-native/**`、挂载中的数据或自启配置。卸载后即使 autostart 文件仍在，
登录时桌面执行 `/usr/bin/drive-native --tray` 会因程序不存在而失败，对系统无副作用；如需清理：

```sh
# 1) 先关闭所有挂载，再从 GUI 关闭自启（或手工执行）
systemctl --user disable drive-native.service 'drive-native@<slot>.service'
# 2) 删除托盘自启文件（只删除这一项，不影响其他应用）
rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/drive-native-tray.desktop"
# 3) 可选：删除本应用的配置（会丢失已保存挂载设置；缓存/本地数据另行确认）
rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/drive-native"
```

## 故障排查

| 现象 | 检查 |
| --- | --- |
| 状态显示「状态未知」 | `systemctl --user status` 是否可用；SSH/无桌面会话下没有用户 systemd 属正常现象 |
| 开关无法完全生效 | 查看设置页错误行；对报错单元执行 `systemctl --user is-enabled <unit>` |
| 登录后无托盘 | 检查 autostart 文件是否存在、`Exec` 路径是否可执行；`journalctl --user -b \| grep -i drive` |
| 登录后服务未启动 | `systemctl --user status <unit>`、`journalctl --user -u <unit>`；确认单元文件由软件包安装 |
| 已有界面时再次启动无反应 | 预期行为：普通启动会激活已有窗口；`--tray` 模式会安静退出 |

## 回归测试

- 纯标准库（不需要 PySide6，宿主机可跑）：

  ```sh
  PYTHONPATH=desktop python3 desktop/tests/autostart_test.py
  ```

  覆盖：Exec 引号/转义、原子写入 0644 与幂等、禁用删除、目录权限/符号链接拒绝、
  状态聚合（全启用/部分/未启用/状态未知/单元缺失）、enable/disable 命令序列、异常收集。

- GUI offscreen（需要锁定 venv 的 PySide6）：

  ```sh
  GUI_PYTHON=/path/to/venv/bin/python bash scripts/test-gui.sh
  # 单跑：临时 XDG 目录 + offscreen + fake systemctl
  PYTHONPATH=desktop QT_QPA_PLATFORM=offscreen \
    /path/to/venv/bin/python desktop/tests/autostart_gui_tests.py
  ```

  覆盖：设置页三态开关与真实状态刷新、QProcess 异步 enable/disable 与错误显示、
  部分启用/未知状态、`--tray` 不弹主窗口、已有实例时安静退出。测试通过
  `DRIVE_NATIVE_SYSTEMCTL` 注入 fake systemctl，始终使用临时 `XDG_CONFIG_HOME`，
  不触碰真实用户单元或 `~/.config/autostart`。
