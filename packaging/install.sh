#!/usr/bin/env bash
# 便携包安装脚本（Linux）。需 root（sudo）。
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BIN_DEST=/usr/local/bin
[ "$(id -u)" = 0 ] || { echo "请用 sudo 运行"; exit 1; }
install -m 0755 "$HERE/bin/foliod" "$BIN_DEST/foliod"
install -m 0755 "$HERE/bin/folio" "$BIN_DEST/folio"
install -m 0755 "$HERE/bin/foliosyncd" "$BIN_DEST/foliosyncd"
id folio >/dev/null 2>&1 || useradd --system --home /var/lib/folio --shell /usr/sbin/nologin folio
install -d -o folio -g folio /var/lib/folio /etc/folio
[ -f /etc/folio/folio.toml ] || install -m 0640 "$HERE/config/folio.example.toml" /etc/folio/folio.toml
install -m 0644 "$HERE/systemd/foliod.service" /etc/systemd/system/foliod.service
install -m 0644 "$HERE/systemd/foliosyncd.service" /etc/systemd/system/foliosyncd.service
install -m 0755 "$HERE/scripts/gen-cert.sh" /usr/local/bin/folio-gen-cert 2>/dev/null || true
systemctl daemon-reload
echo "已安装。下一步："
echo "  1) 编辑 /etc/folio/folio.toml（改 token / 路径；如需 TLS 用 folio-gen-cert 生成证书并填 tls_cert/tls_key）"
echo "  2) systemctl enable --now foliod"
echo "  3) 桌面用户：foliosyncd install  或直接运行 foliosyncd 打开配置向导"
