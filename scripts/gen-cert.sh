#!/usr/bin/env bash
# 生成测试用 PKI：CA + 服务器叶子证书（SAN=localhost,127.0.0.1）。
# 生产替换：tls_cert=企业签发的叶子证书(pem,可含链)，tls_key=其私钥；客户端 ca_cert=对应 CA。
set -euo pipefail
OUT="${1:-certs}"; mkdir -p "$OUT"; cd "$OUT"
openssl genrsa -out ca.key 2048
openssl req -x509 -new -nodes -key ca.key -sha256 -days 3650 -subj "/CN=folio-ca" -out ca.crt
openssl genrsa -out key.pem 2048
openssl req -new -key key.pem -subj "/CN=folio" -out server.csr
printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n' > san.cnf
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 825 -sha256 -extfile san.cnf -out cert.pem
rm -f server.csr san.cnf ca.srl
echo "生成: $OUT/ca.crt(CA) $OUT/cert.pem(服务器叶子) $OUT/key.pem $OUT/ca.key"
