#!/bin/sh
set -eu
export LC_ALL=C
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
asset=agentusage-linux-x86_64
out=${CARGO_TARGET_DIR:-target}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
test -n "$version"
if test -f VERSION; then test "$(cat VERSION)" = "$version"; fi
: "${CC_x86_64_unknown_linux_musl:=x86_64-linux-musl-gcc}"
export CC_x86_64_unknown_linux_musl
command -v "$CC_x86_64_unknown_linux_musl" >/dev/null || {
    echo "Missing musl C compiler. Set CC_x86_64_unknown_linux_musl to musl-gcc or its absolute path." >&2
    exit 1
}
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="--remap-path-prefix=$PWD=/src --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
cargo build --locked --release --target "$target"
bin="$out/$target/release/agentusage"
test "$("$bin" --version)" = "agentusage $version"
readelf -h "$bin" | grep -q 'Machine:.*X86-64'
readelf -l -d "$bin" > "$out/$target/release/elf.txt"
if grep -Eq 'INTERP|NEEDED' "$out/$target/release/elf.txt"; then
    echo "Unexpected dynamic dependency" >&2
    exit 1
fi
mkdir -p "$out/release"
work=$(mktemp -d "$out/release/.candidate.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
cp "$bin" "$work/$asset"
cp LICENSE THIRD_PARTY_LICENSES "$work"
rustdoc="$(rustc --print sysroot)/share/doc/rust"
cp "$rustdoc/COPYRIGHT-library.html" "$work"
cp -R "$rustdoc/licenses" "$work/"
(
    cd "$work"
    tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -czf "$asset-notices.tar.gz" LICENSE THIRD_PARTY_LICENSES COPYRIGHT-library.html licenses
    sha256sum "$asset" "$asset-notices.tar.gz" > "$asset.sha256"
    sha256sum -c "$asset.sha256"
)
mv "$work/$asset" "$work/$asset-notices.tar.gz" "$work/$asset.sha256" "$out/release/"
