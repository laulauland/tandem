#!/bin/sh
# Install Tandem (`tandem` and `td`) on Linux or macOS.
#
# Quick start (no sudo; installs to ~/.local/bin for non-root users, or
# /usr/local/bin when run as root):
#
#   curl -fsSL https://tandem.land/install.sh | sh
#
# Install system-wide to /usr/local/bin (for systemd hosts such as exe.dev):
#
#   curl -fsSL https://tandem.land/install.sh | sh -s -- --system
#
# Build latest main from source (runs cargo unprivileged, never as root):
#
#   curl -fsSL https://tandem.land/install.sh | sh -s -- --from-source
#
# Options:
#   --user           Install to ~/.local/bin without sudo (default for non-root)
#   --system         Install to /usr/local/bin (prompts for sudo only when copying)
#   --prefix DIR     Install binaries into DIR
#   --version TAG    Install a specific release tag (for example v0.4.0)
#   --from-source    Clone and build latest main with cargo instead of a release
#   -h, --help       Show this help

set -eu

REPO="laulauland/tandem"
GITHUB_API="https://api.github.com/repos/${REPO}/releases"
GITHUB_DL="https://github.com/${REPO}/releases/download"
GITHUB_GIT="https://github.com/${REPO}.git"

MODE=""
PREFIX=""
VERSION=""
FROM_SOURCE=0

say() {
    printf '%s\n' "$*"
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: install.sh [--user | --system | --prefix DIR] [--version TAG | --from-source]

Install Tandem (`tandem` and `td`) on Linux or macOS.

Options:
  --user           Install into ~/.local/bin without sudo (default for non-root)
  --system         Install into /usr/local/bin (elevates only for the final copy)
  --prefix DIR     Install binaries into DIR
  --version TAG    Install a specific GitHub release tag (e.g. v0.4.0)
  --from-source    Build from latest source using git and cargo (unprivileged)
  -h, --help       Show this help text
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --user|--system)
            [ -z "$MODE" ] || [ "$MODE" = "${1#--}" ] || die "--user and --system are mutually exclusive"
            MODE="${1#--}"
            shift
            ;;
        --prefix|--prefix=*)
            if [ "$1" = --prefix ]; then
                shift
                PREFIX="${1:-}"
            else
                PREFIX="${1#*=}"
            fi
            case "$PREFIX" in
                ""|-*) die "--prefix requires a directory" ;;
            esac
            shift
            ;;
        --version|--version=*)
            if [ "$1" = --version ]; then
                shift
                VERSION="${1:-}"
            else
                VERSION="${1#*=}"
            fi
            case "$VERSION" in
                ""|-*|*[!a-zA-Z0-9._+-]*) die "--version requires a release tag (e.g. v0.4.0)" ;;
                [0-9]*) VERSION="v${VERSION}" ;;
            esac
            shift
            ;;
        --from-source)
            FROM_SOURCE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (run with --help for usage)"
            ;;
    esac
done

if [ -n "$PREFIX" ] && [ -n "$MODE" ]; then
    die "--prefix cannot be combined with --user or --system"
fi
if [ "$FROM_SOURCE" -eq 1 ] && [ -n "$VERSION" ]; then
    die "--from-source builds latest main and cannot be combined with --version"
fi

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

# Resolve installation directory cleanly without escalating unnecessarily.
IS_ROOT=0
if [ "$(id -u)" -eq 0 ]; then
    IS_ROOT=1
fi

if [ -z "$PREFIX" ]; then
    case "$MODE" in
        system)
            PREFIX="/usr/local/bin"
            ;;
        user)
            [ -n "${HOME:-}" ] || die "HOME is not set; pass --prefix DIR"
            PREFIX="${HOME}/.local/bin"
            ;;
        "")
            if [ "$IS_ROOT" -eq 1 ]; then
                PREFIX="/usr/local/bin"
            else
                [ -n "${HOME:-}" ] || die "HOME is not set; pass --prefix DIR"
                PREFIX="${HOME}/.local/bin"
            fi
            ;;
    esac
fi

if [ "$FROM_SOURCE" -eq 1 ] && [ "$IS_ROOT" -eq 1 ]; then
    die "cannot run --from-source as root; run as an ordinary user with --system"
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tandem-install.XXXXXX")"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup 0
trap 'exit 1' HUP INT TERM

elevate_prefix() {
    # Decide whether installing into $PREFIX requires privilege elevation.
    target="$PREFIX"
    while [ ! -e "$target" ] && [ "$target" != "/" ] && [ "$target" != "." ]; do
        parent="$(dirname "$target")"
        [ "$parent" = "$target" ] && break
        target="$parent"
    done

    if [ "$IS_ROOT" -eq 1 ] || [ -w "$target" ]; then
        return 1
    fi
    return 0
}

install_binaries() {
    src_tandem="$1"
    src_td="${2:-}"

    set --
    if elevate_prefix; then
        [ "$MODE" != user ] || die "${PREFIX} is not writable; pass --prefix DIR"
        if command -v sudo >/dev/null 2>&1; then
            set -- sudo
        elif command -v doas >/dev/null 2>&1; then
            set -- doas
        else
            die "${PREFIX} is not writable and neither sudo nor doas is available; re-run with --user or --prefix DIR"
        fi
        say "Installing into ${PREFIX} ($1 required only for copying binaries)..."
    fi

    [ -d "$PREFIX" ] || "$@" install -d -m 0755 "$PREFIX"
    for dest in "${PREFIX}/tandem" "${PREFIX}/td"; do
        [ ! -d "$dest" ] || die "cannot replace directory $dest with an executable"
    done
    # Avoid following an old link when switching between a bottle and a build.
    if [ -L "${PREFIX}/tandem" ]; then
        "$@" rm -f "${PREFIX}/tandem"
    fi
    "$@" install -m 0755 "$src_tandem" "${PREFIX}/tandem"
    if [ -n "$src_td" ] && [ -f "$src_td" ] && [ ! -L "$src_td" ]; then
        if [ -L "${PREFIX}/td" ]; then
            "$@" rm -f "${PREFIX}/td"
        fi
        "$@" install -m 0755 "$src_td" "${PREFIX}/td"
    else
        "$@" ln -sf tandem "${PREFIX}/td"
    fi
}

detect_bottle_tag() {
    os="$(uname -s)"
    arch="$(uname -m)"
    case "${os}:${arch}" in
        Linux:x86_64|Linux:amd64)
            printf '%s\n' "x86_64_linux"
            ;;
        Linux:aarch64|Linux:arm64)
            printf '%s\n' "arm64_linux"
            ;;
        Darwin:arm64|Darwin:aarch64)
            printf '%s\n' "arm64_sequoia"
            ;;
        *)
            printf '%s\n' ""
            ;;
    esac
}

resolve_latest_tag() {
    need_cmd curl
    tag="$(curl -fsSL -H 'Accept: application/vnd.github+json' "${GITHUB_API}/latest" \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
        | head -n 1)"
    [ -n "$tag" ] || die "could not determine latest Tandem release tag"
    printf '%s\n' "$tag"
}

install_from_release() {
    need_cmd curl
    need_cmd tar

    bottle_tag="$(detect_bottle_tag)"
    if [ -z "$bottle_tag" ]; then
        die "no prebuilt binary for $(uname -s)/$(uname -m); re-run with --from-source"
    fi

    tag="$VERSION"
    if [ -z "$tag" ]; then
        tag="$(resolve_latest_tag)"
    fi
    ver="${tag#v}"
    asset="tandem-${ver}.${bottle_tag}.bottle.tar.gz"
    url="${GITHUB_DL}/${tag}/${asset}"

    say "Downloading Tandem ${tag} (${bottle_tag})..."
    archive="${TMP_DIR}/${asset}"
    if ! curl -fsSL "$url" -o "$archive"; then
        die "release asset not found at ${url}; try --from-source to build with cargo"
    fi

    tar -xzf "$archive" -C "$TMP_DIR"
    bin_path="${TMP_DIR}/tandem/${ver}/bin/tandem"
    [ -f "$bin_path" ] || die "unexpected archive layout; missing tandem/${ver}/bin/tandem"

    if [ ! -x "$bin_path" ] || ! "$bin_path" --version >/dev/null 2>&1; then
        die "downloaded binary cannot run on this host ($(uname -s)/$(uname -m)); build from source instead: curl -fsSL https://tandem.land/install.sh | sh -s -- --from-source"
    fi

    install_binaries "$bin_path" "${TMP_DIR}/tandem/${ver}/bin/td"
    INSTALLED_DESC="Tandem ${tag}"
}

install_from_source() {
    need_cmd git
    need_cmd cargo

    say "Cloning ${GITHUB_GIT} and building release binaries (unprivileged)..."
    src_dir="${TMP_DIR}/src"
    git clone --depth 1 "$GITHUB_GIT" "$src_dir"
    (
        cd "$src_dir"
        cargo build --locked --release -p jj-tandem --bins --target-dir target
    )

    install_binaries "${src_dir}/target/release/tandem" "${src_dir}/target/release/td"
    INSTALLED_DESC="Tandem (built from source)"
}

INSTALLED_DESC="Tandem"
if [ "$FROM_SOURCE" -eq 1 ]; then
    install_from_source
else
    install_from_release
fi

say ""
say "Installed ${INSTALLED_DESC}:"
say "  ${PREFIX}/tandem"
say "  ${PREFIX}/td"

case ":${PATH}:" in
    *":${PREFIX}:"*) ;;
    *)
        say ""
        say "${PREFIX} is not on your PATH. Add it to your shell profile:"
        say "  export PATH=\"${PREFIX}:\$PATH\""
        ;;
esac

say ""
say "Next steps:"
say "  td --help                                  # client commands"
say "  tandem serve --help                        # self-hosted forge options"
say "  https://tandem.land/docs/self-hosting      # S3/R2, Tailscale, systemd & exe.dev"
