# Dolphin（KDE Plasma 6 / KF6）同步状态叠加图标集成

面向 Fedora 45 + KDE Plasma 6 + Dolphin 26.x 的 Drive Native 同步状态显示方案。
本文档对应问题 4「Dolphin 文件管理器里看不到 Drive Native 的同步状态」，实现与
Nemo/Nautilus 的 emblems 对齐的文件图标状态徽标（overlay icons）。

## 1. 结论摘要

- 仓库新增一个 **KF6 `KOverlayIconPlugin` C++ 插件**（`desktop/dolphin/`），安装到
  `/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so` 后，Dolphin
  会在图标右下/右上角绘制 `drive-native-*` 状态徽标。
- 数据来自用户会话总线的 `org.drivenative.Client1`（默认挂载）与
  `org.drivenative.Client1.i<32 hex>`（多挂载实例）；只做只读查询
  （`GetOverview` / `GetStates`），不发动作、不激活服务、不读写挂载内文件内容。
- `getOverlays()` 是纯内存缓存查询，永不阻塞 GUI 线程；未命中时先返回空，异步批量
  查询后通过 `overlaysChanged(url, overlays)` 通知 Dolphin 刷新对应图标。
- 构建与测试完全在远端 Fedora 容器内完成，产物可复现（两种构建路径字节一致），
  状态映射已在真实运行中的 fsd 上验证。
- 打包接口已与 RPM 子包 `drive-native-dolphin` 对齐（见 §6）。

## 2. Dolphin/KIO 插件机制（已核实）

依据 Dolphin 26.08.3 源码（`src/kitemviews/kfileitemmodelrolesupdater.cpp`、
`src/kitemviews/kstandarditemlistwidget.cpp`）：

```cpp
// Dolphin 侧加载插件
const auto plugins = KPluginMetaData::findPlugins(
    QStringLiteral("kf6/overlayicon"), {}, KPluginMetaData::AllowEmptyMetaData);
for (const KPluginMetaData &data : plugins) {
    auto instance = QPluginLoader(data.fileName()).instance();
    auto plugin = qobject_cast<KOverlayIconPlugin *>(instance);
    ...
}

// 每个可见项取徽标（每次角色刷新都会调用，因此插件实现必须极快）
QStringList overlays = item.overlays();
for (KOverlayIconPlugin *it : m_overlayIconsPlugin)
    overlays.append(it->getOverlays(item.url()));

// 绘制：QIcon::fromTheme(overlay).pixmap(...)，只在 BottomLeft/TopRight/
// BottomRight 三个角各放一个，另有一个 TopLeft 角归 VCS 插件
```

因此：

| 事实 | 对实现的要求 |
| --- | --- |
| `findPlugins(..., AllowEmptyMetaData)` + `QPluginLoader` | 裸 `.so` 即可被发现，**不需要** 配套 `.json`/`.desktop`；元数据 IID 内嵌 |
| `getOverlays()` 在主线程、每个可见项、每次刷新调用 | 必须纯内存查表；禁止同步 D-Bus/文件 I/O |
| 未命中时先返回空，随后 `overlaysChanged` | 缓存 + 异步批量查询 + 去抖 |
| 每个文件最多 3 个 overlay（本插件只产生 1 个） | 与 Nemo 的单个 emblem 对齐 |
| `QIcon::fromTheme(name)` 渲染 | 图标名必须能被 KDE 主题解析；主包 hicolor 的 `drive-native-*` 已满足 |
| 插件实例在 Dolphin 进程内长期存在 | 缓存与结构必须有上限，不能无界增长 |

`KOverlayIconPlugin` 的接口契约（<https://api.kde.org/koverlayiconplugin.html>）：

- `QStringList getOverlays(const QUrl &url)`：纯虚函数，主线程调用，**不得阻塞**。
- `void overlaysChanged(const QUrl &url, const QStringList &overlays)`：信息就绪后
  发射，Dolphin 收到后只对当前可见项重新取一次 `getOverlays()`。
- 安装宏：`kcoreaddons_add_plugin(<target> SOURCES ... INSTALL_NAMESPACE "kf6/overlayicon")`
  链接 `KF6::KIOCore`。

## 3. 交付文件

```
desktop/dolphin/
├── CMakeLists.txt                    # KF6 插件 + 测试 harness 构建
├── drive_native_overlay.cpp          # 插件实现（缓存/异步 D-Bus/信号/防御）
└── tests/
    ├── dolphin_overlay_harness.cpp   # QPluginLoader 加载与行为验证 harness
    ├── fake_fsd.py                   # 离线假 fsd（schema 1 D-Bus 服务）
    └── run-tests.sh                  # 离线测试套件（dbus-run-session + 假 fsd）
scripts/build-dolphin-plugin.sh       # 可复现构建脚本（host / podman 两种模式）
notes/dolphin/                        # 研究笔记、证据日志、证据采集脚本
```

## 4. 依赖

编译依赖（Fedora 45 实测版本）：

| 包 | 版本（实测） | 用途 |
| --- | --- | --- |
| `cmake` | 4.3.0 | 构建 |
| `gcc-c++` | 16.2.1 | C++17 编译器 |
| `qt6-qtbase-devel` | 6.11.2 | `Qt6::Core`、`Qt6::DBus` |
| `kf6-kio-devel` | 6.32.0 | `KF6::KIOCore`、`KOverlayIconPlugin` 头文件 |
| `kf6-kcoreaddons-devel` | 6.32.0 | `kcoreaddons_add_plugin` 宏 |
| `extra-cmake-modules` | 6.32.0 | `FindKF6.cmake`（多组件 `find_package(KF6 ...)` 必需） |

测试额外依赖（仅测试 harness / fake daemon 需要，不进 RPM）：
`dbus-tools`（`dbus-run-session`）、`python3-dbus`、`python3-gobject`。

运行时依赖（由 rpmbuild 自动生成 soname Requires，显式声明见 §6）：
`kf6-kio-core-libs`（`libKF6KIOCore.so.6`）、`libQt6Core`、`libQt6DBus`。
图标依赖主包已安装的
`/usr/share/icons/hicolor/scalable/emblems/drive-native-{local,pinned,online,pending,sync,error}.svg`。

> Fedora 提示：`find_package(KF6 COMPONENTS CoreAddons KIO)` 依赖 ECM 的
> `FindKF6.cmake`，因此必须先 `find_package(ECM REQUIRED NO_MODULE)` 并把
> `${ECM_MODULE_PATH}` 加入 `CMAKE_MODULE_PATH`；只装 `kf6-kio-devel` 而漏装
> `extra-cmake-modules` 时 configure 会报 “Could not find a package configuration
> file provided by KF6”。

## 5. 构建

### 5.1 推荐：构建流水线容器内（纯 cmake，不嵌套 podman）

```bash
podman run --rm --userns=keep-id \
    -v "$REPO":/src:ro,Z -v "$OUT":/out:Z \
    dn-builder-f40 bash /src/scripts/build-dolphin-plugin.sh /out/dolphin
```

镜像内需已安装 §4 的编译依赖；脚本检测到 KF6 头文件后走 `host` 分支，只执行
`cmake -S desktop/dolphin -B <out>/build` 与 `cmake --build`。

### 5.2 独立验证：宿主只有 podman 时自动起容器

```bash
scripts/build-dolphin-plugin.sh /absolute/output/dir
# 无 KF6 头文件时自动 podman：镜像默认 registry.fedoraproject.org/fedora:40，
# 可用 DRIVE_NATIVE_DOLPHIN_IMAGE / _ENGINE=podman / _CONTAINER 覆盖
```

### 5.3 输出契约

| 路径 | 说明 |
| --- | --- |
| `<out>/libdrive_native_dolphin.so` | **RPM staging 只取这个文件** |
| `<out>/build/` | CMake 中间产物 |
| `<out>/tests/dolphin_overlay_harness` | 验证 harness，**不安装、不进 RPM** |

脚本在 stdout 打印 `OUTPUT_PLUGIN / OUTPUT_SIZE / OUTPUT_SHA256 / OUTPUT_HARNESS /
OUTPUT_GLIBC_MAX`，可直接被 CPI 编排脚本解析。环境变量：`_ENGINE`（auto|host|
podman）、`_IMAGE`、`_CONTAINER`、`_BUILD_TYPE`、`_TESTS=ON|OFF`、`_STRIP=1`、
`_JOBS`、`_CLEAN=1`、`_PACKAGES`。

### 5.4 实测产物与可复现性

| 构建环境 | 产物 | SHA256 |
| --- | --- | --- |
| cao-emhd Fedora 45 容器（KF6 6.32 / Qt 6.11.2 / GCC 16.2.1，本仓库构建） | 202,656 B | `188b731a6eb4b2199525765f503497b5ad59de276f162d6c463160bc262ffad9` |
| 同一源码 host 模式 vs 脚本 podman 兜底模式 | 字节一致 | 同上 |
| build-engineer Fedora 40 容器（KF6 6.13 / Qt 6.8.2 / GCC 14.2.1，发布用） | 198,192 B | `493a2150e607fbbd899711f31117e70af147aa01cea045baa0b1bf0c38aeb489` |

两者 `objdump -T` 的最高 GLIBC 符号版本均为 **GLIBC_2.14**（远低于 Fedora 40 的
2.39），满足 Fedora 40+/RHEL 10+ 目标；不同编译器/KF6 版本导致字节不同属预期，
行为测试覆盖同一份源码。发布 RPM 采用 F40 容器产物。

## 6. 安装与打包接口（与 rpm-packager 约定）

| 项 | 值 |
| --- | --- |
| 安装路径 | `/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so` |
| 子包名 | `drive-native-dolphin` |
| 文件清单 | 仅上述 `.so`（无 JSON/desktop/translations/helper 库） |
| Requires | `kf6-kio-core-libs`（或依赖 rpm 自动生成的 `libKF6KIOCore.so.6()(64bit)`）；`drive-native`（同 EVR） |
| Supplements | `dolphin`（反向弱依赖：包进入启用的仓库后 dnf 可能自动带入，但不保证；本批独立 RPM 文件安装无法解析该弱依赖，必须显式安装子包） |
| 主包关系 | 主包仅 `Suggests: drive-native-dolphin` |
| 图标 | 由主包 hicolor emblems 提供，子包不重复打包 |
| staging | `scripts/stage-linux.sh`：第 3 个参数或 `DRIVE_NATIVE_DOLPHIN_PLUGIN=<abs so>`；默认探测 `$build/dolphin/libdrive_native_dolphin.so`；`DRIVE_NATIVE_REQUIRE_DOLPHIN=1` 缺插件硬失败 |

> 注意：Fedora 上的 KIO 拆包，运行时库由 `kf6-kio-core-libs` 提供，`kf6-kio`
> 不是可依赖的运行时包名。

> 图标命名注意：emblem 必须以项目唯一前缀 `drivenative-` 命名。Qt 的图标查找实现了
> Icon Theme Specification 的「短横线回退」规则（在真实 KDE 会话中对非 MimeTypes 上下文
> 生效）：`drive-native-local` 会依次回退到 `drive-native`、`drive`，而 Breeze 主题恰好
> 有 `drive`（硬盘图标），结果 Dolphin 角标和应用菜单图标都会显示成 Breeze 的硬盘图标。
> 因此插件与共享 provider 只允许返回 `drivenative-local|pinned|online|pending|sync|error`；
> `run-tests.sh` 的 icon-name guard 会在出现旧前缀时失败。

## 7. 运行时数据流

```
Dolphin (GUI 线程)
  └─ getOverlays(url)                     ← 每个可见项、每次刷新
       ├─ 命中缓存 → 直接返回 QStringList{drive-native-*}   （微秒级）
       ├─ 未命中   → 入队，返回空；40ms 后批量查询
       └─ 路径不属于任何已知挂载根 → 返回空
  ┌────────────────────────────────────────────────────────────┐
  │ 插件（同一进程，GUI 线程，全部异步 QDBusPendingCall）        │
  │ 1. ListNames → 发现 org.drivenative.Client1[.i<32hex>]      │
  │ 2. 每个服务 GetOverview() → mount / connection / preview_only│
  │ 3. 路径按「最长匹配挂载根」归属到服务                        │
  │ 4. GetStates(as) 批量（≤256/次，单服务并发 ≤2，3s 超时）     │
  │ 5. JSON 防御解析 → 状态映射 → 更新缓存                       │
  │ 6. 结果变化 → overlaysChanged(url, icons) → Dolphin 刷新     │
  │ 7. StatusChanged/StatusChanged2 → 400ms 去抖 → 缓存置脏+重查  │
  │ 8. 25s 维护定时器：失败重试、overview 刷新、遗漏补偿          │
  └────────────────────────────────────────────────────────────┘
  D-Bus: 会话总线，调用均 setAutoStartService(false)（绝不拉起 daemon）
```

关键设计点：

- **冷启动**：Dolphin 首次询问时挂载根可能还没拿到。插件记录最近询问过的路径
  （上限 4096），`GetOverview` 成功后回放这些路径，保证图标稍后自动出现而无需刷新目录。
- **多挂载**：同时支持默认服务与 `.i<slot>` 实例；路径归属取最长挂载根。更深的新挂载
  出现后，旧缓存条目会按新 owner 重新查询（不依赖 45s 软 TTL）。
- **有界缓存**：路径状态缓存 4096 条、最近询问路径 4096 条、待查询 4096 条；
  超限按最旧淘汰，长时间运行的 Dolphin 不会累积内存。
- **无阻塞/无写操作**：`getOverlays()` 只做哈希查找；D-Bus 全部 `asyncCall`；
  不读文件内容、不列目录、不写任何文件、不发 `SetPinned/ReleaseSpace/RetryDownloads`。
- **离线/异常降级**：无会话总线 → 只记一条日志后保持空；无服务 → 空；
  `GetOverview` 非法/超时 → 不产生映射（空）；挂载根已建立但 `GetStates`
  超时或条目缺失 → `drivenative-error`，12s 后自动重试。

## 8. 状态映射表（与 Nemo/Nautilus 共用一套，`desktop/filemanager/drive_native_provider.py` 的 `STATES`）

| Drive Native status | 徽标图标名 | 视觉含义 |
| --- | --- | --- |
| `local_complete` | `drivenative-local` | 本地可用 |
| `pinned_complete` | `drivenative-pinned` | 已固定 |
| `online_only` / `mixed` | `drivenative-online` | 仅在线 / 部分本地可用 |
| `downloading` / `updating` / `pinning` | `drivenative-sync` | 正在下载/更新/固定 |
| `initializing` / `not_summarized` / `download_retry` / `update_retry` / `pending_upload` | `drivenative-pending` | 预览/待同步/将重试 |
| `download_failed` / `update_failed` / `conflict` | `drivenative-error` | 失败/冲突，需要处理 |
| 未知状态字符串（前向兼容兜底） | `drivenative-error` | 与 Nemo provider 的 `STATES.get(..., error)` 一致 |
| `GetStates` 条目缺失 / `error` 非空 | `drivenative-error` | 状态读取失败 |
| 路径在任何挂载根之外、非 `file://`、缓存未命中首调 | `（空）` | 不显示徽标 |

`connection != "online"` 时：Nemo provider 会在文本列追加“未连接同步”，Dolphin overlay
没有 tooltip 能力，本插件保持仅按状态显示徽标（见 §11 限制）。

## 9. 验证方法

### 9.1 离线测试套件（无需真实 daemon，可进 CI）

```bash
desktop/dolphin/tests/run-tests.sh <out>/libdrive_native_dolphin.so \
    [<out>/tests/dolphin_overlay_harness]
```

在 `dbus-run-session` 私总线里用 `tests/fake_fsd.py` 模拟 schema 1 服务，覆盖：

1. QPluginLoader 加载、IID 元数据、`qobject_cast<KOverlayIconPlugin*>`；
2. 无会话总线 / 空会话总线：`getOverlays` 返回空、不崩溃、不阻塞；
3. 全部 13 种状态 → 徽标映射 + 未知状态/缺失条目 → error；根外路径 → 空；
4. `StatusChanged` 后 sync → local 异步刷新序列；
5. 双挂载（`.i<32hex>`）嵌套时最长挂载根生效；
6. `GetOverview` 返回非法 JSON 时安全忽略。

实测：`6 passed, 0 failed`（见工作区 `notes/dolphin/evidence/dolphin-tests.log`）。

### 9.2 真实 fsd 验证（cao-emhd，只读）

在 cao-emhd 宿主（Fedora 45 KDE，fsd 用户服务运行中）直接运行 harness：

```bash
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
export XDG_RUNTIME_DIR=/run/user/1000
OUT=~/work/dn-dolphin/out
$OUT/tests/dolphin_overlay_harness $OUT/libdrive_native_dolphin.so \
    --path "/home/user/DriveMounts/Personal_Sync/example.md" \
    --expect drivenative-local
```

也可在 rootless 容器内挂宿主会话总线复现（任务书要求的方法）：

```bash
podman run --rm --userns=keep-id --security-opt label=disable \
    -v /run/user/1000:/run/user/1000 -v "$OUT":/out \
    -e XDG_RUNTIME_DIR=/run/user/1000 \
    -e DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus \
    localhost/dn-dolphin-kf6-build:fc45 \
    bash -lc "/out/tests/dolphin_overlay_harness /out/libdrive_native_dolphin.so \
        --path /home/user/DriveMounts/Personal_Sync/example.md \
        --expect drivenative-local --wait-ms 8000"
```

真实数据实测（工作区 `notes/dolphin/evidence/real-bus-evidence.log`，该证据目录在仓库外、不随提交发布）：
`local_complete` → `drivenative-local`、挂载根 `mixed` → `drivenative-online`、
挂载根外路径 → 空；6 个 `drive-native-*` 图标名在 hicolor 主题中均可解析并渲染
（`--check-icons --require-icons` PASS）。

### 9.3 Dolphin 窗口可视化验收（主机安装 RPM 后人工执行）

1. `sudo dnf install ./drive-native-0.1.0~dev20261203.1-1.*.rpm ./drive-native-dolphin-*.rpm`
   （本批独立 RPM 文件必须显式安装插件子包；`Supplements: dolphin` 只在子包可从仓库解析时
   可能自动带入，不作为验收依据，见 §6 说明）。
2. 确认文件与依赖：
   ```bash
   rpm -qpl /usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so 2>/dev/null || \
   rpm -qlp drive-native-dolphin-*.rpm
   rpm -qpR drive-native-dolphin-*.rpm | grep -E 'kf6-kio|KF6KIO'
   ```
3. **完全退出并重启 Dolphin**（插件在视图创建时加载）：`killall dolphin` 后重新打开。
4. 打开 `~/DriveMounts/Personal_Sync`，应看到状态徽标：
   - 本地可用文件 → 绿色/本地徽标（`drivenative-local`）
   - 仅在线文件 → 在线徽标（`drivenative-online`）
   - 正在同步中的文件 → 同步徽标（`drivenative-sync`）
5. 想确认插件被加载，可临时开日志：
   ```bash
   QT_LOGGING_RULES='drive_native.dolphin.debug=true' dolphin
   # 终端应出现 drive_native.dolphin: mount overview ... 等日志
   ```
6. 若徽标不出现，按序排查：`ls /usr/lib64/qt6/plugins/kf6/overlayicon/`
   → Dolphin 版本是否 KF6（Plasma 6）→ `busctl --user list | grep drivenative`
   → 图标是否安装（`ls /usr/share/icons/hicolor/scalable/emblems/drive-native-*`）
   → 卸载/重装后重启 Dolphin。

> 图标视觉由主包 SVG 决定；不同图标主题（Breeze/Dark）下都会经 hicolor 回退解析。
> KDE 的图标缓存 / 主题切换不影响插件本身，重启 Dolphin 即可。

## 10. 资源与性能

- 冷启动每个挂载点最多 1 次 `GetOverview`；随后按需批量 `GetStates`（≤256 路径/次，
  单服务最多 2 个并发请求，40ms 合批）。
- 状态信号到达后 400ms 去抖，只重查最近询问过的路径（每 tick ≤256，按最近使用排序）。
- 稳态空转：无可见项时无任何 D-Bus 调用；`getOverlays()` 为哈希查找。
- 缓存上限 4096 条，单条 < ~100B（路径 + 1 个图标名 + 时间戳）。

## 11. 已知限制与风险

1. **Dolphin 每项最多 3 个 overlay 角位**（BottomLeft/TopRight/BottomRight，TopLeft 归
   VCS 插件）；本插件每项只产生 1 个徽标，与 Nemo 行为一致。
2. **没有 tooltip**：Dolphin overlay 只能显示图标，无法像 Nemo 文本列那样提示
   “未连接同步/具体错误原因”。`connection != online` 时图标仍按最后状态显示。
3. **错误徽标语义较粗**：与 Nemo provider 对齐——`GetStates` 超时/缺失条目也显示
   `drivenative-error`（12s 后自动重试）。若 daemon 长时间卡顿，可能短暂出现红色徽标。
4. **挂载根为 `/` 的保护**：插件拒绝 `mount == "/"`（否则全盘都会匹配）；Drive Native
   实际不挂载到根，属防御性限制。
5. **多挂载嵌套**：取最长匹配根；若两个服务返回相同根，按服务名迭代顺序取先者
   （实际 fsd 不会出现）。
6. **Dolphin/KF6 版本要求**：`KOverlayIconPlugin` 自 KF5 5.16 起存在，KF6 版本在
   Plasma 6 / Dolphin 24+ 可用；RHEL 10 的 KF6 也可用。Ubuntu 20.04 等没有 KF6 的
   发行版不适用（本插件不参与 deb 构建）。
7. **图标尺寸**：Dolphin 对小图标（16px 列表）绘制的 overlay 只有 8–16px；SVG 可缩放，
   但视觉细节以主包图标设计为准。
8. **Dolphin 需要重启**：插件在每个 `KFileItemModelRolesUpdater` 构造时加载，安装/升级后
   必须重启 Dolphin（或重新登录）才生效。
9. **打包依赖名**：Fedora 的 KIO 拆分包，运行时是 `kf6-kio-core-libs`；不要写成不存在的
   `kf6-kio`（`kf6-kio-devel` 才提供头文件）。

## 12. 可选延伸：Dolphin 右键菜单（设计说明，未实现）

若后续要补齐与 Nemo 一致的右键动作（固定/取消固定/释放空间/重试下载），建议新增
独立的 KF6 `KAbstractFileItemActionPlugin` 插件（安装到 `kf6/kfileitemaction/`，IID 例
`org.kde.kfileitemaction.drivenative`），与 overlay 插件分离，避免让主线程路径查询
承担动作逻辑：

- `actions(const KFileItemList &items, QWidget *parentWidget, ...)` 返回 `QList<QAction*>`；
  仅当所有选中路径都位于某个已知挂载根下时显示 “Drive Native” 子菜单；
- 动作通过异步 `QDBusMessage` 调用 `SetPinned(s,b)` / `BeginReleaseSpace(as)` /
  `RetryDownloads(s)`（与 `desktop/filemanager/drive_native_provider.py` 相同协议），
  成功后发 `Notifications` 提示并等待 `StatusChanged` 自然刷新图标；
- `preview_only == true` 时不显示写动作；菜单回调禁止同步阻塞；
- 需与 Nemo 菜单文案/图标保持一致，且不改变现有插件的行为。

## 13. 证据索引

证据保存在工作区的 `notes/dolphin/` 目录（与 `repo-fedora/` 同级，**不在仓库内**，
因此不会进入提交或 RPM）。目录内容：

| 文件 | 内容 |
| --- | --- |
| `README.md` | 研究过程、API 结论、复现命令、未决项 |
| `evidence/real-bus-evidence.log` | 真实 fsd 只读验证（协议原文、harness 输出、容器挂总线） |
| `evidence/dolphin-tests.log` | 离线测试套件 6/6 通过完整日志 |
| `evidence/build-fedora45-container.log` | cao-emhd F45 容器完整构建日志与产物哈希 |
| `evidence/build-env.txt` | 构建容器软件包版本 |
| `collect-cao-emhd-evidence.sh` | 证据采集脚本（可重跑，只读） |
