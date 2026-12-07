#!/bin/sh
set -eu

REPO="world-in-progress/c-two"
VERSION="${C4_VERSION:-latest}"
TARGET="${C4_TARGET:-}"
BIN_DIR="${C4_INSTALL_DIR:-}"
PRINT_TARGET=0

usage() {
    cat <<'USAGE'
Install the c4 conduit from GitHub Releases.

Usage:
  install-c4.sh [OPTIONS]

Options:
  -b, --bin-dir DIR     Install c4 into DIR.
  --version VERSION     Install c4-vVERSION instead of the newest stable c4 release.
  --target TARGET       Download a specific release target asset.
  --print-target        Print the detected release target and exit.
  -h, --help            Print this help.

Environment:
  C4_VERSION            Default version when --version is not passed.
  C4_TARGET             Default target when --target is not passed.
  C4_INSTALL_DIR        Default install directory when --bin-dir is not passed.
  C4_RELEASE_BASE_URL   Override release asset base URL for mirrors or tests.
  C4_RELEASE_DOWNLOAD_BASE_URL
                       Override the download URL prefix before the release tag.
  C4_RELEASES_API_URL   Override the releases list URL used for latest.
  C4_INSTALLER_OS       Override the detected OS name.
  C4_INSTALLER_ARCH     Override the detected CPU architecture.
  GITHUB_TOKEN          Optional bearer token for the releases list request.
USAGE
}

err() {
    printf 'c4 installer: %s\n' "$*" >&2
    exit 1
}

need_arg() {
    option=$1
    shift
    if [ "$#" -eq 0 ] || [ -z "$1" ]; then
        err "$option requires a value"
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        -b|--bin-dir)
            shift
            need_arg "--bin-dir" "$@"
            BIN_DIR=$1
            ;;
        --version)
            shift
            need_arg "--version" "$@"
            VERSION=$1
            ;;
        --target)
            shift
            need_arg "--target" "$@"
            TARGET=$1
            ;;
        --print-target)
            PRINT_TARGET=1
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            break
            ;;
        *)
            err "unknown option: $1"
            ;;
    esac
    shift
done

detect_target() {
    os=$(printf '%s' "${C4_INSTALLER_OS:-$(uname -s)}" | tr '[:upper:]' '[:lower:]')
    arch=$(printf '%s' "${C4_INSTALLER_ARCH:-$(uname -m)}" | tr '[:upper:]' '[:lower:]')

    case "$arch" in
        x86_64|amd64)
            arch="x86_64"
            ;;
        aarch64|arm64)
            arch="aarch64"
            ;;
        *)
            err "unsupported CPU architecture: $arch"
            ;;
    esac

    case "$os" in
        linux)
            printf '%s-unknown-linux-gnu\n' "$arch"
            ;;
        darwin)
            printf '%s-apple-darwin\n' "$arch"
            ;;
        *)
            err "unsupported operating system: $os"
            ;;
    esac
}

default_bin_dir() {
    if command -v id >/dev/null 2>&1 && [ "$(id -u)" = "0" ]; then
        printf '%s\n' "/usr/local/bin"
        return
    fi
    if [ -z "${HOME:-}" ]; then
        err "HOME is not set; pass --bin-dir"
    fi
    printf '%s\n' "$HOME/.local/bin"
}

download() {
    url=$1
    dest=$2
    shift 2
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$@" -o "$dest" -- "$url"
        return
    fi
    if command -v wget >/dev/null 2>&1; then
        wget -q "$@" -O "$dest" -- "$url"
        return
    fi
    err "curl or wget is required"
}

verify_checksum() {
    asset_path=$1
    read -r expected _ < "$asset_path.sha256" || err "invalid SHA-256 sidecar"
    case "$expected" in
        *[!0-9a-fA-F]*) err "invalid SHA-256 sidecar" ;;
    esac
    [ "${#expected}" -eq 64 ] || err "invalid SHA-256 sidecar"
    expected=$(printf '%s' "$expected" | tr 'A-F' 'a-f')
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum < "$asset_path")
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 < "$asset_path")
    else
        err "sha256sum or shasum is required"
    fi
    [ "${actual%% *}" = "$expected" ] || err "checksum mismatch for $asset"
}

latest_release_tag() {
    api_url=${C4_RELEASES_API_URL:-"https://api.github.com/repos/$REPO/releases?per_page=100"}
    set -- --header "Accept: application/vnd.github+json" --user-agent "c4-installer"
    if [ -n "${GITHUB_TOKEN:-}" ]; then
        set -- "$@" --header "Authorization: Bearer $GITHUB_TOKEN"
    fi
    download "$api_url" "$tmpdir/releases.json" "$@" || err "failed to list c4 releases"

    # The root array is depth 0. Only its direct object members can set
    # release fields. Scan strings before interpreting structural characters.
    LC_ALL=C awk '
        BEGIN { depth = -1; hex = "0123456789abcdef" }

        function field(value, quoted) {
            if (depth != 1 || !release) return
            if (want_key) {
                key = quoted ? value : ""
                want_key = 0
            } else {
                if (key == "tag_name") tag = quoted ? value : ""
                if (key == "draft") draft = !quoted && value == "false"
                if (key == "prerelease") prerelease = !quoted && value == "false"
                key = ""
            }
        }

        function keep_stable(   parts, i, x, y) {
            if (!draft || !prerelease || tag !~ /^c4-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/) return
            split(substr(tag, 5), parts, /\./)
            if (best != "") {
                for (i = 1; i <= 3; i++) {
                    x = parts[i]; y = best_parts[i]
                    if (length(x) < length(y)) return
                    if (length(x) > length(y)) break
                    # Force a string comparison to keep arbitrarily long digits exact.
                    if ("x" x < "x" y) return
                    if ("x" x > "x" y) break
                }
            }
            best = tag
            for (i = 1; i <= 3; i++) best_parts[i] = parts[i]
        }

        {
            for (i = 1; i <= length($0); i++) {
                c = substr($0, i, 1)
                if (in_string) {
                    if (escaped) {
                        if (capture && c == "u") {
                            code = 0
                            for (j = 1; j <= 4; j++) {
                                digit = index(hex, tolower(substr($0, i+j, 1))) - 1
                                if (digit < 0) exit 1
                                code = code * 16 + digit
                            }
                            string = string (code >= 32 && code <= 126 ? sprintf("%c", code) : "?")
                            i += 4
                        } else if (capture) {
                            # No other escaped character can occur in a recognized key or tag.
                            string = string "?"
                        }
                        escaped = 0
                    } else if (c == "\\") {
                        escaped = 1
                    } else if (c == "\"") {
                        if (capture) field(string, 1)
                        in_string = 0
                    } else if (capture) {
                        string = string c
                    }
                } else if (c == "\"") {
                    in_string = 1
                    capture = depth == 1 && release && (want_key || key == "tag_name")
                    string = ""
                    if (!capture && depth == 1 && release) field("", 1)
                } else if (c == "[" || c == "{") {
                    if (depth == -1 && (root_seen || c != "[")) exit 1
                    if (depth == -1) root_seen = 1
                    if (depth == 1) field("", 0)
                    depth++
                    if (depth == 1 && c == "{") {
                        release = want_key = 1
                        tag = key = ""
                        draft = prerelease = 0
                    }
                } else if (c == "]" || c == "}") {
                    if (depth == 1 && release) {
                        keep_stable()
                        release = 0
                    }
                    depth--
                } else if (depth == 1 && release && c == ",") {
                    want_key = 1
                } else if (depth == 1 && release && c ~ /[a-z0-9-]/) {
                    match(substr($0, i), /^[^],} \t\r]+/)
                    field(substr($0, i, RLENGTH), 0)
                    i += RLENGTH - 1
                }
            }
        }
        END {
            if (!root_seen || depth != -1 || in_string || best == "") exit 1
            print best
        }
    ' "$tmpdir/releases.json"
}

release_base_url() {
    base=${C4_RELEASE_BASE_URL:-${C4_RELEASE_DOWNLOAD_BASE_URL:-"https://github.com/$REPO/releases/download"}}
    while [ "${base%/}" != "$base" ]; do base=${base%/}; done
    if [ -n "${C4_RELEASE_BASE_URL:-}" ]; then
        printf '%s\n' "$base"
        return
    fi
    case "$VERSION" in
        latest)
            tag=$(latest_release_tag) ||
                err "no stable c4 release found; pass --version <version>"
            ;;
        c4-v*)
            tag=$VERSION
            ;;
        *)
            tag="c4-v$VERSION"
            ;;
    esac
    printf '%s/%s\n' "$base" "$tag"
}

if [ -z "$TARGET" ]; then
    TARGET=$(detect_target)
fi

if [ "$PRINT_TARGET" = "1" ]; then
    printf '%s\n' "$TARGET"
    exit 0
fi

if [ -z "$BIN_DIR" ]; then
    BIN_DIR=$(default_bin_dir)
fi

asset="c4-$TARGET"
case "$TARGET" in
    *[!a-zA-Z0-9_-]*) err "invalid release target: $TARGET" ;;
esac
tmpdir=$(mktemp -d 2>/dev/null || mktemp -d -t c4-install)
staged=
trap 'rm -rf "$tmpdir"; if [ -n "$staged" ]; then rm -f "$staged"; fi' 0
trap 'exit 1' INT HUP TERM
base_url=$(release_base_url)

download "$base_url/$asset" "$tmpdir/$asset" ||
    err "failed to download $asset"
download "$base_url/$asset.sha256" "$tmpdir/$asset.sha256" ||
    err "failed to download checksum sidecar $asset.sha256"

verify_checksum "$tmpdir/$asset"

chmod 755 "$tmpdir/$asset"
if ! installed_version=$("$tmpdir/$asset" --version 2>/dev/null); then
    err "downloaded c4 binary failed to run on this host; check --target"
fi
case "$installed_version" in
    "c4 "*) ;;
    *) err "downloaded binary did not report a c4 version" ;;
esac

mkdir -p "$BIN_DIR"
install_path="$BIN_DIR/c4"
[ ! -d "$install_path" ] || err "install destination is a directory: $install_path"
staged=$(mktemp "$BIN_DIR/.c4.XXXXXXXX")
cp "$tmpdir/$asset" "$staged"
chmod 755 "$staged"
mv -f "$staged" "$install_path"
staged=

printf 'Installed c4 to %s\n' "$install_path"
printf '%s\n' "$installed_version"
