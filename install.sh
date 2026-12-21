#!/bin/sh
set -eu

fail() {
    printf 'install.sh: %s\n' "$*" >&2
    exit 1
}

[ -n "${HOME:-}" ] || fail "HOME is not set"

os=$(uname -s 2>/dev/null || true)
arch=$(uname -m 2>/dev/null || true)
if [ "$os" != "Linux" ] || [ "$arch" != "x86_64" ]; then
    fail "unsupported platform: ${os:-unknown} ${arch:-unknown} (AgentUsage requires Linux x86_64, including WSL2)"
fi

for cmd in curl sha256sum mktemp; do
    command -v "$cmd" >/dev/null 2>&1 || fail "required command not found: $cmd"
done

asset=agentusage-linux-x86_64
notices=$asset-notices.tar.gz
checksum=$asset.sha256
base_url=https://github.com/alex-rivas-v/agentusage/releases/latest/download

tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/agentusage-install.XXXXXXXX") ||
    fail "failed to create temporary directory"
trap 'rm -rf "$tmpdir"' 0
trap 'exit 1' HUP INT TERM

printf 'Downloading %s...\n' "$asset"
for file in "$asset" "$notices" "$checksum"; do
    curl -fsSL --proto '=https' --tlsv1.2 -o "$tmpdir/$file" "$base_url/$file" ||
        fail "failed to download $file; existing installation was not changed"
done

printf 'Verifying checksums...\n'
(cd "$tmpdir" && sha256sum -c "$checksum") >/dev/null 2>&1 ||
    fail "checksum verification failed; existing installation was not changed"
printf 'Checksums verified.\n'

bin_dir=$HOME/.local/bin
bin_path=$bin_dir/agentusage
data_dir=$HOME/.local/share/agentusage
new_bin=$bin_dir/.agentusage.new.$$
new_notices=$data_dir/.agentusage-notices.new.$$

mkdir -p "$bin_dir" "$data_dir" || fail "failed to create installation directories"
cp "$tmpdir/$asset" "$new_bin" || fail "failed to copy binary"
chmod 0755 "$new_bin" || fail "failed to set binary permissions"
cp "$tmpdir/$notices" "$new_notices" || fail "failed to copy notices bundle"
chmod 0644 "$new_notices" || fail "failed to set notices permissions"
mv -f "$new_notices" "$data_dir/$notices" || fail "failed to install notices bundle"
mv -f "$new_bin" "$bin_path" || fail "failed to install binary"

version=$("$bin_path" --version 2>/dev/null || true)
printf 'Installed %s at %s\n' "${version:-agentusage}" "$bin_path"
printf 'Notices bundle stored at %s\n' "$data_dir/$notices"

case ":${PATH:-}:" in
    *":$bin_dir:"*) ;;
    *)
        printf '\n%s is not on your PATH. Add it by running:\n' "$bin_dir"
        printf '  export PATH="%s:$PATH"\n' "$bin_dir"
        printf 'Add that line to your shell profile to make it permanent.\n'
        ;;
esac
