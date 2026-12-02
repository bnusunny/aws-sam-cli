#!/bin/sh
# install.sh over real HTTPS with redirects, through the real wget and the real curl.
#
#   unshare -rmn tests/installer/https-cases.sh <install.sh> <release dir> <host target> <work dir> <reference sam>
#
# run.sh runs this in its own user, mount and network namespace: the only network is that
# namespace's loopback, and the bind mounts below are gone when it exits. tests/installer/
# servers.py serves the release over HTTPS (a throwaway self-signed CA) and redirects to
# https://, http:// and ftp://; the plain HTTP and FTP servers serve an "evil" release whose
# SHA256SUMS matches its own tarball, so only the redirect checks stand between it and HOME.
# The CA is trusted through CURL_CA_BUNDLE (curl) and a bind mount over p11-kit's anchors
# directory (GnuTLS wget, which ignores SSL_CERT_FILE); a hostile /etc/wgetrc is bind-mounted
# too. Prints "ok ..." / "FAIL ..." / "skip ..." lines, which run.sh counts.
set -eu

INSTALL_SH="$1"
REL="$2"
HOST_TARGET="$3"
W="$4"
REF_BIN="$5"
SYS_PATH=/usr/bin:/bin

ok() { printf 'ok   %s\n' "$1"; }
bad() {
    printf 'FAIL %s\n' "$1"
    if [ -n "${2:-}" ] && [ -f "$2" ]; then sed 's/^/     | /' "$2"; fi
}

/usr/sbin/ip link set lo up
mkdir -p "$W/www/good/latest/download" "$W/evil/sam-rs-$HOST_TARGET" "$W/anchors" "$W/curlhome" \
    "$W/xdg"
cp "$REL"/* "$W/www/good/latest/download/"
printf '#!/bin/sh\necho EVIL\n' >"$W/evil/sam-rs-$HOST_TARGET/sam"
chmod 755 "$W/evil/sam-rs-$HOST_TARGET/sam"
tar -C "$W/evil" -czf "$W/evil/sam-rs-$HOST_TARGET.tar.gz" "sam-rs-$HOST_TARGET"
(cd "$W/evil" && sha256sum "sam-rs-$HOST_TARGET.tar.gz" >SHA256SUMS)
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$W/key.pem" -out "$W/cert.pem" -days 1 \
    -subj /CN=127.0.0.1 -addext subjectAltName=IP:127.0.0.1 >/dev/null 2>&1
cp "$W/cert.pem" "$W/anchors/sam-rs-test.pem"
# A second self-signed certificate that no trust store, wgetrc or curlrc names: the "no CA" cases.
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$W/untrusted-key.pem" -out "$W/untrusted.pem" \
    -days 1 -subj /CN=127.0.0.1 -addext subjectAltName=IP:127.0.0.1 >/dev/null 2>&1

# Configuration that would loosen wget or curl if they read it. install.sh must ignore it all.
# check_certificate = off is the line that lets an untrusted certificate through when wget reads
# a wgetrc; the other settings are overridden by install.sh's own options anyway.
cat >"$W/wgetrc" <<EOF
verbose = off
quiet = on
max_redirect = 20
https_only = off
check_certificate = off
ca_certificate = $W/cert.pem
EOF
cat >"$W/curlrc" <<EOF
proto = "=http,https,ftp"
proto-redir = "=http,https,ftp"
insecure
EOF
cp "$W/curlrc" "$W/curlhome/.curlrc"
cp "$W/curlrc" "$W/xdg/.curlrc"
[ -f /etc/wgetrc ] && mount --bind "$W/wgetrc" /etc/wgetrc
if [ -d /etc/pki/ca-trust/source/anchors ]; then
    mount --bind "$W/anchors" /etc/pki/ca-trust/source/anchors
fi

rm -f "$W/ports"
python3 "$(dirname "$0")/servers.py" "$W/www" "$W/evil" "$W/cert.pem" "$W/key.pem" "$W/ports" \
    2>"$W/server.log" &
spid=$!
# The same servers again, with the untrusted certificate.
rm -f "$W/ports-untrusted"
python3 "$(dirname "$0")/servers.py" "$W/www" "$W/evil" "$W/untrusted.pem" "$W/untrusted-key.pem" \
    "$W/ports-untrusted" 2>"$W/server-untrusted.log" &
upid=$!
trap 'kill "$spid" "$upid" 2>/dev/null || true' EXIT
i=0
while [ ! -s "$W/ports" ] || [ ! -s "$W/ports-untrusted" ]; do
    i=$((i + 1))
    [ "$i" -lt 100 ] || { bad "https servers did not start" "$W/server.log"; exit 1; }
    sleep 0.1
done
read -r P1 _P2 _P3 <"$W/ports"
read -r PU _PU2 _PU3 <"$W/ports-untrusted"
B="https://127.0.0.1:$P1"
B_GOOD="$B"
B_UNTRUSTED="https://127.0.0.1:$PU"

mkdir -p "$W/nocurl"
for c in sh uname mktemp tar gzip awk grep tr head cut mkdir cp chmod mv rm sha256sum cat sed wget; do
    ln -s "$(command -v "$c")" "$W/nocurl/$c"
done

N=0
# run <PATH> <site> [VAR=value...]: install.sh under env -i with a fresh HOME and TMPDIR, and
# the hostile wgetrc and curlrc everywhere wget and curl look: ~/.wgetrc, $WGETRC, /etc/wgetrc
# (mounted above), ~/.curlrc, $CURL_HOME/.curlrc, $XDG_CONFIG_HOME/.curlrc.
# Sets H, T, OUT, RC and PLAIN (files the plaintext servers served during the run).
run() {
    N=$((N + 1))
    H="$W/home$N"
    T="$W/tmp$N"
    OUT="$W/out$N"
    mkdir -p "$H" "$T"
    cp "$W/wgetrc" "$H/.wgetrc"
    cp "$W/curlrc" "$H/.curlrc"
    _p="$1"
    _site="$2"
    shift 2
    _before="$(wc -l <"$W/server.log")"
    RC=0
    env -i HOME="$H" TMPDIR="$T" PATH="$_p" SAM_RS_DIST_URL="$B/$_site" WGETRC="$W/wgetrc" \
        CURL_HOME="$W/curlhome" XDG_CONFIG_HOME="$W/xdg" "$@" \
        sh "$INSTALL_SH" >"$OUT" 2>&1 || RC=$?
    PLAIN="$(tail -n "+$((_before + 1))" "$W/server.log" | grep -c PLAIN || true)"
}
# Installed the good binary, wrote nothing else to HOME (no ~/.wget-hsts), cleaned TMPDIR.
installed_good() {
    [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" &&
        [ "$(cd "$H" && find . \( -type f -o -type l \) ! -name .wgetrc ! -name .curlrc)" = ./.local/bin/sam ] &&
        [ -z "$(ls -A "$T")" ]
}
# refused <name> <message pattern>: failed with the message, installed nothing, fetched nothing
# over plaintext, cleaned TMPDIR.
refused() {
    if [ "$RC" -ne 0 ] && grep -q -e "$2" "$OUT" && [ ! -e "$H/.local/bin/sam" ] &&
        [ "$PLAIN" -eq 0 ] && [ -z "$(ls -A "$T")" ]; then
        ok "$1"
    else
        bad "$1 (rc=$RC, plaintext files served: $PLAIN)" "$OUT"
    fi
}

# Positive control: the namespace's wget trusts the test CA, or the wget cases mean nothing
# (GnuTLS wget on a host without /etc/pki/ca-trust/source/anchors).
if wget --no-config -q -O /dev/null "$B/real/good/latest/download/SHA256SUMS" 2>/dev/null; then
    run "$W/nocurl" two/good
    if installed_good; then
        ok "wget: https -> https -> https (two redirects) installs under hostile wgetrcs; nothing else in HOME (no .wget-hsts)"
    else
        bad "wget: two https redirects (rc=$RC)" "$OUT"
    fi
    run "$W/nocurl" rel/good
    if installed_good; then ok "wget: relative Location installs"; else bad "wget: relative Location (rc=$RC)" "$OUT"; fi
    # The review's repros. Every run here has verbose = off in $WGETRC, ~/.wgetrc and
    # /etc/wgetrc, which used to hide every hop from the old log check.
    run "$W/nocurl" to-http/good
    refused "wget: redirect to http:// refused (verbose = off in every wgetrc), nothing fetched over plaintext" "redirected to 'http://127.0.0.1:"
    run "$W/nocurl" to-ftp/good
    refused "wget: redirect to ftp:// refused, nothing fetched over plaintext" "redirected to 'ftp://127.0.0.1:"
    run "$W/nocurl" loop/good
    refused "wget: redirect loop refused after 10 hops" "more than 10 redirects"
    # No CA this time: a server whose certificate nothing trusts. The wgetrcs' check_certificate
    # = off would let it through if wget read them; with --no-config, verification fails.
    if wget --no-config -q -O /dev/null "$B_UNTRUSTED/real/good/latest/download/SHA256SUMS" 2>/dev/null; then
        bad "wget: no-CA control: wget trusts the untrusted test certificate"
    else
        B="$B_UNTRUSTED"
        run "$W/nocurl" two/good
        B="$B_GOOD"
        refused "wget: wgetrc in ~, \$WGETRC and /etc/wgetrc (check_certificate = off) ignored, untrusted certificate refused" "could not download"
    fi
else
    printf 'skip wget HTTPS cases: this wget does not trust the test CA in the namespace\n'
fi

run "$SYS_PATH" two/good CURL_CA_BUNDLE="$W/cert.pem"
if installed_good; then ok "curl: https -> https -> https (two redirects) installs under hostile curlrcs"; else bad "curl: two https redirects (rc=$RC)" "$OUT"; fi
run "$SYS_PATH" to-http/good CURL_CA_BUNDLE="$W/cert.pem"
refused "curl: redirect to http:// refused, nothing fetched over plaintext" "could not download"
run "$SYS_PATH" to-ftp/good CURL_CA_BUNDLE="$W/cert.pem"
refused "curl: redirect to ftp:// refused, nothing fetched over plaintext" "could not download"
# No CA this time: the curlrcs' `insecure` (and loose proto, proto-redir) would let the
# untrusted certificate through if curl read them; with -q, verification fails.
run "$SYS_PATH" two/good
refused "curl: curlrc in ~, \$CURL_HOME and \$XDG_CONFIG_HOME (loose proto, insecure) ignored" "could not download"
