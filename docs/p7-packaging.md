# 打包与分发（P7）

## 已产出：便携 tar.gz（Linux）
`scripts/build-dist.sh` 产出 `dist/folio-<ver>-linux-x86_64.tar.gz`，含：
```
bin/{foliod,folio,foliosyncd}          # 服务端 / 管理 CLI / 同步客户端（桌面版）
config/{folio.example.toml,foliosyncd.example.toml}
systemd/{foliod.service,foliosyncd.service}
scripts/folio-gen-cert.sh              # 自签证书生成（可替换企业证书）
install.sh                             # 安装到 /usr/local/bin + /etc/folio + systemd
```
安装：`sudo ./install.sh` → 编辑 `/etc/folio/folio.toml` → `systemctl enable --now foliod`；桌面用户运行 `foliosyncd` 走向导。

## deb（Debian/Ubuntu）
本机无 `dpkg-deb`，在有它的机器上：
```bash
OUT=dist/deb/folio; rm -rf dist/deb; mkdir -p "$OUT/DEBIAN" "$OUT/usr/local/bin" "$OUT/etc/folio" "$OUT/lib/systemd/system"
cp target/release/{foliod,folio,foliosyncd} "$OUT/usr/local/bin/"
cp packaging/config/folio.example.toml "$OUT/etc/folio/folio.toml"
cp packaging/systemd/*.service "$OUT/lib/systemd/system/"
cat > "$OUT/DEBIAN/control" <<'C'
Package: folio
Version: 0.1.0
Architecture: amd64
Maintainer: Folio <dev@folio.local>
Description: Folio block sync server + client
C
dpkg-deb --build "$OUT" dist/folio_0.1.0_amd64.deb
```

## rpm（Fedora/RHEL，本机有 rpmbuild）
在 `SOURCES` 放便携 tarball，写最小 spec：`%install` 复制 `bin/*`→`%{_bindir}`、`config`→`%{_sysconfdir}/folio`、`*.service`→`%{_unitdir}`、`%pre` 建 `folio` 用户、`%post` `systemctl daemon-reload`。`rpmbuild -ba folio.spec` 产出 `.rpm`。

## AppImage（Linux 桌面客户端）
用 `linuxdeploy` + `appimagetool` 打包 `foliosyncd`（含 GTK/appindicator 依赖），生成单文件 `Folio-0.1.0-x86_64.AppImage`。需 FUSE 运行；或提供 `--appimage-extract` 兼容。桌面入口 `.desktop` + 图标。

## Windows MSI
- 用 **WiX Toolset** 或 **Inno Setup** 打 `.msi/.exe`，包含 `foliod.exe / foliosyncd.exe / folio.exe`。
- 服务用 `sc create foliod binPath=...` 或 [WinSW](https://github.com/winsw/winsw) 包一层；托盘/向导已内置于 `foliosyncd`（需双击运行或装启动项）。
- WebDAV 挂载走资源管理器（`net use`），sync 客户端走 `foliosyncd`。
- 代码签名（Authenticode）后分发。

## macOS DMG
- `pkgbuild` 打组件包 → `productbuild` 出 `.pkg` → `hdiutil create` 出 `.dmg`。
- 公证：`codesign --deep --sign "Developer ID"` + `xcrun notarytool submit` + `stapler staple`。
- 开机自启用 **LaunchAgent** `~/Library/LaunchAgents/com.folio.syncd.plist`（`foliosyncd install` 可写）。托盘走 macOS 菜单栏。

## 签名与校验
- 发布物提供 `SHA256SUMS` 与签名；`folio --version`/`foliod --version` 便于确认版本。
- 生产 TLS 用企业证书替换（见 [p7-runbook.md](p7-runbook.md) TLS 章节）。
