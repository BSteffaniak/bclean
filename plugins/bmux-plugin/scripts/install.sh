#!/usr/bin/env bash
# Package the bclean bmux plugin and install it into the bmux plugins directory.
#
# Usage: plugins/bmux-plugin/scripts/install.sh [--release] [--force] [--print-path] [--bmux-dir DIR]
#
# Builds the plugin's dynamic library with bmux's plugin packager (`scripts/package-plugin.py` in
# a bmux checkout: --bmux-dir, else $BMUX_SRC, else ../bmux next to this repository) and writes
# <bmux data dir>/plugins/bclean/plugin.toml: the manifest embedded in the library plus an
# absolute `entry`. It does not edit your bmux config: enable the plugin yourself (see README.md).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
release=()
force=0
print_path=0
bmux_dir="${BMUX_SRC:-$root/../bmux}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release) release=(--release) ;;
        --force) force=1 ;;
        --print-path) print_path=1 ;;
        --bmux-dir)
            bmux_dir="$2"
            shift
            ;;
        -h | --help)
            sed -n '2,9p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 1
            ;;
    esac
    shift
done

# Mirrors bmux's data directory resolution (`BMUX_DATA_DIR`, else the platform data dir + bmux).
data_dir() {
    if [[ -n "${BMUX_DATA_DIR:-}" ]]; then
        printf '%s\n' "$BMUX_DATA_DIR"
        return
    fi
    case "$(uname -s)" in
        Darwin) printf '%s\n' "$HOME/Library/Application Support/bmux" ;;
        MINGW* | MSYS* | CYGWIN*) printf '%s\n' "$(cygpath -u "$APPDATA")/bmux" ;;
        *) printf '%s\n' "${XDG_DATA_HOME:-$HOME/.local/share}/bmux" ;;
    esac
}

install_dir="$(data_dir)/plugins/bclean"
if [[ "$print_path" == 1 ]]; then
    printf '%s\n' "$install_dir"
    exit 0
fi

packager="$bmux_dir/scripts/package-plugin.py"
[[ -f "$packager" ]] || {
    echo "bmux's plugin packager not found at $packager (pass --bmux-dir or set BMUX_SRC)" >&2
    exit 1
}
manifest="$install_dir/plugin.toml"
if [[ -e "$manifest" && "$force" != 1 ]]; then
    echo "manifest already exists at $manifest (use --force to replace it)" >&2
    exit 1
fi

# The packager prints the built library's path last.
library="$(python3 "$packager" --implementation-manifest "$root/plugins/bmux-plugin/Cargo.toml" \
    --component backend --build "${release[@]}" | tail -n 1)"
[[ -f "$library" ]] || {
    echo "built library not found at $library" >&2
    exit 1
}

mkdir -p "$install_dir"
# Keep the library next to the manifest so a later build does not change the installed plugin.
installed="$install_dir/$(basename "$library")"
cp "$library" "$installed"
{
    printf 'entry = "%s"\n' "$installed"
    python3 "$packager" --declaration-of "$installed" | grep -v '^entry '
} >"$manifest"
echo "installed $manifest"
echo "enable it with:  [plugins] enabled = [\"bclean\"]  in your bmux config"
