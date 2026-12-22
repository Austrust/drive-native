# RPM 打包与 Fedora/RHEL 整合

本文记录 `drive-native` 的 RPM 打包方式、目标发行版与实测基线、依赖映射、构建/安装流程及未验证范围。当前状态：**开发版打包实验（0.1.0~dev20261222.1）**，RPM 是新增交付格式，未经过 Fedora/RHEL 发行流程，**未签名**。本版新增包级 XDG 登录恢复入口、后台只读钱包、300 s/330 s 解锁窗口与宿主机 `systemctl` 环境隔离；本版候选的构建/安装验证尚未完成（§8.6）。上一版 `.3` 的 Ubuntu rpmbuild 记录见 §8.2；`.2` 的真实 Fedora 45 KDE 主机验收（§8.3）与图标修复（§8.4）仍是历史记录，不代表本版候选已通过；RHEL、签名/仓库场景与长时间运行仍未验证。程序源码与安装树不区分包格式（见 [PACKAGING.md](PACKAGING.md)）：主包把可选的 Nemo/Nautilus/Dolphin 文件管理器集成拆成独立包（主包只 `Suggests`），安装主包不会通过 dnf 弱依赖拉入 Nemo；`.deb` 采用同一模型（`drive-native-nemo` / `drive-native-nautilus` 可选二进制包，见 §5.4）。唯一验收状态仍是 [DELIVERY_GATES](../DELIVERY_GATES.md)；.deb 与桌面验收记录见 [UBUNTU_INTEGRATION.md](UBUNTU_INTEGRATION.md)。

## 1. 目标发行版与实测基线

RPM 由 Ubuntu 24.04 构建机上的 `rpmbuild 4.18.2` 组装，载荷来自与 `.deb` 相同的 source commit 和同一套 build/staging 脚本（独立构建实例），因此运行时下限由该 staging 树的 ELF 决定，而不是由 rpmbuild 版本决定。实测（workstation202611，Ubuntu 24.04.5，glibc 2.39）：

| 载荷 | 实测 glibc 符号下限 | 依据 |
|---|---:|---|
| `drive-native-fsd` | **2.39** | `pidfd_getpid` / `pidfd_spawnp` |
| `drive-native-worker`、`drive-native-setup` | 2.38 | `__isoc23_sscanf` |
| `libdrive-native-probe.so`（GIO 模块） | 2.33 | 非版本化符号扫描 |
| GUI onedir（178 个 ELF；整棵 staging 182 个） | 2.38 | bundled libpython3.12 等 |
| **整包实际要求** | **glibc ≥ 2.39** | 取各载荷上限 |

由此确定：

- **支持：Fedora 40+ 与 RHEL 10+（x86_64）**。Fedora 40 / RHEL 10 的 glibc 均为 2.39，是下限；更新的 Fedora 向后兼容。
- **不支持：RHEL 8（glibc 2.28）、RHEL 9（glibc 2.34）**，也不承诺任何更老的发行版。EL8/EL9 上表现为启动时 GLIBC 符号版本错误。
- 同一构建机的 `.deb` 面向 Ubuntu 24.04 / Mint 22 兼容环境，不受 RPM 目标限制影响；不要据此宣称"通用 Linux"支持。
- 包为 `x86_64` 单架构；未做 aarch64 交叉打包。

## 2. 与 .deb 的关系：同一源码与 staging 脚本，独立构建实例

RPM **不重新编译**，也**不复用 debian/ 的控制文件**。`.deb` 与 `.rpm` 使用同一 source commit 和同一套构建与布局脚本：

```
scripts/build-linux.sh  <build>          cargo release bins + gio 模块 + PyInstaller GUI
        │
scripts/stage-linux.sh  <build> <stage>  安装树（/usr/lib/drive-native、/usr/bin、...）
        │
        ├── debian/rules (dh) ──────────► .deb
        └── scripts/build-rpm.sh <out> ─► 重定位 gio 模块 ─► rpmbuild -bb ─► .rpm
```

好处是安装布局、文档内容（`stage-docs.py` 生成 `SOURCE_COMMIT`/`BUILD_VERSION`）、GIO 模块和 GUI bundle 只有一处定义，不会出现 deb 与 rpm 布局漂移。

两者的关系是**同一输入、独立构建实例**：程序源码、安装树与主包 payload 文件集合一致（Debian 包另有 `changelog.Debian.gz`/`copyright`），**.deb 与 .rpm 的原生二进制与 PyInstaller bundle 不保证逐字节相同**——两者由不同构建过程生成：原生二进制在打包时的 strip/build-id 处理后可能不同，PyInstaller 归档也会带时间戳/元数据；本发布的逐文件实测对照记录在 `VALIDATION.json` 的 `packaging_validation.rpm_deb_payload_diff`。**两种格式使用同一可选集成模型**：主包只保留共享 provider 与状态图标，Nemo/Nautilus/Dolphin 集成分别进入各自的可选包（RPM 子包 / deb 二进制包，详见 §4.4 与 [PACKAGING.md](PACKAGING.md)）；差别只在包管理器元数据与目标发行版工具链（Ubuntu 24.04 为 KF5，暂不构建 Dolphin 插件 deb 包）。staging 树仍是一套（`stage-linux.sh` 始终写入 Nemo/Nautilus 扩展，Dolphin 插件按参数可选）。

**版本号约定**　`debian/changelog`、RPM `Version` 和包内 `BUILD_VERSION` 共用 `0.1.0~dev20261222.1`。GitHub 发布附件的文件名可能将 `~` 转成 `.`。包管理器按包内版本排序，保留 `~` 才能保证开发版低于同版本号的正式版。

`packaging/rpm/drive-native.spec` 是"预 staging 模式"：

- 无 `Source`、无 `BuildRequires`、`%prep`/`%build` 为空，`rpmbuild` 只执行 `%install` 拷贝与打包；
- staging 树由 `--define '_stagedir <绝对路径>'` 传入，默认 `%{_topdir}/stage`；
- `%check` 校验 `BUILD_VERSION` 与 spec `Version` 完全一致、`SOURCE_COMMIT` 为 40 位十六进制，并检查登录恢复入口的 `Exec`；因此 **必须先 bump `debian/changelog`**（`stage-docs.py` 从 changelog 取版本，写入上游形式 `0.1.0~dev20261222.1`）。

RPM 打包路径**不重复运行测试**：`debian/rules` 的 `dh_auto_test`（全量 `cargo test` + GUI 回归）仍是发布测试门禁；`scripts/build-rpm.sh` 只做构建、打包与内容自检。

## 3. 构建

### 3.1 前置条件

- Ubuntu 24.04 构建机（与 .deb 相同）：Rust 1.89+、`debian/control` 的构建依赖、`pkg-config`、`libglib2.0-dev`；
- `rpm` / `rpmbuild`（Ubuntu 24.04 自带 4.18.2）、`rpm2cpio`、`cpio`、`binutils`（`strip`/`objdump`）；
- GUI 构建虚拟环境：`bash scripts/prepare-gui-build.sh "$PWD/.venv-build"`（PySide6 + PyInstaller，安装期不需要）。

### 3.2 命令

```sh
cd /path/to/drive-native            # git 工作树
bash scripts/prepare-gui-build.sh "$PWD/.venv-build"   # 首次

GUI_PYTHON="$PWD/.venv-build/bin/python" \
DRIVE_NATIVE_SOURCE_COMMIT="$(git rev-parse HEAD)" \
bash scripts/build-rpm.sh /absolute/output/dir
```

`build-rpm.sh` 依次：

1. 校验 `GUI_PYTHON`、40 位十六进制 `DRIVE_NATIVE_SOURCE_COMMIT`，以及 spec `Version` 与 `debian/changelog` 版本完全一致；
2. `bash scripts/build-linux.sh <out>/build`；
3. `bash scripts/stage-linux.sh <out>/build <out>/stage`（RPM 构建同时把 Dolphin 插件带入 staging，见下）；
4. 把 gio 模块从 `/usr/lib/x86_64-linux-gnu/gio/modules` 重定位到 `/usr/lib64/gio/modules`（spec `%install` 对裸 staging 树也会兜底）；
5. `rpmbuild -bb`，`_topdir=<out>/rpmbuild`、`_stagedir=<out>/stage`，完整日志在 `<out>/rpm-build.log`；
6. 复制 4 个 `.rpm` 到输出目录并打印 `RPM_NEVRA`、`RPM_SHA256`、`RPM_FILE`、`SOURCE_COMMIT`、`BUILD_VERSION`（共享 staging 树中的上游形式，如 `0.1.0~dev20261222.1`）、`GITHUB_ASSET_NAME_HINT`（`~`→`.`，仅供 Release 上传命名参考）。

RPM 构建还要求 Dolphin KF6 叠加图标插件存在。插件只能在带 KF6 的发行版/容器里编译（Ubuntu `.deb` 构建不产出它），必须在组装 staging 前得到 `libdrive_native_dolphin.so`：

```sh
# 在 Fedora 容器内（构建依赖：cmake gcc-c++ make qt6-qtbase-devel
# kf6-kio-devel kf6-kcoreaddons-devel extra-cmake-modules；脚本支持 host 与
# podman 两种模式，podman 模式默认镜像 fedora:40）
bash scripts/build-dolphin-plugin.sh /absolute/plugin-out
# 产物：/absolute/plugin-out/libdrive_native_dolphin.so
# （同一目录下的测试 harness 不安装、不进入 RPM）

# 把插件装进共享 staging 树（两种写法等价）
DRIVE_NATIVE_REQUIRE_DOLPHIN=1 \
DRIVE_NATIVE_DOLPHIN_PLUGIN=/absolute/plugin-out/libdrive_native_dolphin.so \
bash scripts/stage-linux.sh "<out>/build" "<out>/stage"
# 或
bash scripts/stage-linux.sh "<out>/build" "<out>/stage" /absolute/plugin-out/libdrive_native_dolphin.so
```

`stage-linux.sh` 把插件装到 staging 的 `/usr/lib64/qt6/plugins/kf6/overlayicon/`；`DRIVE_NATIVE_REQUIRE_DOLPHIN=1` 时缺插件直接失败。spec `%check` 也会硬校验 buildroot 中存在该 `.so`，所以**用于 rpmbuild 的 staging 必须包含插件**（`scripts/build-rpm.sh` 负责把插件构建/注入编排进 RPM 构建；若 staging 在 Ubuntu 侧组装、插件在 Fedora 容器内编译，则在 `rpmbuild` 前把 `.so` 注入 `<out>/stage/usr/lib64/qt6/plugins/kf6/overlayicon/`）。`.deb` 构建（`debian/rules` 只传两个参数）不要求插件、不会失败。

构建参数一致性：`dh` 会把 `dpkg-buildflags` 的 `RUSTFLAGS`（Ubuntu 24.04 为 `-Cforce-frame-pointers=yes`）、`CFLAGS`/`CXXFLAGS`/`CPPFLAGS`/`LDFLAGS`（加固与可复现 flags）以及 `SOURCE_DATE_EPOCH`（取自 `debian/changelog`）注入 `.deb` 构建环境，而直接调用 cargo/build script 不会继承。`build-rpm.sh` 在对应环境变量未显式设置时用同样的 `dpkg-buildflags`/`dpkg-parsechangelog` 补齐并导出——Rust 代码生成与 C/asm 依赖的加固参数都和同机构的 `.deb` 对齐；显式设置的环境变量不会被覆盖；没有 `dpkg-buildflags` 的构建机（如 Fedora/RHEL）自动跳过该段。

产物文件名固定为 `drive-native[-<子包>]-<Version>-<Release>.x86_64.rpm`，其中 `<Version>` 是 spec 的 RPM 写法（本版 `0.1.0~dev20261222.1`，与共享 `BUILD_VERSION` 的 `0.1.0~dev20261222.1` 是同一版本）。本版一次构建产出 4 个包：

```
drive-native-0.1.0~dev20261222.1-1.x86_64.rpm
drive-native-nemo-0.1.0~dev20261222.1-1.x86_64.rpm
drive-native-nautilus-0.1.0~dev20261222.1-1.x86_64.rpm
drive-native-dolphin-0.1.0~dev20261222.1-1.x86_64.rpm
```

RPM 目标 `Release: 1` 不带 `%{?dist}`：包从 Ubuntu 构建机直接产出并作为独立资产分发，不进入 Fedora/RHEL 构建系统，跨主机构建时 EVR 保持一致。本版主包 NEVRA 为 `drive-native-0.1.0~dev20261222.1-1.x86_64`；上一版 `.3` 的 RPM 元数据曾使用 `0.1.0~dev20261203.3`，按 RPM 版本比较规则 `0.1.0~dev20261222.1` 更新（升级可用）。

spec 固定 `%global _binary_payload w19.xzdio`，不继承构建机的 rpm 宏：Ubuntu 24.04 的 rpm 默认 gzip/9，同一 staging 树实测 **73,526,191 B**；改为 xz/19 后 **49,213,525 B（−33%）**，`rpm -K` digests OK、`PAYLOADCOMPRESSOR=xz FLAGS=19`、`rpm2cpio | cpio -t` 正常。固定压缩宏也保证包体不随构建机 rpm 配置漂移。

### 3.3 构建脚本的自动检查

`build-rpm.sh` 在 `rpmbuild` 成功后检查并在不满足时失败：

- 4 个 RPM 齐全；主包 NEVRA 与 `drive-native-<Version>-1.x86_64` 一致，各子包 NEVRA 正确；
- 主包打包文件不含 Ubuntu multiarch 路径（`x86_64-linux-gnu`），也不含 `/usr/share/nemo-python/`、`/usr/share/nautilus-python/`、`/usr/lib64/qt6/plugins/kf6/overlayicon/`；
- 子包文件齐全：`drive-native-nemo` 含 Nemo 扩展、`drive-native-nautilus` 含 Nautilus 扩展、`drive-native-dolphin` 含 `libdrive_native_dolphin.so`，且子包依赖含 `nemo-python`/`nautilus-python`/`kf6-kio-core-libs` 等；
- 主包 `Requires`/`Recommends` 不含 `nemo-python`、`nautilus-python`、`gnome-keyring`、`python3-gobject`；三个文件管理器子包只出现在 `Suggests` 中（用 `rpm -qp --suggests` 单独检查，不要和 `--requires` 混判）；
- 安装树身份：`/usr/share/doc/drive-native/SOURCE_COMMIT` 等于传入的 source commit，`BUILD_VERSION` 与 spec `Version` 完全一致（共享 staging 树写上游形式 `0.1.0~dev20261222.1`）；
- `Requires` 不含 GUI bundle 泄漏（`libQt*`/`PySide*`/`shiboken`/`libpython*`/`python3dist`）；
- 主包必需文件存在：`/usr/bin/drive-native`、`/usr/lib/drive-native/gui/drive-native-gui`、`/usr/lib64/gio/modules/libdrive-native-probe.so`、`/usr/share/drive-native/filemanager/drive_native_provider.py`、`/usr/lib/systemd/user/drive-native.service`、`/etc/xdg/autostart/drive-native-login.desktop` 等；
- 显式 `Requires` 均出现在包的依赖中。

## 4. 安装布局

与 [stage-linux.sh](../scripts/stage-linux.sh) 的 staging 布局一致（.deb 与 RPM 共用同一 staging 树，RPM 把可选文件管理器文件划归子包），路径差异只有 gio 模块目录：

| 路径 | 内容 | RPM 归属 |
|---|---|---|
| `/usr/lib/drive-native/{drive-native-fsd,drive-native-worker,drive-native-setup}` | 原生二进制（已 strip） | 主包 |
| `/usr/lib/drive-native/gui/` | PyInstaller onedir GUI bundle（**不 strip**） | 主包 |
| `/usr/bin/drive-native` | `exec /usr/lib/drive-native/gui/drive-native-gui "$@"` 包装脚本 | 主包 |
| `/usr/lib64/gio/modules/libdrive-native-probe.so` | GIO volume/metadata 探针（已 strip；deb 位于 `/usr/lib/x86_64-linux-gnu/gio/modules`） | 主包 |
| `/usr/share/drive-native/filemanager/drive_native_provider.py` | 文件管理器共用的异步 provider | 主包 |
| `/usr/share/nemo-python/extensions/drive_native_nemo.py` | Nemo 状态图标/菜单扩展 | `drive-native-nemo` |
| `/usr/share/nautilus-python/extensions/drive_native_nautilus.py` | Nautilus 4 扩展 | `drive-native-nautilus` |
| `/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so` | Dolphin/KF6 叠加状态图标插件 | `drive-native-dolphin` |
| `/usr/share/icons/hicolor/scalable/{emblems,apps}/` | 6 个状态 emblem + `drivenative.svg` | 主包（子包共用） |
| `/usr/share/applications/drive-native.desktop` | 桌面入口 | 主包 |
| `/etc/xdg/autostart/drive-native-login.desktop` | 包级 XDG 登录恢复入口（`Exec=/usr/bin/drive-native --login-recovery`；`%config(noreplace)`）；用户可用同名 `Hidden=true` 覆盖禁用 | 主包 |
| `/usr/lib/systemd/user/{drive-native,drive-native-unlock,drive-native@,drive-native-unlock@}.service` | 用户单元（**只安装，不启用**） | 主包 |
| `/usr/share/doc/drive-native/` | `LICENSE`、`sproto-LICENSE`、构建提交/版本、文档、`gui-dependencies.txt`、`gui-requirements.lock` | 主包 |

上一版单包构建的 `rpm -qlp` 条目数实测 692，大于 staging 文件数 322：其中 373 条是 `%files` 的实际载荷（322 个文件 + GUI 目录递归带来的子目录条目），另 319 条是 rpmbuild 按 RPM 常规行为为包内 ELF 生成的 `/usr/lib/.build-id` 链接。本版拆分子包后条目分散到 4 个包；`.deb` 采用同一拆分模型（主包 + `drive-native-nemo` / `drive-native-nautilus`），主包不再包含这些扩展文件。

### 4.1 GIO 模块重定位与缓存

`stage-linux.sh` 在 Ubuntu 构建机按 `pkg-config --variable=giomoduledir gio-2.0` 安装模块到 multiarch 路径。RPM 目标 Fedora/RHEL 的 x86_64 GIO 模块目录是 `/usr/lib64/gio/modules`，因此 spec 与 `build-rpm.sh` 都做重定位，并在 `%files` 中以目标路径声明。

包**不携带** `giomodule.cache`：`/usr/lib64/gio/modules` 是 glib2 拥有的共享目录，缓存刷新由 glib2 的 file trigger 负责；本包的 scriptlet 只在命令存在时做幂等补充：

- Fedora/RHEL 的 glib2 把缓存命令改名为 **`gio-querymodules-64`**（`%files` 为 `gio-querymodules*`，没有裸 `gio-querymodules`），并用 `%transfiletriggerin`/`%transfiletriggerpostun -- %{_libdir}/gio/modules` 负责实际的模块缓存刷新。因此本包 scriptlet 先找 `gio-querymodules-64`、回退 `gio-querymodules`，只有命令存在时才执行；它只是幂等补充，**永不失败**，真正的刷新由 glib2 的 file trigger 完成。
- `%post`：按上述顺序找到命令后刷新 `/usr/lib64/gio/modules`；
- `%postun`：仅 `$1 -eq 0`（最终卸载，非升级）时同样刷新，与 deb `postrm` 的 `remove|purge|disappear` guard 对应。

### 4.2 systemd 用户单元

四个用户单元只安装到 `/usr/lib/systemd/user/`，**安装/升级/卸载均不启用、不启动**，与 `debian/rules` 里 `override_dh_installsystemduser` 的语义一致：GUI 在账号配置时启用单元（新挂载是否自动启用取决于用户是否已明确关闭登录自启），启动/重试按钮本身不再改变 enabled 状态；升级还需要 FSD/worker/GUI 成对切换。卸载不会删除用户配置、缓存或待写内容。

**登录恢复入口**：包同时把 `/etc/xdg/autostart/drive-native-login.desktop`（`%config(noreplace)`，deb 由
debhelper 按 `/etc` 自动标记 conffile）安装到系统级 XDG autostart 目录。桌面登录时执行
`/usr/bin/drive-native --login-recovery`；该入口只处理已 enabled 的挂载单元（fsd 已 active 时重启解锁辅助单元，
否则启动挂载单元），不 enable 单元、不打开窗口/托盘、不访问钱包；用户关闭 GUI 登录自启时写入
`~/.config/autostart/drive-native-login.desktop` 的 `Hidden=true` 覆盖来停用它。完整交互、边界和排查见
[AUTOSTART.md](AUTOSTART.md)，凭据/解锁见 [FEDORA_KDE_KEYRING.md](FEDORA_KDE_KEYRING.md)。

两个解锁单元的 `TimeoutStartSec=330`，后台解锁内部上限 300 s；后台读取凭据固定 `allow_unlock=False`（只读，
不打开/激活 KWallet、不迁移、不弹窗）。GUI 的 `systemctl` QProcess 与登录恢复的 `run_command` 会清理
PyInstaller bundle 注入的 `LD_LIBRARY_PATH`（frozen 时恢复 `LD_LIBRARY_PATH_ORIG` 或移除），避免宿主
`systemctl` 加载 bundle 内的 OpenSSL。

### 4.3 strip 策略

`.deb` 用 `dh_strip -Xusr/lib/drive-native/gui` 保留 GUI bundle 原样；RPM 采用等效做法：

- `%global __os_install_post %{nil}` 关闭 rpmbuild 自动 post 脚本（strip、brp-*），`%global debug_package %{nil}` 不生成 `-debuginfo`；
- `%install` 对 3 个原生二进制、gio 模块以及（存在时）Dolphin 插件执行 `strip --strip-unneeded`；
- PyInstaller bundle（含私有 Qt/Python 库）**完全不改**，避免破坏 PyInstaller 运行时与 deb 的产物体积/行为对齐。

### 4.4 包与文件归属（RPM 与 deb 同一模型）

RPM 拆成主包 + 3 个可选子包；deb 拆成主包 + 2 个可选二进制包（Ubuntu 24.04 为 KF5，Dolphin 插件需要 KF6，故该发行版 deb 暂不含 Dolphin 包）。staging 树内容不变，各打包定义只是把同一批文件划归不同包：

| 包 | 文件 | 依赖 |
|---|---|---|
| `drive-native`（主包） | 二进制、GUI、GIO 模块、hicolor 图标、desktop、`/etc/xdg/autostart/drive-native-login.desktop`、systemd 用户单元、共享 provider | 见 §5；对三个子包只 `Suggests` |
| `drive-native-nemo` | `/usr/share/nemo-python/extensions/drive_native_nemo.py` | `drive-native = <EVR>`、`nemo-python`、`python3-gobject` |
| `drive-native-nautilus` | `/usr/share/nautilus-python/extensions/drive_native_nautilus.py` | `drive-native = <EVR>`、`nautilus-python`、`python3-gobject` |
| `drive-native-dolphin` | `/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so` | `drive-native = <EVR>`、`kf6-kio-core-libs`；`Supplements: dolphin` |

说明：

- 子包都版本锁定主包：扩展通过 D-Bus 与已安装的 fsd/worker 通信，并 import 主包的共享 provider。
- 主包不再包含 Nemo/Nautilus 扩展文件。安装主包不会安装任何文件管理器或 Python 绑定：`Suggests` 是 hint，dnf 默认不安装（§5）。
- 主包包含系统级登录恢复入口 `/etc/xdg/autostart/drive-native-login.desktop`（不是 systemd 系统单元）；`.deb` 由 `debian/rules` 从同一 staging 树复制进主包。安装包不会启用任何用户单元。
- `drive-native-dolphin` 的 `Supplements: dolphin` 是**反向**弱依赖：当 Dolphin 已安装且插件包可从已启用的软件仓库解析时，dnf 可能自动带入插件（fedora:45 / dnf5 5.4.8 实测会带入；不同 dnf 版本与仓库状态存在差异，不能保证）。**本批以独立 RPM 文件分发，本地文件安装无法解析 `Supplements`**，因此主机验收与文档命令都必须显式安装 `drive-native-dolphin`，不能依赖自动带入。主包对插件的正向关系仍只是 `Suggests`；只安装主包、不装 Dolphin 的系统不会因此装上 Dolphin。
- Dolphin 通过 `KPluginMetaData::findPlugins("kf6/overlayicon")` + `QPluginLoader` 发现插件，接受无 JSON 元数据的 `.so`，因此子包只安装那一个 `.so`，不额外安装 `.json`/helper；插件运行时不写任何文件。
- `Requires: kf6-kio-core-libs` 是 KIO 的运行时库包（提供 `libKF6KIOCore.so.6`；Fedora 把 KIO 拆成 core/core-libs/devel 等子包，运行时库在 `kf6-kio-core-libs`）。插件对 `libQt6Core`/`libQt6DBus`/`libKF6*` 的库依赖由 rpmbuild 自动 soname 依赖补充。

## 5. 依赖策略与 Fedora/RHEL 映射

依赖分三层：

1. **自动依赖**：`rpmbuild` 默认的 ELF 依赖生成器对原生二进制、gio 模块与 Dolphin 插件生成 soname capability，例如 `libc.so.6(GLIBC_2.39)(64bit)`、`libgcc_s.so.1(GCC_3.0)(64bit)`、`libgio-2.0.so.0()(64bit)`、`libKF6KIOCore.so.6()(64bit)`、`libQt6Core.so.6()(64bit)`。这些由目标系统的 glibc/glib2/KF6/Qt6 包提供，跨 Fedora/RHEL 稳定。
2. **显式 `Requires`**：覆盖 GUI bundle 与脚本/数据依赖（bundle 被排除出自动扫描），以及子包的版本锁定与文件管理器绑定。
3. **弱依赖与 hint**：`Recommends`/`Supplements` 是 weak 依赖，dnf 默认安装；`Suggests`/`Enhances` 是 hint，dnf 默认**不安装**，只用于 GUI/包选择器提示和候选包偏好（[Fedora Weak Dependencies Policy](https://docs.fedoraproject.org/lb/packaging-guidelines/WeakDependencies/)）。主包对 Nemo/Nautilus/Dolphin 集成只用 hint，因此 `dnf install drive-native` 不会拉入文件管理器；主包唯一的 `Recommends` 是 `google-noto-sans-cjk-fonts`。

### 5.1 排除 GUI bundle 的自动扫描

```spec
%global __requires_exclude_from ^/usr/lib/drive-native/gui/.*$
%global __provides_exclude_from ^/usr/lib/drive-native/gui/.*$
```

PyInstaller bundle 内的 Qt/Python/shiboken 私有库不进入 `Requires`/`Provides`：`Requires: libQt6Core.so.6()(64bit)` 在 Fedora/RHEL 上要么无解，要么会把另一套 Qt 拉进事务；`Provides: libQt6Core.so.6()` 则会与系统 Qt 冲突。GUI 运行时真正需要的**系统**库在 spec 里显式声明。`build-rpm.sh` 会再次断言 `Requires`/`Provides` 中没有 GUI bundle 泄漏。

### 5.2 实测 ELF NEEDED → 目标包映射

判据是 staging 树里**没有被 GUI bundle 自带**的 SONAME。实测（322 文件 / 191.73 MiB；GUI onedir 内 178 个 ELF）：

- 原生二进制 NEEDED：`libgcc_s.so.1`、`libm.so.6`、`libc.so.6`、`ld-linux-x86-64.so.2`；
- GIO 探针 NEEDED：`libgio-2.0.so.0`、`libgobject-2.0.so.0`、`libglib-2.0.so.0`、`libc.so.6`；
- GUI bundle 自带 288 个文件，覆盖其大部分库栈（Qt6/PySide6、libX11、libxkbcommon、libfontconfig、libdbus-1、xcb-util-*、libz 等）。**整棵 staging 中不在 bundle 内的 NEEDED 只有**：`libc`/`libm`/`libdl`/`libpthread`/`libresolv`（glibc）、`libgcc_s`、`libgio`/`libgobject`/`libglib`、`libEGL.so.1`、`libGL.so.1`、`libdrm.so.2`、`libwayland-client/cursor/egl`、`libxcb.so.1`。

必需依赖（实测非 bundle）：

| 实测 NEEDED | 来源 | Fedora/RHEL 包 | 方式 |
|---|---|---|---|
| libc/libm/libdl/libpthread/libresolv、ld-linux | 原生二进制、gio 模块、GUI launcher | `glibc` | 显式 + 自动 soname capability |
| `libgcc_s.so.1` | 原生二进制、GUI bundle 内的 Rust 扩展 | `libgcc` | 显式 + 自动 soname capability |
| `libgio-2.0.so.0`、`libgobject-2.0.so.0`、`libglib-2.0.so.0` | GIO 模块 | `glib2` | 显式 + 自动 soname capability |
| `libEGL.so.1` | GUI bundle（Qt EGL/QSG） | `mesa-libEGL` | 显式 |
| `libGL.so.1` | GUI bundle（Qt OpenGL） | `mesa-libGL` | 显式 |
| `libdrm.so.2` | GUI bundle（EGL/GBM 路径） | `libdrm` | 显式 |
| `libwayland-client/cursor/egl.so.*` | GUI bundle（Qt Wayland 平台插件） | `libwayland-client`、`libwayland-cursor`、`libwayland-egl` | 显式 |
| `libxcb.so.1` | GUI bundle（Qt xcb 平台插件） | `libxcb` | 显式 |

桌面运行时契约（deb 显式清单中、实测已被 bundle 自带的库；保留声明，避免 PyInstaller 停止打包时静默缺库）：

| 库 | 实测 | Fedora/RHEL 包 |
|---|---|---|
| libX11/libXext/libXrender/libXi/libSM/libICE | bundle 内 | 同名包 |
| libxkbcommon-x11（及 libxkbcommon） | bundle 内 | `libxkbcommon-x11` |
| xcb-util-cursor/wm/image/keysyms/renderutil | bundle 内 | 同名包 |
| libfontconfig | bundle 内 | `fontconfig` |
| libdbus-1.so.3 | bundle 内 | `dbus-libs` |

非 ELF 的主包功能依赖：`fuse3`（`/dev/fuse` 与 `fusermount3`）、`systemd`（用户单元）、`ca-certificates`（TLS 根证书）、`hicolor-icon-theme`（图标主题目录）、`gvfs`/`gvfs-fuse`（GIO 卷/挂载后端）。`python3-gobject` **不再属于主包**，只作为 `drive-native-nemo` / `drive-native-nautilus` 子包的 `Requires`。

弱依赖/hint 映射：

| 可选能力 | Fedora/RHEL 包 | 关系 | 说明 |
|---|---|---|---|
| 中日韩字体 | `google-noto-sans-cjk-fonts` | 主包 `Recommends` | 替代 deb 的 `fonts-noto-cjk`；默认安装 |
| Nemo 集成 | `drive-native-nemo`（子包 `Requires` `nemo-python`、`python3-gobject`） | 主包 `Suggests` | 显式安装子包才拉 `nemo-python`（Nemo 本体由它带入）；安装主包不会 |
| Nautilus 集成 | `drive-native-nautilus`（子包 `Requires` `nautilus-python`、`python3-gobject`） | 主包 `Suggests` | 同上；RHEL 10 的 `nautilus-python` 来自 EPEL |
| Dolphin 集成 | `drive-native-dolphin`（子包 `Requires` `kf6-kio-core-libs`；`Supplements: dolphin`） | 主包 `Suggests` + 子包反向 weak 依赖 | 本批独立 RPM 必须显式安装子包；包进入仓库后 dnf 可能通过 `Supplements` 自动带入（不保证，见 §5.3）；GNOME 主机不受影响 |
| 凭据钥匙串 | 不再声明 | — | 打包侧已移除 `gnome-keyring` `Recommends`。KDE 下 GUI/后台优先使用 KWallet（`kdewallet`，由 Fedora 包 `pam-kwallet` 随登录自动解锁）；Secret Service 只作为 GNOME/其他桌面与 KWallet 不可用时的回退。主包不声明 `pam-kwallet` 依赖 |

gnome-keyring 变化：KDE Plasma 由 Fedora 包 **`pam-kwallet`**（PAM 模块 `pam_kwallet5.so`）在登录时自动解锁 KDE 钱包（`kdewallet`），而 `gnome-keyring` 在 SDDM/KDE 下没有 PAM 自动解锁。旧版 `Recommends: gnome-keyring` 恰好把它装进 KDE 主机，导致后台 unlock 服务读不到凭据、每次开机都要重输 NAS 密码（对应问题 #2）。本版 GUI 在 KDE 下优先使用 KWallet（随登录自动解锁），Secret Service 仅作 GNOME/其他桌面主路径以及 KWallet 不可用时的回退；打包侧不再推荐任何钥匙串实现，Secret Service 提供方通常由桌面环境自带。

**`pam-kwallet` 是运行前提而非包依赖**：KDE 用户应确认系统已安装 `pam-kwallet`，且实际登录管理器（SDDM/plasmalogin 等）的 PAM auth/session 栈启用了钱包模块，并且钱包密码与登录密码一致。主包不声明该依赖，避免把 KDE 钱包/登录栈依赖带入 GNOME 等其他桌面；KWallet 缺失或被禁用时按 Secret Service 回退处理，此时 KDE 下 `gnome-keyring` 的锁定问题仍可能存在。

升级边界：从旧版（凭据保存在 `gnome-keyring`）升级后，**第一次启动可能仍需手动输入一次 NAS 密码**——旧凭据在 gnome-keyring 中，KDE 下该钥匙环不会随登录 PAM 自动解锁，而回退读取是非交互的（不会弹窗要钥匙环密码）。本版后台解锁/登录恢复固定 `allow_unlock=False`（只读，不打开/激活钱包、不迁移、不弹窗），因此**迁移只会在 GUI 中发生**：在 GUI 中成功输入一次密码后，新版把凭据保存到系统钱包（KDE 为 KWallet）；条件满足时 GUI 自动读取也可 best-effort 迁移旧条目。之后重启登录应自动解锁。登录恢复入口在升级后即使没有托盘文件也会恢复已 enabled 的挂载，但解锁仍受上述迁移边界约束；详见 [FEDORA_KDE_KEYRING.md](FEDORA_KDE_KEYRING.md)。

### 5.3 不照搬 deb 包名

| deb 依赖 | RPM 处理 |
|---|---|
| `python3-gi` | 主包不再需要；`python3-gobject` 只在 `drive-native-nemo` / `drive-native-nautilus` 子包 `Requires` |
| `libglib2.0-bin`（`gio-querymodules`） | 合并到 `Requires: glib2`；Fedora/RHEL 的可执行名是 `gio-querymodules-64`（glib2 自带模块目录 file trigger） |
| `libegl1` / `libgl1` | `mesa-libEGL` / `mesa-libGL` |
| `libfontconfig1` | `fontconfig` |
| `libdbus-1-3` | `dbus-libs` |
| `libxkbcommon-x11-0` | `libxkbcommon-x11` |
| `libxcb-cursor0` | `xcb-util-cursor` |
| `libxcb-icccm4` | `xcb-util-wm` |
| `libxcb-image0` | `xcb-util-image` |
| `libxcb-keysyms1` | `xcb-util-keysyms` |
| `libxcb-render-util0` | `xcb-util-renderutil` |
| `libxcb-xinerama0` / `libxcb-shape0` | `libxcb`（扩展在同一包内） |
| `dbus-user-session` | 不映射；Fedora/RHEL 默认提供会话总线 |
| `nemo-python \| python3-nautilus` | 主包不再依赖；可选包 `drive-native-nemo` / `drive-native-nautilus` 分别依赖 `nemo-python` / `nautilus-python`（deb 为 `python3-nautilus`），主包仅 `Suggests` |
| `gnome-keyring`（deb `Recommends`） | 不再映射：主包不推荐钥匙串包；KDE 走 KWallet，其他桌面走 Secret Service |
| `fonts-noto-cjk` | `Recommends: google-noto-sans-cjk-fonts` |
| `${shlibs:Depends}` | 由 RPM 自动 soname capability 生成（GUI bundle 除外） |

### 5.4 两种格式统一的解耦模型

`.deb` 与 `.rpm` 使用同一模型：主包只装程序本身，不依赖、不推荐任何文件管理器或其 Python 绑定；Nemo/Nautilus 集成进入可选包 `drive-native-nemo` / `drive-native-nautilus`，主包只 `Suggests`。因此安装主包（无论 deb 还是 rpm）都不会拉入 Nemo、Nautilus 或 gnome-keyring。两种格式的主包也都安装系统级登录恢复入口 `/etc/xdg/autostart/drive-native-login.desktop`（RPM `%config(noreplace)`，deb 由 debhelper 按 `/etc` 自动作为 conffile）；它只恢复已 enabled 的用户单元，不启用单元、不访问钱包。

差异仅在目标发行版工具链：Ubuntu 24.04 是 KF5 桌面，而本项目的 Dolphin 叠加图标插件基于 KF6，因此该发行版构建的 `.deb` 不提供 `drive-native-dolphin`（在 KF6 发行版上构建 deb 时可同样提供，插件源码相同）。deb 的拆分在 `debian/rules` 的 `override_dh_auto_install` 中完成，与 RPM 的 `%files` 划分保持一一对应。

## 6. 安装、升级与卸载

```sh
# 校验后再安装（包未签名）
sha256sum -c SHA256SUMS          # 发布资产清单

# 只装主程序：不会安装 Nemo/Nautilus/Dolphin 或它们的 Python 绑定
sudo dnf install ./drive-native-0.1.0~dev20261222.1-1.x86_64.rpm

# 可选：按桌面环境安装文件管理器集成（需要文件管理器本身已安装）
sudo dnf install ./drive-native-nemo-0.1.0~dev20261222.1-1.x86_64.rpm      # Nemo 用户
sudo dnf install ./drive-native-nautilus-0.1.0~dev20261222.1-1.x86_64.rpm  # Nautilus 用户
sudo dnf install ./drive-native-dolphin-0.1.0~dev20261222.1-1.x86_64.rpm   # KDE/Dolphin 用户

rpm -q drive-native drive-native-dolphin   # NEVRA
rpm -ql drive-native | head                # 主包文件清单
rpm -ql drive-native | grep '/etc/xdg/autostart/drive-native-login.desktop'
rpm -qpR ./drive-native-dolphin-*.rpm      # 子包依赖
```

安装后从应用菜单打开 Drive Native，首次配置连接地址、证书服务器名称与账号，并选择同步目录。凭据保存到系统钥匙串：KDE 下优先 KWallet（登录时由 Fedora 包 `pam-kwallet` 自动解锁），其他桌面走 Secret Service；两者都不可用时 GUI 走降级路径并给出提示。主包不再通过 `Recommends` 安装 `gnome-keyring`，也不声明 `pam-kwallet` 依赖。

**登录恢复入口**：包安装 `/etc/xdg/autostart/drive-native-login.desktop`，桌面登录时执行 `/usr/bin/drive-native --login-recovery`。它只处理已 enabled 的挂载用户单元，不会 enable 单元、不打开窗口或托盘、不访问钱包；用户关闭登录自启时 GUI 写入 `~/.config/autostart/drive-native-login.desktop` 的 `Hidden=true` 覆盖。仅删除托盘文件不再等于关闭登录挂载恢复；升级后第一次登录可能先启动挂载但停留在锁定状态，待 GUI 手动解锁/迁移一次后后续登录零输入。完整行为与开关三态见 [AUTOSTART.md](AUTOSTART.md)。

从旧版 RPM（`0.1.0~dev20261118.1` 及更早）升级：旧版的 `Recommends: nemo-python` 可能已经把 Nemo（以及 `gnome-keyring`）装进系统。升级只替换包内容，**不会自动卸载**这些包；确认不再需要后可手动清理：

```sh
sudo dnf remove nemo nemo-python     # 删掉旧版顺带安装的 Nemo 及扩展绑定
# gnome-keyring 是否保留取决于是否还有 Secret Service 使用方；KDE 用户通常可移除，
# 但移除前请确认当前会话不再依赖它。
```

升级：保存并关闭挂载内正在编辑的文件，暂停后安装新包；FSD/worker/GUI 必须成对切换。子包与主包版本锁定，升级主包时需同时升级已安装的子包（dnf 安装同一批 RPM 会一起解析）。

**升级后的凭据边界**：从旧版（凭据保存在 `gnome-keyring`）升级到本版后，第一次启动可能仍需手动输入一次 NAS 密码（旧钥匙环在 KDE 下不会 PAM 自动解锁，回退读取为非交互，不会弹钥匙环解锁对话框）；后台解锁/登录恢复在本版固定只读，不会打开或迁移钱包，**因此必须打开 GUI 完成一次手动解锁/保存**（或条件满足时由 GUI 自动读取迁移），之后重启登录应能自动解锁，不再要求输入。300 s/330 s 只决定后台自动尝试何时结束，不会完成迁移。

卸载：

```sh
sudo dnf remove drive-native           # 主包；同时卸载依赖它的子包
sudo dnf remove drive-native-nemo      # 或只卸载某个可选子包
```

卸载只刷新 GIO 模块缓存并移除包安装的系统级 `/etc/xdg/autostart/drive-native-login.desktop`；不删除用户配置、用户数据库、缓存或待写内容。用户级 `~/.config/autostart/drive-native-{tray,login}.desktop` 不会被包卸载删除，需要时请手工清理；用户 systemd 单元从未被包安装启用，需要时由用户自行 `systemctl --user disable`。

## 7. 限制与未验证项

- **未签名**：没有 GPG 签名，也没有经过 Fedora/RHEL 签名流程；下载后请用发布资产 `SHA256SUMS` 校验。
- **真实主机验收范围（历史）**：`0.1.0~dev20261203.2` 曾在真实 Fedora 45 KDE 主机完成覆盖安装、开机自启、零输入自动解锁与 Dolphin 图标目视验收（§8.3）；该记录不代表本版候选（`0.1.0~dev20261222.1`）已通过。本版候选的构建/安装验证见 §8.6，当前待完成；RHEL 10+、未签名/仓库场景、SELinux 收尾策略及长时间运行仍未验证。
- **本版新增行为尚待 Fedora 候选包验证**：包级登录恢复入口、登录自启开关与禁用覆盖语义、后台只读钱包、300 s/330 s 解锁窗口、宿主机 `systemctl` 环境隔离，以及包内版本一致性，均须在构建后的候选包与真实 KDE 会话中验证。不得用 `.2` 的历史验收替代本版验证。
- **不是发行版包**：未进入 Fedora Koji/Copr 或 RHEL 构建系统，不提供 debuginfo、源 RPM、updateinfo 或自动更新通道。
- **GUI 系统库依赖是实测 ELF 分析 + 发行版名称映射，而非逐发行版安装验证**：按 staging 树区分「bundle 自带」与「必须由系统提供」（§5.2），各发行版 Qt/GIO 版本差异仍可能改变实际加载路径；若目标机 GUI 启动报缺库，请以 `ldd /usr/lib/drive-native/gui/drive-native-gui` 与 bundle 内 `ldd` 结果为准并反馈。
- **RHEL 8/9 不支持**（glibc 2.39 下限）；aarch64 未打包；未测试 Wayland-only 会话（Qt xcb 依赖仍是硬依赖）。
- **RPM 构建不重复跑测试**：测试门禁仍由 `debian/rules` 的 `dh_auto_test` 与发布验证承担。
- **可选子包依赖目标发行版仓库**：`drive-native-nemo` 需要 `nemo-python`，`drive-native-nautilus` 需要 `nautilus-python`，`drive-native-dolphin` 需要 `kf6-kio-core-libs`。`nemo-python` 由 Fedora updates 仓库提供（fedora:45 实测可解析 `nemo-python-6.8.0-3.fc45`），但不同 Fedora/RHEL 版本是否提供需以目标仓库为准；RHEL 10 需 EPEL/第三方源。用户系统若已安装 Nemo 及其 Python 绑定则可正常安装该子包。`nautilus-python` 由 Fedora/EPEL 提供（RHEL 10 为 EPEL）。不具备这些包时**只有对应子包不可用**，主包与 CLI/FUSE 功能不受影响（`Suggests` 缺失会被 dnf 忽略）。
- **Dolphin 插件是 KF6 编译产物**：插件在 Fedora 40 容器（glibc 2.39 基线，KF6 6.x）内构建，通过 KF6/Qt6 的稳定 ABI 与 soname 依赖在更新发行版上加载；若目标系统的 KF6 主版本与构建环境差异过大，插件可能加载失败——此时只有 `drive-native-dolphin` 子包受影响，主程序与 Nemo/Nautilus 子包不受影响。Dolphin 中的实际图标显示仍需真实桌面人工验收。
- **`Suggests` 是 hint**：命令行 dnf 不会自动安装，GUI 软件中心可能将其显示为"推荐附加组件"；用户可用 `dnf install drive-native-<desktop>` 显式安装。
- **Ubuntu 24.04 的 `.deb` 不含 `drive-native-dolphin`**（该发行版是 KF5 桌面，插件需要 KF6；主包与 Nemo/Nautilus 集成不受影响）。
- **升级后首次启动可能仍需手动输入一次 NAS 密码**：旧版把凭据放在 `gnome-keyring`，KDE 下该钥匙环不会随登录 PAM 自动解锁，且回退读取是非交互的（锁定的旧条目读不到）；新版在 GUI 中首次成功输入后改用 KWallet（KDE）/Secret Service，之后重启应自动解锁。这是迁移边界，不是每次开机都需要输入。
- **升级路径**：历史主机验收做过 `.1` → `.2` 覆盖安装；`.3` 构建记录见 §8.2，但未做真实主机验收；`.3` → 本版候选的覆盖升级尚未验证。从更早的 `0.1.0~dev20261118.1` 单包升级时，Nemo/Nautilus 扩展文件会从主包移入可选包，`dnf`/`apt` 不会自动卸载旧版曾作为弱依赖拉入的 `nemo-python`/`gnome-keyring`（见 §6 的清理命令）。
- **登录自启与禁用语义**：本版起系统级登录恢复入口会恢复已 enabled 的挂载单元，即使没有托盘文件；仅删除托盘文件不再等于关闭登录挂载恢复。设置开关只清理应用自己模板的用户级 `Hidden=true` 覆盖；用户自定义同名覆盖会压制登录恢复但可能不被设置页三态反映。旧版仅删托盘/禁用单元而关闭的用户升级后应在设置页执行一次关闭以写入覆盖。详见 [AUTOSTART.md](AUTOSTART.md)。
- **KDE 钱包自动解锁前提**：需要 Fedora 包 `pam-kwallet`（PAM 模块 `pam_kwallet5.so`）并已在登录管理器 PAM 栈生效；主包不声明该依赖。缺失/禁用时回退 Secret Service，KDE 下首次仍需 GUI 手动输入一次。
- **自动解锁的退出语义**：后台解锁内部 300 s 超时后记录原因并以 0 退出（unit 不反复失败重启）；凭据被拒绝或 Unlock 结果不明确时以 1 退出并停止自动尝试。后台不弹窗；GUI 负责提示与手动解锁。

## 8. 远端构建验证记录

### 8.1 上一版 0.1.0~dev20261118.1（单包，历史记录）

验证环境：`workstation202611`（Ubuntu 24.04.5，32 核 / 125 GiB，glibc 2.39，rpm/rpmbuild 4.18.2，Rust 1.99.1）。

| 步骤 | 命令 | 结果 |
|---|---|---|
| 共享 staging | `scripts/build-linux.sh` + `scripts/stage-linux.sh` | 通过；322 文件 / 191.73 MiB（冷 target 约 44 s） |
| spec 解析 | `rpmspec -P packaging/rpm/drive-native.spec`（rpm 4.18.2） | 通过：RC=0，stderr 0 行，NEVRA `drive-native-0.1.0~dev20261118.1-1.x86_64` |
| rpmbuild（gzip/9 对照） | `rpmbuild -bb`（`_topdir`/`_stagedir`） | 通过：`%install`/`%check` 全绿、无 unpackaged 文件；`drive-native-0.1.0~dev20261118.1-1.x86_64.rpm` **73,526,191 B** |
| rpmbuild（发布配置 `w19.xzdio`） | 同上，同一 staging 树 | 通过：**49,213,525 B（−33%）**；`PAYLOADCOMPRESSOR=xz FLAGS=19`；`rpm -K` digests OK；`rpm2cpio | cpio -t` 692 条 |
| 依赖实测 | `rpm -qpR` | 自动 ELF 依赖含 `libc.so.6(GLIBC_2.39)(64bit)`（fsd 的 pidfd 符号）；显式 Requires 全部展开；无 bundled Qt/Python 依赖；`libdrive-native-probe.so()(64bit)` 为 GIO 模块自身 provide |
| RPM/DEB payload 对照 | `rpm2cpio` / `dpkg-deb -x` 逐文件比较 | 文件集合一致（deb 额外 `changelog.Debian.gz`/`copyright`）；原生二进制（strip/build-id 后处理不同）与 PyInstaller 归档元数据可能不同，不保证逐字节相同；本发布的逐文件实测对照见 `VALIDATION.json` 的 `packaging_validation.rpm_deb_payload_diff` |
| Fedora/RHEL 实机安装 | — | **未验证** |

> 本表只记录构建机上的打包结果；不代表安装/桌面/NAS 验收。发布构建会从最终 release commit 重新执行 `scripts/build-rpm.sh`，实际 `RPM_SHA256`、NEVRA 与体积以发布资产 `SHA256SUMS` / `VALIDATION.json` 为准。

### 8.2 上一版 0.1.0~dev20261203.3（格式中立安装树，Ubuntu rpmbuild）

本版按"源码/安装树与包格式无关"重构（见 [PACKAGING.md](PACKAGING.md)），RPM 与 deb 由同一份提交、同一套 staging 树构建；RPM 侧包拆分不变，新增 Nemo/Nautilus 子包的 `Supplements` 反向弱依赖。构建记录：

| 项目 | 值 |
|---|---|
| 构建机 | `workstation202611`（Ubuntu 24.04，rpm 4.18.2；本轮按用户要求不使用 Fedora KDE 主机做容器构建） |
| 源码身份 | `e60bbf9f28dde4e5bab69734b0e4f0ac9dc37ebe`（构建前按文件哈希核对 3225 个文件），`BUILD_VERSION=0.1.0~dev20261203.3` |
| `rpmbuild -bb` | **PASS**：`%install`/`%check` 全绿、无 unpackaged files；4 包产出（主包 49,069,773 B / `d89f1be4…`；dolphin 71,249 B / `92e0c065…`；nautilus 12,537 B / `ca381b18…`；nemo 12,517 B / `301559d0…`） |
| 主包依赖 | `Requires` 无 `nemo-python`/`nautilus-python`/`python3-gobject`/`gnome-keyring`/`libQt*`/`libKF6*`；`Recommends` 仅 Noto CJK；`Suggests` = 3 个子包 |
| 子包 | nemo/nautilus：扩展文件 + `Supplements: nemo`/`nautilus` + 对应 Python 依赖；dolphin：KF6 插件 + `Supplements: dolphin` |
| 包内身份 | `SOURCE_COMMIT=e60bbf9…`、`BUILD_VERSION=0.1.0~dev20261203.3`；图标为 6 个 `drivenative-*` emblem + `drivenative.svg`，旧名 0 个 |
| 限制 | 本轮未在 Fedora 容器做 dnf 安装冒烟（未使用用户的 KDE 主机）；rpm 4.18 与上一轮 Fedora 40 rpm 4.19 的 spec 解析均已验证，本版 spec 变更仅为注释/版本/Supplements。程序运行时代码未改动，上一轮 `.2` 的 Fedora 容器安装冒烟、F45 插件加载与真实主机验收结论继续适用 |

### 8.2.1 上一轮 0.1.0~dev20261203.2（Fedora 容器正式构建，历史记录）

本版验证由本批构建流水线在远端执行（Ubuntu staging + Fedora 容器内 `rpmbuild`/`dnf` 冒烟）。

验证方式：Ubuntu 24.04 构建机（`workstation202611`）产出 staging 树（含 Dolphin 插件），Fedora 40 容器（rpm 4.19.1.1）执行 `rpmbuild`，Fedora 45 容器（rpm 6.1.0 / dnf5）执行安装、卸载与 KDE Supplements 冒烟。**下表是最终正式构建产物**：`SOURCE_COMMIT=7e0ec93bb8e1c7b48fda924aa030cc8a7a9b4d91`、`BUILD_VERSION=0.1.0~dev20261203.2`（包内身份文件已解包核对）。本批中间冻结提交（2a8d114、50dea3fa、0e47a66f）的验证构建归档在 `notes/build/validation-*/`，其体积/SHA256 与本表不同；`0e47a66f` 轮的正式构建在真实主机验收中发现图标命名 bug（见 §8.4），修复后由 `7e0ec93` 重建本表产物。

| 步骤 | 命令/环境 | 结果 |
|---|---|---|
| spec 解析 | `rpmspec -P packaging/rpm/drive-native.spec`（F40 容器 rpm 4.19.1.1；Ubuntu rpm 4.18.2） | 通过：两处均 RC=0、stderr 干净。期间修复了 rpm 4.19 的注释宏坑：注释中裸 `%install` 等节名会被展开成节导致 preamble 解析失败，spec 注释里的裸 `%` 已全部转义为 `%%`（纯注释改动，零行为变化）；Ubuntu rpm 4.18 不重现 |
| 包名与 EVR | `rpmspec -q --qf '%{NAME} %{VERSION} %{RELEASE} %{ARCH}\n'` | 4 行，全部 `0.1.0~dev20261203.2 1 x86_64`：`drive-native`、`drive-native-nemo`、`drive-native-nautilus`、`drive-native-dolphin`。注意多包 spec 的 `rpmspec --requires` 会合并所有包的 Requires，主包依赖必须针对主包 RPM 用 `rpm -qpR` 判定 |
| 4 包 rpmbuild | `rpmbuild -bb`（fedora:40 容器，`_topdir`/`_stagedir`，预 staging 模式） | **PASS**：`%install`/`%check` 全绿、无 unpackaged files、无 warning；一次产出 4 个包 |
| 主包 payload | `rpm -qpl`（690 条，含 `.build-id` 链接；installed size **192,991,143 B**） | 含 `/usr/bin/drive-native`、3 个原生二进制、GUI bundle、`/usr/lib64/gio/modules/libdrive-native-probe.so`、共享 provider、4 个 systemd 用户单元、hicolor 图标与文档；**不含** `/usr/share/nemo-python/`、`/usr/share/nautilus-python/`、`/usr/lib64/qt6/plugins/kf6/overlayicon/` |
| 主包依赖 | `rpm -qpR` / `--recommends` / `--suggests` | Requires **无** `nemo-python`/`nautilus-python`/`python3-gobject`/`gnome-keyring`/`libQt*`/`libKF6*`；Recommends 仅 `google-noto-sans-cjk-fonts`；Suggests = `drive-native-{dolphin,nautilus,nemo}`；glibc 符号上限 `GLIBC_2.39`（Ubuntu 24.04 原生二进制） |
| 包内身份 | 解包 RPM 读取 `/usr/share/doc/drive-native/{SOURCE_COMMIT,BUILD_VERSION}` | `SOURCE_COMMIT=7e0ec93bb8e1c7b48fda924aa030cc8a7a9b4d91`；`BUILD_VERSION=0.1.0~dev20261203.2`（与 spec `Version` 一致，spec `%check` 校验；`rpm2cpio` 解包核对） |
| 子包 payload/依赖 | `rpm -qpl` / `-qpR` / `--supplements` | `drive-native-nemo`：Nemo 扩展，Requires `nemo-python`、`python3-gobject`；`drive-native-nautilus`：Nautilus 扩展，Requires `nautilus-python`、`python3-gobject`；`drive-native-dolphin`：插件（包内 strip 后 **172,520 B**，sha256 `1e893e17185543bae338e37db3ee73579d565a64802332f80b4289d6004d1065`；最高 GLIBC 2.14；插件 `strings -el` 仅含 `drivenative-*` 图标名），Requires `kf6-kio-core-libs` + 自动 soname（`libQt6Core/DBus/Network`、`libKF6KIOCore/CoreAddons`），`Supplements: dolphin`；三者均 `Requires: drive-native = 0.1.0~dev20261203.2-1` |
| 安装冒烟（fedora:45 容器） | `dnf install <main.rpm>`（默认弱依赖） | **PASS（55 PASS / 0 FAIL）**：事务中无 `nemo`/`nemo-python`/`nautilus-python`/`gnome-keyring`，弱依赖仅拉入 `google-noto-sans-cjk-fonts`；4 个用户单元、CLI、GUI bundle、gio 模块就位；`rpm -V drive-native` 无差异 |
| 子包安装冒烟 | `dnf install <dolphin.rpm>` / `<nemo.rpm>` | dolphin：**PASS**（`kf6-kio-core-libs` 被解析安装，插件落位）；nemo：**PASS**（Fedora updates 解析并安装 `nemo` + `nemo-python-6.8.0-3.fc45`；Requires 生效） |
| KDE Supplements 事务 | 容器内先装 Dolphin，再用本地仓库按名安装 `drive-native` | **不保证自动安装**：dnf5 5.4.8 两次复测未自动带入 `drive-native-dolphin`，verifier 在另一环境复测会带入——行为依赖 dnf 版本与仓库状态，不作为验收依据。**交付说明与验收统一要求显式安装插件子包**（显式安装 PASS，且不拉 `nemo`/`nemo-python`/`nautilus`；卸载主包后 Dolphin 保留） |
| F45 插件兼容性 | F45 容器（Qt 6.11.2 / KF6 6.32.0）`QPluginLoader` 加载 F40 编译的插件 | **PASS**：`load()`、`instance()` cast 为 `KOverlayIconPlugin`、IID `org.kde.overlayicon.drivenative` 均通过；无 daemon/无总线时 `getOverlays` 返回空且不阻塞 |
| 卸载冒烟 | `dnf remove drive-native drive-native-dolphin` | **PASS**：用户单元、GUI、gio 模块、Dolphin 插件全部移除，无 `/usr` 残留 |
| 包体积/SHA256 | 4 个产物 + `SHA256SUMS` | 主包 **49,064,521 B** / `367082affe0ab949543a77895d70bca5ff6e608b3b58a0142a2e8d125c61eaf9`；dolphin **70,641 B** / `bc377d80d33dc9d8ffa8f6cd1bf11f1495f27c448df265e224d3c325c1a8e595`；nautilus **11,845 B** / `27730448760d4b7e45f7fbb49a72b444eb356aafd0cd0b4a1488595a3ce4e775`；nemo **11,829 B** / `f5c5f8cbab4d5a32352cffe01379e2dde4c065db57b585962cee97fa7692ec1b`；`SHA256SUMS` 自身 sha256 `adbadb1c9274764f969cfcbade81a7d98e1075c91ebb4619296c27fe1a1da983`；`sha256sum -c SHA256SUMS` 4/4 OK |
| 图标命名与打包 | `rpm2cpio` 解包 + KDE 图标查找环境对照 | **PASS**：主包含 6 个 `drivenative-*.svg` emblem + `apps/drivenative.svg`，旧 `drive-native*.svg` 为 0；desktop entry 与 autostart 模板 `Icon=drivenative`；Qt（KDE platform theme/breeze）下新名解析到本包 SVG、旧名负向对照解析到 Breeze `drive`（见 §8.4） |
| 真实 Fedora 主机安装/升级/卸载 | — | **未验证**（容器内等价冒烟已完成；升级路径见 §7） |

### 8.3 真实 Fedora 45 KDE 主机验收（历史：0.1.0~dev20261203.2，PASS）

在目标机 `cao-emhd`（Fedora 45 KDE Plasma，真实 NAS 同步）上覆盖安装本版主包 + `drive-native-dolphin` 子包后完成两轮验收：

| 项目 | 结果 |
|---|---|
| 升级/安装 | **PASS**：`.1` 单包 → `.2` 4 包子集覆盖安装成功；`dnf install` 本地 RPM 只装显式指定的主包 + dolphin 子包，未拉入 Nemo/nautilus/gnome-keyring |
| 凭据迁移边界 | 首次安装后 GUI 手动输入一次 NAS 密码（旧 gnome-keyring 条目无法非交互读取），新版手动解锁成功后写入 KWallet（`kwallet-query -l -f "Drive Native"` 可见 task 条目） |
| 开机零输入 | **PASS**：`systemctl --user restart drive-native@<slot>` 后 2.3s `GetOverview connection=online, mounted=true`，unlock 单元 success、无钥匙环弹窗；**用户重启系统后** fsd 在登录时启动、unlock 单元 19s 内 success、boot journal 无 `gcr-prompter`，始终未要求输入密码 |
| 开机自启 | **PASS**：`systemctl --user is-enabled drive-native@<slot>` = enabled；`~/.config/autostart/drive-native-tray.desktop` 存在且 `Exec=/usr/bin/drive-native --tray`、`Icon=drivenative`；重启后托盘进程 `drive-native-gui --tray` 自动出现；GUI 已运行时再执行 `drive-native --tray` 0.25s 安静退出 |
| Dolphin 显示 | **PASS**：插件在真实会话加载并读到挂载根/`online`；`.1` 首次主机验收发现角标与菜单图标被 Qt 短横线回退解析为 Breeze `drive` 图标（见 §8.4），`.2` 改名后用户目视确认 Dolphin 角标与应用菜单图标恢复正常 |
| 已知限制 | RPM 仍未签名、未进 dnf 仓库；未在 RHEL 测试；`.deb` 未拆分（§5.4）；升级不会自动卸载旧版弱依赖拉入的 Nemo/gnome-keyring（§6 清理命令） |

### 8.4 主机验收发现的图标命名 bug 与修复（0.1.0~dev20261203.2）

`.1` 首轮主机验收中，Dolphin 角标与应用菜单图标显示为 Breeze 的 `drive`（硬盘）图标。根因：Qt 的图标查找实现了 Icon Theme Specification 的**短横线回退**规则（对非 MimeTypes 上下文生效），`QIcon::fromTheme("drive-native-local")` 依次尝试 `drive-native`、`drive`，而 Breeze 主题存在 `drive`，因此在真实 KDE 会话中命中了 Breeze 图标而不是 hicolor 父主题里的本包图标；应用图标 `drive-native` 同理。修复：emblem 与应用图标改名为项目唯一前缀 `drivenative-{local,pinned,online,pending,sync,error}` / `drivenative`，同步共享 provider、Dolphin 插件映射、desktop/autostart 模板、staging 与 spec `%files`，并新增 provider 测试与 Dolphin 测试套件的 icon-name guard（旧前缀出现即失败）。验证：KDE platform-theme 环境三组对照（新名 → 本包 SVG；旧名 → Breeze `drive`；`drive` → 自身）与真实主机目视确认均通过。

### 8.5 上一版冒烟中发现并修复的封装脚本问题

首次真实全流程冒烟时 rpmbuild 本身全绿，但 `scripts/build-rpm.sh` 的封装层自检有两处误报，已修复：

1. `rpm -qp ... | grep -q` 在 `set -o pipefail` 下会因 grep 提前退出、rpm 收到 SIGPIPE 而被误判为失败（文件清单/依赖检查可能报 missing）。现在先把查询输出捕获到变量，再用 here-string 过滤，不再有 SIGPIPE。
2. multiarch 泄漏检查原先匹配任意 `x86_64-linux-gnu` 字符串，被 PyInstaller bundle 里的合法文件名（如 `_cffi_backend.cpython-312-x86_64-linux-gnu.so`）误伤；现在只匹配包内路径前缀 `^/usr/lib/x86_64-linux-gnu/`。

这两处只影响构建脚本的校验输出，不影响 spec 或包内容；最终发布构建使用修复后的脚本。

### 8.6 当前候选 0.1.0~dev20261222.1（验收清单）

本节只记录本版候选的**待验证范围**，构建/安装/桌面验证结果在完成后补充；在此之前不得视为已通过。

本版相对上一版 `.3` 的主要变化：

- 新增包级 `/etc/xdg/autostart/drive-native-login.desktop` → `drive-native --login-recovery`，只恢复已 enabled 的挂载单元并重启/调度解锁辅助单元；
- 登录自启开关 `enable/disable` 单元并写/删用户托盘入口；关闭时写用户级 `Hidden=true` 登录覆盖，尊重/保留自定义覆盖；
- 后台解锁固定 `allow_unlock=False`（只读、不激活 KWallet、不迁移、不弹窗），内部等待 300 s，解锁单元 `TimeoutStartSec=330`；GUI 保留 `allow_unlock=True` 的可解锁/迁移路径；
- 冻结包的 `systemctl` 调用（登录恢复子进程与 GUI QProcess）清理 `LD_LIBRARY_PATH`；
- deb 版本/changelog/`BUILD_VERSION` 为 `0.1.0~dev20261222.1`，RPM `Version` 为 `0.1.0~dev20261222.1`；`build-rpm.sh` 与 spec `%check` 精确比较；
- 新增登录恢复/自启测试，GUI 测试入口纳入 `autostart_test`、`login_recovery_test`。

待验证清单（构建完成后逐项填入结果，不要预填）：

| 项目 | 检查 | 预期 |
|---|---|---|
| 版本/身份 | `rpm -q --qf '%{VERSION}-%{RELEASE}\n' drive-native`、包内 `BUILD_VERSION` | RPM `0.1.0~dev20261222.1-1`；包内 `BUILD_VERSION=0.1.0~dev20261222.1` |
| 登录入口 | `rpm -ql drive-native \| grep '/etc/xdg/autostart/drive-native-login.desktop'`；`rpm -qp --configfiles` | 文件存在、`%config(noreplace)`；`Exec=/usr/bin/drive-native --login-recovery` |
| 用户单元 | 安装后 `systemctl --user is-enabled`、`systemctl --user cat` | 包安装不启用/不启动；`TimeoutStartSec=330`；fsd 单元有解锁 `ExecStartPost` |
| 登录恢复 | 启用单元、无托盘文件时登录/手工执行 `--login-recovery` | 已 enabled 单元被恢复（fsd 已 active 时重启解锁单元）；无窗口/托盘/钱包访问；禁用覆盖生效 |
| 开关/禁用 | GUI 开关、托盘文件、用户级 `drive-native-login.desktop` | 开关写/删托盘并 enable/disable 单元；关闭写 `Hidden=true`；自定义覆盖保留 |
| 后台只读解锁 | KWallet 已打开/未打开、旧 gnome-keyring 凭据 | 已打开时可读并解锁；未打开时不激活/不弹窗/不迁移，最长 300 s 后诊断退出 0；GUI 手动解锁后迁移 |
| systemctl 隔离 | 冻包 GUI 自启开关/停止、登录恢复；有/无 `LD_LIBRARY_PATH` | 宿主 systemctl 不加载 bundle 库；失败有可读诊断 |
| GUI 回归 | `scripts/test-gui.sh`（锁定 venv） | 全部模块通过；新增 `autostart_test`、`login_recovery_test`；计数以实际输出为准 |
| deb 包含 | 构建后的 `drive-native` .deb 文件清单与 conffile 标记 | 主包含 `/etc/xdg/autostart/drive-native-login.desktop`；`dpkg-deb -I` 可见 conffile |
| 真机验收 | Fedora 45 KDE（或目标机）覆盖安装/登录/禁用/解锁 | 结果待填；`.2` 的历史验收不能替代 |

## 9. 维护流程

1. 修改版本：`debian/changelog` 顶部条目用上游形式（如 `0.1.0~dev20261222.1`，`stage-docs.py` 用它生成 `BUILD_VERSION`）；`packaging/rpm/drive-native.spec` 的 `Version` 用同值的 RPM 写法（如 `0.1.0~dev20261222.1`）；两者由 `build-rpm.sh`/spec `%check` 精确校验；
2. 同步更新 spec `%changelog`；
3. 按 §3.2 在构建机执行 `scripts/build-rpm.sh`（含 Dolphin 插件的构建/注入）；
4. 用 `sha256sum`、`rpm -qp --requires/--provides/--suggests` 复核 4 个包后随发布资产上传；`SHA256SUMS` 覆盖主包与每个子包；
5. 若调整 staging 布局（`stage-linux.sh`）、可选集成分包（spec `%package -n` / `%files -n`）或 GUI 依赖（`scripts/gui-requirements.lock`），同步更新 spec `%files`、§4.4 归属表与 §5 映射表。
6. **spec 注释里不要写裸 `%install`/`%check`/`%post`/`%files` 等节名**：rpm 4.19（Fedora 40 容器即 4.19.1）会展开注释行中的宏，裸 `%install` 会被当作节开始，导致后续 preamble 的 `Name`/`Version` 被跳过而报 `Name field must be present`。注释中写 `%%install` 即可（展开后仍是 `%install`，纯注释、不影响打包行为）；rpm 4.18（Ubuntu 构建机）对此不敏感，所以问题只在 Fedora 容器构建时暴露。
