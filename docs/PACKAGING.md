# 源码与打包格式（.deb / .rpm）

本项目的**程序源码与运行时行为不区分包格式**。`.deb`、`.rpm` 只是同一份程序的两种安装方式：

- 同一源码提交、同一 `scripts/build-linux.sh` 构建（Rust 二进制 + GIO 模块 + PyInstaller GUI）；
- 同一 `scripts/stage-linux.sh` 安装树（native、GUI、GIO 模块、桌面入口、systemd 用户单元、共享状态 provider、状态图标、可选文件管理器集成）；
- `.deb` 与 `.rpm` 的差别只在**包管理器元数据**（依赖语法、包拆分方式、安装/卸载脚本机制）和构建产物元数据（build-id/归档时间戳等），不在程序代码里。

```
源码 + build-linux.sh ──► build/ ──► stage-linux.sh ──► stage/（唯一安装树）
                                                       ├─ debian/control + debian/rules ──► .deb
                                                       └─ packaging/rpm/*.spec + build-rpm.sh ──► .rpm
```

## 主包与可选的文件管理器集成

主包只包含程序本身（二进制、GUI、GIO 模块、桌面入口、systemd 用户单元、共享 provider、状态图标），**不依赖也不推荐任何文件管理器或其 Python 绑定**。文件管理器状态集成是独立可选包：

| 集成 | `.rpm` 包 | `.deb` 包 | 运行时依赖 |
|---|---|---|---|
| Nemo | `drive-native-nemo` | `drive-native-nemo` | `nemo-python`、`python3-gobject` |
| Nautilus | `drive-native-nautilus` | `drive-native-nautilus` | `nautilus-python`（deb：`python3-nautilus`）、`python3-gobject` |
| Dolphin（KF6 叠加图标） | `drive-native-dolphin` | 仅在 KF6 构建环境提供 | `kf6-kio-core-libs` |

安装示例：

```sh
# RPM（Fedora/RHEL）
sudo dnf install ./drive-native-<版本>-1.x86_64.rpm                    # 只装程序
sudo dnf install ./drive-native-dolphin-<版本>-1.x86_64.rpm           # KDE/Dolphin 用户按需

# DEB（Debian/Ubuntu）
sudo apt install ./drive-native_<版本>_amd64.deb                      # 只装程序
sudo apt install ./drive-native-nautilus_<版本>_amd64.deb             # GNOME/Nautilus 用户按需
sudo apt install ./drive-native-nemo_<版本>_amd64.deb                 # Nemo 用户按需
```

说明：

- `nemo-python` / `python3-nautilus` 由对应发行版仓库提供；目标源没有这些包时只有该可选包不可用，主程序不受影响。
- Ubuntu 24.04 使用 KF5 Plasma/Dolphin，而 Dolphin 叠加图标插件需要 KF6；因此该发行版构建的 `.deb` 不包含 `drive-native-dolphin`。面向 KF6 发行版（如 Fedora/RHEL 10+、未来的 Debian/Ubuntu KF6）构建时，deb 打包可以同样包含该二进制包（源码与插件代码相同，只是构建环境的 KF6 工具链可用性不同）。
- 升级不会自动卸载旧版曾作为弱依赖拉入的 `nemo`/`gnome-keyring` 等包；确认不需要后可手动移除（见 `docs/RPM_INTEGRATION.md` §6）。
- 凭据存储与包格式无关：KDE 下优先 KWallet（随登录自动解锁），GNOME/其他桌面走 Secret Service。

## 构建

```sh
# 统一安装树（在 Ubuntu 24.04 或兼容构建机上）
bash scripts/build-linux.sh "$PWD/build"
bash scripts/stage-linux.sh "$PWD/build" "$PWD/stage" /path/to/libdrive_native_dolphin.so   # 可选插件

# .deb
GUI_PYTHON=/path/to/venv/bin/python dpkg-buildpackage -b -us -uc

# .rpm（Ubuntu 构建机可用 rpm 4.18；Fedora 构建机可用容器内 rpm 4.19）
DRIVE_NATIVE_SOURCE_COMMIT="$(git rev-parse HEAD)" \
  GUI_PYTHON=/path/to/venv/bin/python \
  bash scripts/build-rpm.sh /path/to/output --dolphin-plugin /path/to/libdrive_native_dolphin.so
```

更细的 RPM 打包说明、依赖映射与验证记录见 [RPM_INTEGRATION.md](RPM_INTEGRATION.md)；Ubuntu 桌面集成记录见 [UBUNTU_INTEGRATION.md](UBUNTU_INTEGRATION.md)。

## 当前版本 0.1.0~dev20261203.3 的构建记录

构建机：`workstation202611`（Ubuntu 24.04，32 核；Rust 1.99，rpm/rpmbuild 4.18.2，dpkg-buildpackage 1.22）。
源码：提交 `e60bbf9f28dde4e5bab69734b0e4f0ac9dc37ebe`（3225 个文件；构建前按文件哈希与提交内容逐一核对），
`DRIVE_NATIVE_SOURCE_COMMIT=e60bbf9…`、`BUILD_VERSION=0.1.0~dev20261203.3`。
构建输入：`scripts/build-linux.sh` 一套（cargo release + GIO + PyInstaller GUI）+ `scripts/stage-linux.sh` 一套安装树；
Dolphin 插件复用同源（`desktop/dolphin` 未改动）的 KF6 构建产物（strip 后 172,520 B / sha256 `1e893e17…`），由 RPM 阶段注入。

| 产物 | 大小 (B) | SHA256 |
|---|---:|---|
| `drive-native_0.1.0~dev20261203.3_amd64.deb` | 55,465,710 | `b974da3cff3a1509650ad1b210dd1f73ed50ec6c18ae26f88f702ba836976d2b` |
| `drive-native-nemo_…_amd64.deb` | 16,984 | `783a824eac1d4473514fe40dece091be7d2b434e1b8eebc7f59d3f9aaa8a2ee4` |
| `drive-native-nautilus_…_amd64.deb` | 16,952 | `2b2877610cde6be9643f1f902a180ce7a05f92923d87d78788dbba9ed6612045` |
| `drive-native-0.1.0~dev20261203.3-1.x86_64.rpm` | 49,069,773 | `d89f1be46c70354a2cdcdb28ff068f3298a12cd328979a6019a16428fc7b8f7b` |
| `drive-native-dolphin-…rpm` | 71,249 | `92e0c0655d4ed73ac6185a381d82606c8f1ac900488894ac2911879db516c256` |
| `drive-native-nautilus-…rpm` | 12,537 | `ca381b18542b13aa6549a40cb56313dfb53b8f59e2c993d160fbca435ee120b5` |
| `drive-native-nemo-…rpm` | 12,517 | `301559d0b5508f3b11edc9553c38f8d99029189d046242814806e63e545e4447` |

验证结果：

- `dpkg-buildpackage -b -us -uc` 成功；cargo `1508 passed / 0 failed / 99 ignored`，GUI `31 模块 / 414 tests / 0 failed`。
- 主包（两种格式）均不含 `nemo-python` / `nautilus-python` 扩展文件；`drive-native` deb `Depends` 不含 `python3-gi`、`nemo-python | python3-nautilus`，`Recommends` 仅 Noto CJK，`Suggests` 两个可选包；RPM 主包 `Requires` 无对应依赖、`Suggests` 三个子包。
- 可选包文件/依赖：deb `drive-native-nemo`/`drive-native-nautilus` 各自只含扩展并依赖 `nemo-python`/`python3-nautilus` + `python3-gi`；RPM 同构，Dolphin 子包含 KF6 插件并 `Supplements: dolphin`，Nemo/Nautilus 子包也带 `Supplements: nemo`/`nautilus`（反向弱依赖，best-effort）。
- 包内身份：两种格式的 `BUILD_VERSION=0.1.0~dev20261203.3`、`SOURCE_COMMIT=e60bbf9…`；deb 主包含 7 个 `drivenative-*` 图标 + 4 个用户单元 + GIO 模块，RPM 主包同样，且插件在独立子包。

> 本轮构建只做静态/打包级验证（工作机发版构建），**未做真实 Fedora 主机安装冒烟**（按要求避免占用用户的 KDE 桌面）；上一轮 `.2` 的 Fedora 45 容器安装冒烟与真实主机验收记录仍有效（见 [RPM_INTEGRATION.md](RPM_INTEGRATION.md) §8.3/§8.4），本轮未改动程序运行时代码，仅打包定义与注释/文档变化。
