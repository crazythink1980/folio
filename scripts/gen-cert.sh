#!/usr/bin/env bash
# 生成测试用 PKI：CA + 服务器叶子证书。
# 用法: gen-cert.sh [输出目录] [SAN 列表]
#   SAN 默认 "DNS:localhost,IP:127.0.0.1"；真实服务器示例：
#   ./scripts/gen-cert.sh /etc/folio/tls "DNS:localhost,IP:127.0.0.1,DNS:folio01.corp.example.com,IP:192.168.10.20"
# 生产替换：tls_cert=企业签发的叶子证书(pem,可含链)，tls_key=其私钥；客户端 ca_cert=对应 CA。
set -euo pipefail
OUT="${1:-certs}"
SAN="${2:-${FOLIO_CERT_SAN:-DNS:localhost,IP:127.0.0.1}}"
mkdir -p "$OUT"; cd "$OUT"
openssl genrsa -out ca.key 2048
openssl req -x509 -new -nodes -key ca.key -sha256 -days 3650 -subj "/CN=folio-ca" -out ca.crt
openssl genrsa -out key.pem 2048
openssl req -new -key key.pem -subj "/CN=folio" -out server.csr
printf 'subjectAltName=%s\nextendedKeyUsage=serverAuth\n' "$SAN" > san.cnf
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 825 -sha256 -extfile san.cnf -out cert.pem
rm -f server.csr san.cnf ca.srl
echo "生成: $OUT/ca.crt(CA) $OUT/cert.pem(服务器叶子) $OUT/key.pem $OUT/ca.key  SAN=$SAN"
