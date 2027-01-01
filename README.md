<p align="center">
  <img src="data/icons/256.png" width="128" alt="博物 logo">
</p>

# 博物

> 本仓库：<https://github.com/yxxbc/bowu>（移植与 GXDE 适配）。上游：[Shorin-Linux/bowu](https://github.com/Shorin-Linux/bowu)，原作者 SHORiN-KiWATA，许可证 [MIT](LICENSE) 不变。

由 Rust 编写的文件管理器，极速，秒开，支持作为 portal 的文件选择器后端。

![分栏视图](data/screenshots/columns.webp)

| 图标视图 | 列表视图和预览侧栏 | 右键菜单 |
|:-:|:-:|:-:|
| ![图标视图](data/screenshots/icons.webp) | ![列表视图和预览侧栏](data/screenshots/list.webp) | ![右键菜单](data/screenshots/menu.webp) |
| **图片预览** | **视频预览** | **PDF 预览** |
| ![图片预览](data/screenshots/image.webp) | ![视频预览](data/screenshots/video.webp) | ![PDF 预览](data/screenshots/pdf.webp) |
| **Office 预览** | **压缩包预览** | **文件选择器** |
| ![Office 预览](data/screenshots/office.webp) | ![压缩包预览](data/screenshots/archive.webp) | ![文件选择器](data/screenshots/chooser.webp) |

## 设为文件选择器

博物支持作为系统的文件选择器，提供 FileChooser 功能。以 niri 为例，复制系统的 portal 配置，再加一行。已经有这个文件的话只加那一行，其他桌面换成对应的文件名：

```
mkdir -p ~/.config/xdg-desktop-portal
cp /usr/share/xdg-desktop-portal/niri-portals.conf ~/.config/xdg-desktop-portal/
echo 'org.freedesktop.impl.portal.FileChooser=bowu;' >> ~/.config/xdg-desktop-portal/niri-portals.conf
systemctl --user restart xdg-desktop-portal
```

## 命令行

```
bowu [选项] [位置…]
```

- 位置可以是文件夹、文件（打开所在文件夹并选中它）、`file://` 地址、`trash:///`、`recent:///`，或 `smb://`、`sftp://`、`mtp://`、`network:///` 等 gvfs 支持的地址。多个位置各开一个标签页，不给位置则恢复上次的标签页。
- `-q`、`--quit`：关闭所有博物窗口并记住标签页。还有文件操作没完成的窗口不会关闭。
- `-h`、`--help`：显示帮助。
- `-V`、`--version`：显示版本。

## 语言

系统语言为中文时，界面显示中文，其他语言显示英文。单独改变博物的语言，用 `LANGUAGE` 启动，例如 `LANGUAGE=en bowu`。其他程序打开的文件选择窗口跟随 systemd 用户服务的语言，和博物不一致时，在 `~/.config/environment.d/` 里设置 `LANG`，重新登录后生效。

## 配置文件

博物的设置保存在 `~/.config/bowu/config`，文件选择窗口的设置保存在 `~/.config/bowu/chooser`，只记录改过的项。系统或桌面环境可以在 `/etc/xdg/bowu/` 提供同名文件作为默认值，用户的设置优先。

侧栏默认显示文档、下载、音乐、图片和视频文件夹。在配置文件里用 `place=` 指定显示哪些，每行一个，写 `user-dirs.dirs` 里的名称或以 `~/` 开头的路径：

```ini
place=DOCUMENTS
place=PROJECTS
place=~/.config
```

只写一行空的 `place=` 表示都不显示。

从博物启动 exe 和 AppImage 时，如果已有缩略图，博物会在 `~/.local/share/applications/` 写入 `bowu-*.desktop`，供桌面显示程序自己的图标，菜单里不会出现。程序删除后，对应的文件会在下次写入时清理。网络位置和移动设备上的程序不写入。

## GXDE 适配

- 文件列表把非 UTF-8 字节和控制字符显示为 `\xNN`，不显示乱码。
- `data/icons` 里的图标会安装到 `hicolor`、`gxde`、`gxde-dark`、`deepin` 主题（`apps/bowu.png`），供 GXDE 的启动器、dock 显示博物图标。
- GTK 主题名、图标主题名、字体直接跟随 GXDE 的 `gsettings`（`gtk-theme`、`icon-theme`、`font-name`）和 `~/.config/gtk-3.0/settings.ini`。

## 自动更新（wmlUpdate）

「检查更新…」菜单项通过 [wmlUpdate](https://github.com/yxxbc/wmlUpdate) 的 sidecar CLI `wml-update` 检查并安装新版本。配置文件是仓库里的 `updates/updater.json`，安装到 `/usr/share/bowu/updater.json` 或 `~/.config/bowu/updater.json`，也可以用 `WML_UPDATE_CONFIG` 指定；`WML_UPDATE` 指定 `wml-update` 可执行文件。没有安装 `wml-update` 时，菜单会提示去哪获取。

## 许可证

[MIT](LICENSE)
