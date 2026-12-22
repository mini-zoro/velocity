#!/bin/bash
# Build and stage unsigned Linux release tarballs (x86_64 and aarch64).
set -euo pipefail

usage() {
    cat <<'EOF'
usage: scripts/package-linux.sh [OPTIONS] [OUTPUT_DIRECTORY]

Options:
  --arch <x86_64|aarch64>   Target CPU architecture (default: uname -m)
  --target <RUST_TRIPLE>    Explicit Rust target triple override
  --skip-build              Package already-built release binaries
  --output <DIR>            Output directory (default: target/package-linux)
  -h, --help                Show this help message
EOF
}

VELOCITY_REPO=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
VELOCITY_ARCH=""
VELOCITY_RUST_TARGET=""
VELOCITY_SKIP_BUILD=0
VELOCITY_OUTPUT=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch)
            if [ "$#" -lt 2 ]; then
                printf '%s\n' 'error: --arch requires a value' >&2
                exit 2
            fi
            VELOCITY_ARCH=$2
            shift 2
            ;;
        --target)
            if [ "$#" -lt 2 ]; then
                printf '%s\n' 'error: --target requires a value' >&2
                exit 2
            fi
            VELOCITY_RUST_TARGET=$2
            shift 2
            ;;
        --skip-build)
            VELOCITY_SKIP_BUILD=1
            shift
            ;;
        --output)
            if [ "$#" -lt 2 ]; then
                printf '%s\n' 'error: --output requires a value' >&2
                exit 2
            fi
            VELOCITY_OUTPUT=$2
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            printf 'error: unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
        *)
            if [ -n "$VELOCITY_OUTPUT" ]; then
                printf '%s\n' 'error: multiple output directories specified' >&2
                usage >&2
                exit 2
            fi
            VELOCITY_OUTPUT=$1
            shift
            ;;
    esac
done

if [ "$(uname -s)" != Linux ]; then
    printf '%s\n' 'error: package-linux.sh requires Linux' >&2
    exit 1
fi

normalize_arch() {
    case "$1" in
        x86_64|amd64) printf '%s' 'x86_64' ;;
        aarch64|arm64) printf '%s' 'aarch64' ;;
        *)
            printf 'error: unsupported Linux architecture: %s (expected x86_64 or aarch64)\n' "$1" >&2
            exit 2
            ;;
    esac
}

VELOCITY_HOST_ARCH=$(normalize_arch "$(uname -m)")
if [ -z "$VELOCITY_ARCH" ]; then
    VELOCITY_ARCH=$VELOCITY_HOST_ARCH
else
    VELOCITY_ARCH=$(normalize_arch "$VELOCITY_ARCH")
fi

if [ -z "$VELOCITY_RUST_TARGET" ]; then
    VELOCITY_RUST_TARGET="${VELOCITY_ARCH}-unknown-linux-gnu"
fi

case "$VELOCITY_ARCH" in
    x86_64) VELOCITY_ELF_MACHINE=62 ;;
    aarch64) VELOCITY_ELF_MACHINE=183 ;;
esac

VELOCITY_OUTPUT=${VELOCITY_OUTPUT:-"$VELOCITY_REPO/target/package-linux"}
mkdir -p "$VELOCITY_OUTPUT"
VELOCITY_OUTPUT=$(CDPATH='' cd -- "$VELOCITY_OUTPUT" && pwd -P)
VELOCITY_STAGE=$(mktemp -d "$VELOCITY_OUTPUT/.package.XXXXXX")

cleanup() {
    rm -rf "$VELOCITY_STAGE"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' HUP TERM

cd "$VELOCITY_REPO"

copy_resource_tree() {
    local src=$1
    local dst=$2
    local mode=${3:-normal}
    mkdir -p "$dst"
    local entry name
    while IFS= read -r -d '' entry; do
        name=$(basename -- "$entry")
        case "$name" in
            .*|tests) continue ;;
        esac
        if [ "$mode" = corpus ]; then
            case "$name" in
                Default|*.sublime-keymap|*.sublime-menu|*.sublime-theme|*.sublime-color-scheme)
                    continue
                    ;;
            esac
        fi
        if [ -L "$entry" ]; then
            printf 'error: unexpected symlink in resources: %s\n' "$entry" >&2
            exit 1
        fi
        if [ -d "$entry" ]; then
            copy_resource_tree "$entry" "$dst/$name" "$mode"
        else
            cp -p -- "$entry" "$dst/$name"
            chmod 0644 "$dst/$name"
        fi
    done < <(find "$src" -mindepth 1 -maxdepth 1 -print0)
}

assert_elf_executable() {
    local bin=$1
    local expected_machine=$2
    if [ ! -f "$bin" ] || [ ! -x "$bin" ]; then
        printf 'error: missing or non-executable binary: %s\n' "$bin" >&2
        exit 1
    fi
    local magic class data machine
    magic=$(od -An -tx1 -N4 "$bin" | tr -d ' \n')
    class=$(od -An -tx1 -j4 -N1 "$bin" | tr -d ' \n')
    data=$(od -An -tx1 -j5 -N1 "$bin" | tr -d ' \n')
    machine=$(od -An -tu2 -j18 -N2 "$bin" | tr -d ' \n')
    if [ "$magic" != 7f454c46 ] || [ "$class" != 02 ] || [ "$data" != 01 ]; then
        printf 'error: expected 64-bit little-endian ELF image: %s\n' "$bin" >&2
        exit 1
    fi
    if [ "$machine" != "$expected_machine" ]; then
        printf 'error: wrong ELF machine (%s != %s) in %s\n' "$machine" "$expected_machine" "$bin" >&2
        exit 1
    fi
}

cargo metadata --locked --no-deps --format-version 1 > "$VELOCITY_STAGE/cargo-metadata.json"
VELOCITY_VERSION=$(cargo pkgid --locked -p velocity | sed 's/.*[@#]//')
if ! printf '%s\n' "$VELOCITY_VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$'; then
    printf 'error: invalid Cargo package version: %s\n' "$VELOCITY_VERSION" >&2
    exit 1
fi
if [ "${GITHUB_REF_TYPE:-}" = tag ] && [ "${GITHUB_REF_NAME:-}" != "v$VELOCITY_VERSION" ]; then
    printf 'error: tag %s does not match Cargo package version %s\n' "${GITHUB_REF_NAME:-}" "$VELOCITY_VERSION" >&2
    exit 1
fi

if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    VELOCITY_TARGET_DIR=$CARGO_TARGET_DIR
else
    VELOCITY_TARGET_DIR=$(sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' "$VELOCITY_STAGE/cargo-metadata.json" | head -n 1)
    VELOCITY_TARGET_DIR=${VELOCITY_TARGET_DIR:-"$VELOCITY_REPO/target"}
fi

VELOCITY_HOST_TRIPLE=$(rustc -vV | sed -n 's/^host: //p')
if [ "$VELOCITY_SKIP_BUILD" -eq 0 ]; then
    if [ "$VELOCITY_RUST_TARGET" = "$VELOCITY_HOST_TRIPLE" ]; then
        cargo build --locked --release -p velocity --bins
    else
        cargo build --locked --release --target "$VELOCITY_RUST_TARGET" -p velocity --bins
    fi
fi

if [ -f "$VELOCITY_TARGET_DIR/$VELOCITY_RUST_TARGET/release/velocity" ]; then
    VELOCITY_RELEASE_DIR="$VELOCITY_TARGET_DIR/$VELOCITY_RUST_TARGET/release"
elif [ "$VELOCITY_RUST_TARGET" = "$VELOCITY_HOST_TRIPLE" ] && [ -f "$VELOCITY_TARGET_DIR/release/velocity" ]; then
    VELOCITY_RELEASE_DIR="$VELOCITY_TARGET_DIR/release"
else
    printf 'error: release binaries not found under %s for target %s\n' "$VELOCITY_TARGET_DIR" "$VELOCITY_RUST_TARGET" >&2
    exit 1
fi

VELOCITY_PACKAGING="$VELOCITY_REPO/crates/velocity/packaging/linux"
VELOCITY_PAYLOAD="$VELOCITY_STAGE/Velocity"
mkdir -p "$VELOCITY_PAYLOAD"

cp -- "$VELOCITY_RELEASE_DIR/velocity" "$VELOCITY_PAYLOAD/velocity"
cp -- "$VELOCITY_RELEASE_DIR/vel" "$VELOCITY_PAYLOAD/vel"
chmod 0755 "$VELOCITY_PAYLOAD/velocity" "$VELOCITY_PAYLOAD/vel"

assert_elf_executable "$VELOCITY_PAYLOAD/velocity" "$VELOCITY_ELF_MACHINE"
assert_elf_executable "$VELOCITY_PAYLOAD/vel" "$VELOCITY_ELF_MACHINE"

if [ "$VELOCITY_ARCH" = "$VELOCITY_HOST_ARCH" ]; then
    for bin_name in velocity vel; do
        reported_version=$("$VELOCITY_PAYLOAD/$bin_name" --version)
        if [ "$reported_version" != "Velocity $VELOCITY_VERSION" ]; then
            printf 'error: %s --version reported "%s", expected "Velocity %s"\n' \
                "$bin_name" "$reported_version" "$VELOCITY_VERSION" >&2
            exit 1
        fi
    done
fi

cp -- "$VELOCITY_PACKAGING/README-Linux.txt" "$VELOCITY_PAYLOAD/README-Linux.txt"
cp -- "$VELOCITY_PACKAGING/velocity.desktop" "$VELOCITY_PAYLOAD/velocity.desktop"
cp -- "$VELOCITY_PACKAGING/icons/256x256/velocity.png" "$VELOCITY_PAYLOAD/velocity.png"
chmod 0644 \
    "$VELOCITY_PAYLOAD/README-Linux.txt" \
    "$VELOCITY_PAYLOAD/velocity.desktop" \
    "$VELOCITY_PAYLOAD/velocity.png"

for size in 256 128 48 32; do
    icon_src="$VELOCITY_PACKAGING/icons/${size}x${size}/velocity.png"
    icon_dst="$VELOCITY_PAYLOAD/icons/${size}x${size}/velocity.png"
    if [ ! -s "$icon_src" ]; then
        printf 'error: missing Linux icon asset: %s\n' "$icon_src" >&2
        exit 1
    fi
    mkdir -p "$(dirname -- "$icon_dst")"
    cp -- "$icon_src" "$icon_dst"
    chmod 0644 "$icon_dst"
done

VELOCITY_RESOURCES="$VELOCITY_PAYLOAD/Resources"
copy_resource_tree "crates/velocity/resources" "$VELOCITY_RESOURCES" normal
copy_resource_tree "third_party/sublime-packages" "$VELOCITY_RESOURCES/Syntaxes" corpus
if [ -d "third_party/velocity-packages" ]; then
    copy_resource_tree "third_party/velocity-packages" "$VELOCITY_RESOURCES/Syntaxes" corpus
fi
copy_resource_tree "crates/vel-spell/dictionaries/en_US" "$VELOCITY_RESOURCES/Dictionaries/en_US" normal
copy_resource_tree "crates/vel-spell/LICENSES" "$VELOCITY_RESOURCES/LICENSES/vel-spell" normal
mkdir -p "$VELOCITY_RESOURCES/LICENSES"
cp -- "LICENSE" "$VELOCITY_RESOURCES/LICENSES/Velocity-LICENSE"
cp -- "crates/velocity/fixtures/ime-and-unicode.rs" "$VELOCITY_RESOURCES/ime-and-unicode.rs"
chmod 0644 \
    "$VELOCITY_RESOURCES/LICENSES/Velocity-LICENSE" \
    "$VELOCITY_RESOURCES/ime-and-unicode.rs"

if [ -n "${VELOCITY_REVISION:-}" ]; then
    :
elif VELOCITY_REVISION=$(git rev-parse HEAD 2>/dev/null); then
    :
elif [ -n "${GITHUB_SHA:-}" ]; then
    VELOCITY_REVISION=$GITHUB_SHA
else
    printf '%s\n' 'warning: git revision unavailable; recording revision as "unknown"' >&2
    VELOCITY_REVISION=unknown
fi
cat > "$VELOCITY_RESOURCES/build-info.json" <<EOF
{
  "version": "$VELOCITY_VERSION",
  "target": "$VELOCITY_RUST_TARGET",
  "revision": "$VELOCITY_REVISION",
  "signed": false
}
EOF
chmod 0644 "$VELOCITY_RESOURCES/build-info.json"

VELOCITY_ARCHIVE_NAME="Velocity-${VELOCITY_VERSION}-linux-${VELOCITY_ARCH}.tar.gz"
VELOCITY_ARCHIVE="$VELOCITY_STAGE/$VELOCITY_ARCHIVE_NAME"
if tar --version 2>/dev/null | grep -q 'GNU tar'; then
    tar -C "$VELOCITY_STAGE" --owner=0 --group=0 --numeric-owner -cf - Velocity | gzip -n -9 > "$VELOCITY_ARCHIVE"
else
    tar -C "$VELOCITY_STAGE" -cf - Velocity | gzip -n -9 > "$VELOCITY_ARCHIVE"
fi

tar -tzf "$VELOCITY_ARCHIVE" > "$VELOCITY_STAGE/tar-entries.txt"
for required in \
    "velocity" \
    "vel" \
    "README-Linux.txt" \
    "velocity.desktop" \
    "velocity.png" \
    "icons/256x256/velocity.png" \
    "icons/128x128/velocity.png" \
    "icons/48x48/velocity.png" \
    "icons/32x32/velocity.png" \
    "Resources/build-info.json" \
    "Resources/Packages/Default/Default (Linux).sublime-keymap" \
    "Resources/Packages/Default/Preferences (Linux).sublime-settings" \
    "Resources/Packages/Default/Localization/zh-Hans.sublime-localization" \
    "Resources/Packages/Theme - Velocity/Velocity.sublime-theme" \
    "Resources/Packages/Color Scheme - Velocity/Velocity Dark.sublime-color-scheme" \
    "Resources/Syntaxes/LICENSE" \
    "Resources/Syntaxes/Rust/Rust.sublime-syntax" \
    "Resources/Dictionaries/en_US/LICENSE" \
    "Resources/LICENSES/vel-spell/NOTICE.md" \
    "Resources/LICENSES/Velocity-LICENSE"; do
    if ! grep -Fqx "Velocity/$required" "$VELOCITY_STAGE/tar-entries.txt"; then
        printf 'error: archive is missing Velocity/%s\n' "$required" >&2
        exit 1
    fi
done

(
    cd "$VELOCITY_STAGE"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -- "$VELOCITY_ARCHIVE_NAME" > SHA256SUMS
    else
        shasum -a 256 -- "$VELOCITY_ARCHIVE_NAME" > SHA256SUMS
    fi
)

mv -f -- "$VELOCITY_ARCHIVE" "$VELOCITY_OUTPUT/$VELOCITY_ARCHIVE_NAME"
mv -f -- "$VELOCITY_STAGE/SHA256SUMS" "$VELOCITY_OUTPUT/SHA256SUMS"
printf 'Packaged %s\n' "$VELOCITY_OUTPUT/$VELOCITY_ARCHIVE_NAME"
cat "$VELOCITY_OUTPUT/SHA256SUMS"
