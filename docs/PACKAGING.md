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
