#!/bin/sh
# Regenerates the RSA / encrypted-key test material next to this script (the
# fixtures only read the checked-in files; nothing runs this script).
#
#   rsa-ca-cert.pem / rsa-ca-key.pem      "Kataan Test RSA CA" (RSA 2048)
#   rsa-cert.pem / rsa-key.pem            "localhost" (RSA 2048) signed by
#                                          it: subjectAltName, authority
#                                          information access, serverAuth +
#                                          clientAuth
#   rsa-key-pkcs8-enc.pem                 rsa-key.pem as PKCS#8 PBES2
#                                          (AES-256-CBC), passphrase "kataan"
#   rsa-key-trad-enc.pem                  rsa-key.pem as traditional PEM
#                                          (Proc-Type: 4,ENCRYPTED,
#                                          AES-128-CBC), passphrase "kataan"
#   key-trad-enc.pem                      key.pem (EC) as traditional PEM
#                                          (DES-EDE3-CBC), passphrase "kataan"
#
# Certificates are valid for 100 years. Needs OpenSSL 3.
set -eu
cd "$(dirname "$0")"
days=36500

openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out rsa-ca-key.pem
openssl req -x509 -new -key rsa-ca-key.pem -sha256 -days "$days" \
  -subj "/C=JP/O=Kataan/CN=Kataan Test RSA CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -out rsa-ca-cert.pem

openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out rsa-key.pem
openssl req -new -key rsa-key.pem -subj "/C=JP/O=Kataan/OU=Tests/CN=localhost" -out rsa.csr
{
  echo "basicConstraints=CA:FALSE"
  echo "keyUsage=critical,digitalSignature,keyEncipherment"
  echo "extendedKeyUsage=serverAuth,clientAuth"
  echo "subjectAltName=DNS:localhost,DNS:*.localhost,IP:127.0.0.1"
  echo "authorityInfoAccess=OCSP;URI:http://ocsp.kataan.invalid/,caIssuers;URI:http://ca.kataan.invalid/rsa-ca.der"
} > rsa.ext
openssl x509 -req -in rsa.csr -CA rsa-ca-cert.pem -CAkey rsa-ca-key.pem \
  -CAcreateserial -sha256 -days "$days" -extfile rsa.ext -out rsa-cert.pem
rm -f rsa.csr rsa.ext rsa-ca-cert.srl

openssl pkcs8 -topk8 -in rsa-key.pem -v2 aes-256-cbc -passout pass:kataan -out rsa-key-pkcs8-enc.pem
openssl rsa -in rsa-key.pem -traditional -aes128 -passout pass:kataan -out rsa-key-trad-enc.pem
openssl ec -in key.pem -des3 -passout pass:kataan -out key-trad-enc.pem
