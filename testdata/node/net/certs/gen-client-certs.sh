#!/bin/sh
# Regenerates the mTLS / PKCS#12 test material next to this script (the
# fixtures only read the checked-in files; nothing runs this script).
#
#   client-ca-cert.pem / client-ca-key.pem  "Kataan Test Client CA"
#   client-cert.pem / client-key.pem        "Kataan Test Client", signed by
#                                            it, extKeyUsage clientAuth
#   rogue-cert.pem / rogue-key.pem          a self-signed client certificate
#                                            no CA vouches for
#   server.pfx                              key.pem + cert.pem + ca-cert.pem
#                                            as PKCS#12, passphrase "kataan"
#
# All keys are P-256; certificates are valid for 100 years. Needs OpenSSL 3.
set -eu
cd "$(dirname "$0")"
days=36500

openssl ecparam -name prime256v1 -genkey -noout -out client-ca-key.pem
openssl req -x509 -new -key client-ca-key.pem -sha256 -days "$days" \
  -subj "/CN=Kataan Test Client CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -out client-ca-cert.pem

openssl ecparam -name prime256v1 -genkey -noout -out client-key.pem
openssl req -new -key client-key.pem -subj "/O=Kataan/CN=Kataan Test Client" -out client.csr
printf 'basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\nkeyUsage=critical,digitalSignature\n' > client.ext
openssl x509 -req -in client.csr -CA client-ca-cert.pem -CAkey client-ca-key.pem \
  -CAcreateserial -sha256 -days "$days" -extfile client.ext -out client-cert.pem
rm -f client.csr client.ext client-ca-cert.srl

openssl ecparam -name prime256v1 -genkey -noout -out rogue-key.pem
openssl req -x509 -new -key rogue-key.pem -sha256 -days "$days" \
  -subj "/CN=Kataan Rogue Client" \
  -addext "extendedKeyUsage=clientAuth" \
  -out rogue-cert.pem

openssl pkcs12 -export -inkey key.pem -in cert.pem -certfile ca-cert.pem \
  -passout pass:kataan -name "Kataan Test Server" -out server.pfx
