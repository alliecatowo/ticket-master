#!/bin/sh
# Regression test for scripts/install.sh integrity checks. Builds a tiny fake release tarball and
# asserts: install fails without a .sha256, fails on a wrong one, succeeds with a right one, and
# the override env var works. Run: sh scripts/test-install.sh
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/pkg/tm-test/bin"
printf '#!/bin/sh\necho tm-test\n' >"$work/pkg/tm-test/bin/tm"
chmod 755 "$work/pkg/tm-test/bin/tm"
tar czf "$work/tm-test.tar.gz" -C "$work/pkg" tm-test

sha() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | awk '{print $1}'; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# 1. no checksum file -> refused, nothing installed
if PREFIX="$work/p1" sh "$here/install.sh" "$work/tm-test.tar.gz" >/dev/null 2>&1; then fail "installed without a .sha256"; fi
[ ! -e "$work/p1/bin/tm" ] || fail "binary present after refused install"

# 2. wrong checksum -> refused
echo "0000000000000000000000000000000000000000000000000000000000000000  tm-test.tar.gz" >"$work/tm-test.tar.gz.sha256"
if PREFIX="$work/p2" sh "$here/install.sh" "$work/tm-test.tar.gz" >/dev/null 2>&1; then fail "installed with a wrong checksum"; fi

# 3. empty checksum file -> refused
: >"$work/tm-test.tar.gz.sha256"
if PREFIX="$work/p3" sh "$here/install.sh" "$work/tm-test.tar.gz" >/dev/null 2>&1; then fail "installed with an empty checksum file"; fi

# 4. right checksum -> installed
echo "$(sha "$work/tm-test.tar.gz")  tm-test.tar.gz" >"$work/tm-test.tar.gz.sha256"
PREFIX="$work/p4" sh "$here/install.sh" "$work/tm-test.tar.gz" >"$work/out4" 2>&1 || { cat "$work/out4" >&2; fail "valid install failed"; }
[ -x "$work/p4/bin/tm" ] || fail "binary missing after valid install"

# 5. explicit override with no checksum file
rm "$work/tm-test.tar.gz.sha256"
TM_INSTALL_ALLOW_UNVERIFIED=1 PREFIX="$work/p5" sh "$here/install.sh" "$work/tm-test.tar.gz" >/dev/null 2>&1 || fail "override install failed"

# 6. download path, with a stub curl (serves $work/release) and a signed-out stub gh: no network
mkdir -p "$work/stub" "$work/release"
cat >"$work/stub/curl" <<'STUB'
#!/bin/sh
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift ;;
    -w) effective=1; shift ;;
    https://*) url="$1" ;;
  esac
  shift
done
if [ -n "${effective:-}" ]; then
  printf '%s' "${url%/latest}/tag/v9.9.9"
  exit 0
fi
case "$url" in
  */releases/download/v9.9.9/*) ;;
  *) exit 22 ;;
esac
case "$url" in
  *.sha256) src="$FIXTURES/asset.sha256" ;;
  *) src="$FIXTURES/asset" ;;
esac
[ -f "$src" ] || exit 22
cp "$src" "$out"
STUB
printf '#!/bin/sh\nexit 1\n' >"$work/stub/gh"
chmod 755 "$work/stub/curl" "$work/stub/gh"
download() { PATH="$work/stub:$PATH" FIXTURES="$work/release" PREFIX="$1" sh "$here/install.sh" >"$work/out" 2>&1; }
refused() { [ ! -e "$1/bin/tm" ] || fail "binary present after refused download"; }

cp "$work/tm-test.tar.gz" "$work/release/asset"
# missing checksum asset -> refused, even with the local-tarball override
if (export TM_INSTALL_ALLOW_UNVERIFIED=1; download "$work/d1"); then fail "installed a download with no .sha256"; fi
refused "$work/d1"

# good download while signed out of gh -> installed
echo "$(sha "$work/release/asset")  asset" >"$work/release/asset.sha256"
download "$work/d2" || { cat "$work/out" >&2; fail "anonymous download install failed"; }
[ -x "$work/d2/bin/tm" ] || fail "binary missing after anonymous install"

# required attestation that cannot be verified -> refused
if (export TM_REQUIRE_ATTESTATION=1; download "$work/d3"); then fail "installed without the required attestation"; fi
refused "$work/d3"

# gh not installed at all: PATH holds only the stub curl and the tools the script needs
mkdir "$work/nogh"
# (each wrapper restores the real PATH, since some tools are themselves shims that need it)
for tool in uname mktemp tar gzip shasum sha256sum awk find head mkdir cp chmod mv rm; do
  real="$(command -v "$tool")" || continue
  printf '#!/bin/sh\nPATH="%s"; export PATH\nexec "%s" "$@"\n' "$PATH" "$real" >"$work/nogh/$tool"
done
chmod 755 "$work/nogh"/*
cp "$work/stub/curl" "$work/nogh/curl"
PATH="$work/nogh" FIXTURES="$work/release" PREFIX="$work/d5" /bin/sh "$here/install.sh" >"$work/out" 2>&1 ||
  { cat "$work/out" >&2; fail "install without gh failed"; }
[ -x "$work/d5/bin/tm" ] || fail "binary missing after install without gh"

# corrupt asset -> refused
echo corrupt >>"$work/release/asset"
if download "$work/d4"; then fail "installed a corrupt download"; fi
grep -q "checksum mismatch" "$work/out" || fail "corrupt download failed for another reason"
refused "$work/d4"

echo "install.sh integrity checks OK"
