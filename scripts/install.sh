#!/bin/sh
set -eu

REPO="vaportown/vapor"
INSTALL_DIR="${VAPOR_INSTALL_DIR:-$HOME/.local/bin}"

log() {
    printf '%s\n' "$*"
}

err() {
    printf 'vapor install error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command not found: $1"
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "${os}/${arch}" in
        Darwin/arm64)
            printf '%s\n' "aarch64-apple-darwin"
            ;;
        Linux/x86_64)
            printf '%s\n' "x86_64-unknown-linux-gnu"
            ;;
        Linux/aarch64 | Linux/arm64)
            printf '%s\n' "aarch64-unknown-linux-musl"
            ;;
        *)
            err "unsupported platform: ${os}/${arch} (supported: Darwin/arm64, Linux/x86_64, Linux/aarch64)"
            ;;
    esac
}

resolve_version() {
    if [ -n "${VAPOR_VERSION:-}" ]; then
        printf '%s\n' "$VAPOR_VERSION"
        return
    fi

    latest_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")" || \
        err "failed to query latest release from GitHub"

    tag="${latest_url##*/}"
    case "$tag" in
        v*)
            printf '%s\n' "$tag"
            ;;
        *)
            err "could not determine latest release tag (got '${tag}'). Install from source with: cargo install --git https://github.com/${REPO}.git vapor vapord"
            ;;
    esac
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        err "neither sha256sum nor shasum found to verify checksum"
    fi
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd awk
    need_cmd mktemp

    target="$(detect_target)"
    version="$(resolve_version)"
    archive="vapor-${version}-${target}.tar.gz"
    base_url="https://github.com/${REPO}/releases/download/${version}"

    tmpdir="$(mktemp -d)"
    vapor_stage=""
    vapord_stage=""
    host_stage=""
    trail_stage=""
    cleanup() {
        if [ -n "$trail_stage" ]; then rm -f "$trail_stage"; fi
        if [ -n "$host_stage" ]; then rm -f "$host_stage"; fi
        # These are exact mktemp-owned paths; never sweep sibling stage names.
        if [ -n "$vapor_stage" ]; then rm -f "$vapor_stage"; fi
        if [ -n "$vapord_stage" ]; then rm -f "$vapord_stage"; fi
        rm -rf "$tmpdir"
    }
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM

    log "Installing vapor ${version} (${target})..."
    curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}" || \
        err "failed to download ${base_url}/${archive}"
    curl -fsSL "${base_url}/SHA256SUMS" -o "${tmpdir}/SHA256SUMS" || \
        err "failed to download ${base_url}/SHA256SUMS"

    expected="$(awk -v name="$archive" '$2 == name { print $1; exit }' "${tmpdir}/SHA256SUMS")"
    if [ -z "$expected" ]; then
        err "checksum for ${archive} not found in SHA256SUMS"
    fi

    actual="$(sha256_file "${tmpdir}/${archive}")"
    if [ "$expected" != "$actual" ]; then
        err "checksum mismatch for ${archive}: expected ${expected}, got ${actual}"
    fi
    log "Verified SHA-256 checksum."

    tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
    extract_dir="${tmpdir}/vapor-${version}-${target}"
    if [ ! -f "${extract_dir}/vapor" ] || [ ! -f "${extract_dir}/vapord" ]; then
        err "release archive missing vapor or vapord binaries"
    fi

    # Older Vapor releases predate the Trail bundle. A current archive must be complete.
    trail_name=""
    for candidate in "${extract_dir}"/vapor-trail-*.pyz; do
        [ -f "$candidate" ] || continue
        [ -z "$trail_name" ] || err "release archive has multiple Vapor Trail companions"
        trail_name="${candidate##*/}"
    done
    if [ -z "$trail_name" ]; then
        case "$version" in
            v0.[0-5].*|v0.6.0|v0.6.1) ;;
            *) err "release archive missing the versioned Vapor Trail companion" ;;
        esac
    fi
    mkdir -p "$INSTALL_DIR"
    for binary in vapor vapord vapor-plugin-host; do
        if [ -d "${INSTALL_DIR}/${binary}" ]; then
            err "install destination is a directory: ${INSTALL_DIR}/${binary}"
        fi
    done

    if [ -n "$trail_name" ] && [ -d "${INSTALL_DIR}/${trail_name}" ]; then
        err "install destination is a directory: ${INSTALL_DIR}/${trail_name}"
    fi

    # Stage both verified binaries on the destination filesystem before publishing
    # either path. Rename keeps a running executable's original inode intact.
    vapor_stage="$(mktemp "${INSTALL_DIR}/.vapor-install.XXXXXX")"
    vapord_stage="$(mktemp "${INSTALL_DIR}/.vapord-install.XXXXXX")"
    cp "${extract_dir}/vapor" "$vapor_stage"
    cp "${extract_dir}/vapord" "$vapord_stage"
    chmod 755 "$vapor_stage" "$vapord_stage"
    if [ -n "$trail_name" ]; then
        trail_stage="$(mktemp "${INSTALL_DIR}/.vapor-trail-install.XXXXXX")"
        cp "${extract_dir}/${trail_name}" "$trail_stage"
        chmod 644 "$trail_stage"
    fi
    if [ -f "${extract_dir}/vapor-plugin-host" ]; then
        host_stage="$(mktemp "${INSTALL_DIR}/.vapor-plugin-host-install.XXXXXX")"
        cp "${extract_dir}/vapor-plugin-host" "$host_stage"
        chmod 755 "$host_stage"
    fi
    if [ -n "$trail_stage" ]; then
        mv -f "$trail_stage" "${INSTALL_DIR}/${trail_name}"
        trail_stage=""
    fi
    if [ -n "$host_stage" ]; then
        mv -f "$host_stage" "${INSTALL_DIR}/vapor-plugin-host"
        host_stage=""
    fi
    mv -f "$vapor_stage" "${INSTALL_DIR}/vapor"
    vapor_stage=""
    mv -f "$vapord_stage" "${INSTALL_DIR}/vapord"
    vapord_stage=""

    log ""
    log "Installed vapor and vapord to ${INSTALL_DIR}"

    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*)
            ;;
        *)
            log ""
            log "Add ${INSTALL_DIR} to your PATH:"
            log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac

    log ""
    log "Next steps:"
    log "  1. Import existing accounts:   vapor pool import"
    log "  2. Open the live pool TUI:     vapor"
    log "  3. Launch an agent session:    vapor claude  (or: vapor codex, vapor agy)"
}

main "$@"
