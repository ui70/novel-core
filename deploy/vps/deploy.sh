#!/usr/bin/env bash
set -euo pipefail

SERVICE_NAME="novel-core-server"
SERVICE_USER="novel-core"
INSTALL_ROOT="/opt/novel-core"
RELEASES_DIR="${INSTALL_ROOT}/releases"
CURRENT_LINK="${INSTALL_ROOT}/current"
PREVIOUS_LINK="${INSTALL_ROOT}/previous"
CONFIG_DIR="/etc/novel-core"
ENV_FILE="${CONFIG_DIR}/server.env"
DATA_DIR="/var/lib/novel-core"
UNIT_PATH="/etc/systemd/system/${SERVICE_NAME}.service"
CADDY_CONF_DIR="/etc/caddy/conf.d"
CADDY_SITE_FILE="${CADDY_CONF_DIR}/novel-core.caddy"
CADDY_MAIN_FILE="/etc/caddy/Caddyfile"
BINARY_ASSET_NAME="novel-core-server-linux-x86_64"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK_DIR=""

cleanup_work_dir() {
    if [[ -n "${WORK_DIR}" && -d "${WORK_DIR}" ]]; then
        rm -rf "${WORK_DIR}"
    fi
}

log() {
    printf '[deploy] %s\n' "$*" >&2
}

err() {
    printf '[deploy] ERROR: %s\n' "$*" >&2
}

die() {
    err "$*"
    exit 1
}

usage() {
    cat <<'EOF'
Usage: deploy.sh <command> [options]

Commands:
  install    Install novel-core-server, systemd unit, env file, and optional Caddy config
  upgrade    Atomically deploy a new binary with /healthz verification and auto-rollback
  rollback   Atomically roll back to the previous release
  status     Show systemd service status, active release, and local /healthz check
  uninstall  Stop and remove service/binaries (pass --purge to also remove config and data)

Options:
  --binary <path>     Path to local novel-core-server binary
  --version <tag>     Private GitHub Release tag (e.g. vps-v0.1.0); requires GITHUB_TOKEN and --repo
  --repo <owner/repo> GitHub repository for --version downloads (or env NOVEL_CORE_REPO)
  --sha256 <hex>      Expected SHA-256 checksum of the binary (optional; auto-checked with --version)
  --domain <domain>   HTTPS domain for Caddy automatic TLS (optional)
  --port <port>       Loopback listen port on 127.0.0.1 (default: 18921)
  --purge             With uninstall, also delete /etc/novel-core and /var/lib/novel-core
  -h, --help          Show this help message
EOF
}

require_root() {
    if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
        die "this command must be run as root (try sudo)"
    fi
}

generate_hex_32() {
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 32
    else
        od -An -N32 -tx1 /dev/urandom | tr -d ' \n'
    fi
}

compute_sha256() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        die "neither sha256sum nor shasum is installed"
    fi
}

verify_sha256() {
    local file="$1"
    local expected="$2"
    local actual
    actual="$(compute_sha256 "$file")"
    if [[ "${actual,,}" != "${expected,,}" ]]; then
        die "SHA-256 mismatch for ${file}: expected ${expected}, got ${actual}"
    fi
    log "SHA-256 verified (${actual})"
}

read_configured_port() {
    local fallback="${1:-18921}"
    if [[ -r "${ENV_FILE}" ]]; then
        local bind_val
        bind_val="$(grep -E '^NOVEL_CORE_BIND=' "${ENV_FILE}" | tail -n1 | cut -d= -f2- | tr -d '[:space:]"'\''' || true)"
        if [[ -n "${bind_val}" && "${bind_val}" == *:* ]]; then
            printf '%s\n' "${bind_val##*:}"
            return 0
        fi
    fi
    printf '%s\n' "${fallback}"
}

download_release_binary() {
    local version="$1"
    local repo="$2"
    local out_dir="$3"

    [[ -n "${repo}" ]] || die "--version requires --repo <owner/repo> or NOVEL_CORE_REPO"
    [[ -n "${GITHUB_TOKEN:-}" ]] || die "--version requires GITHUB_TOKEN for private release access"
    command -v curl >/dev/null 2>&1 || die "curl is required for --version downloads"

    local auth_cfg="${out_dir}/curl-auth.cfg"
    (
        umask 077
        printf 'header = "Authorization: Bearer %s"\n' "${GITHUB_TOKEN}" > "${auth_cfg}"
    )

    local api_url="https://api.github.com/repos/${repo}/releases/tags/${version}"
    local release_json="${out_dir}/release.json"

    log "Fetching private release metadata for ${repo}@${version}"
    curl -fsSL \
        -K "${auth_cfg}" \
        -H "Accept: application/vnd.github+json" \
        -H "X-GitHub-Api-Version: 2022-11-28" \
        "${api_url}" -o "${release_json}"

    local bin_asset_id sums_asset_id
    if command -v jq >/dev/null 2>&1; then
        bin_asset_id="$(jq -r --arg name "${BINARY_ASSET_NAME}" '.assets[] | select(.name == $name) | .id' "${release_json}" | head -n1)"
        sums_asset_id="$(jq -r '.assets[] | select(.name == "SHA256SUMS") | .id' "${release_json}" | head -n1)"
    elif command -v python3 >/dev/null 2>&1; then
        bin_asset_id="$(python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); print(next((str(a["id"]) for a in d.get("assets",[]) if a.get("name")==sys.argv[2]), ""))' "${release_json}" "${BINARY_ASSET_NAME}")"
        sums_asset_id="$(python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); print(next((str(a["id"]) for a in d.get("assets",[]) if a.get("name")=="SHA256SUMS"), ""))' "${release_json}")"
    else
        die "jq or python3 is required to parse GitHub release metadata"
    fi

    [[ -n "${bin_asset_id}" && "${bin_asset_id}" != "null" ]] || die "asset ${BINARY_ASSET_NAME} not found in release ${version}"

    local bin_path="${out_dir}/${BINARY_ASSET_NAME}"
    log "Downloading ${BINARY_ASSET_NAME}"
    curl -fsSL \
        -K "${auth_cfg}" \
        -H "Accept: application/octet-stream" \
        "https://api.github.com/repos/${repo}/releases/assets/${bin_asset_id}" \
        -o "${bin_path}"

    if [[ -n "${sums_asset_id}" && "${sums_asset_id}" != "null" ]]; then
        local sums_path="${out_dir}/SHA256SUMS"
        curl -fsSL \
            -K "${auth_cfg}" \
            -H "Accept: application/octet-stream" \
            "https://api.github.com/repos/${repo}/releases/assets/${sums_asset_id}" \
            -o "${sums_path}"
        local expected
        expected="$(awk -v name="${BINARY_ASSET_NAME}" '$2 == name || $2 == "*"name {print $1; exit}' "${sums_path}")"
        [[ -n "${expected}" ]] || die "checksum for ${BINARY_ASSET_NAME} not found in SHA256SUMS"
        verify_sha256 "${bin_path}" "${expected}"
    else
        log "WARNING: SHA256SUMS asset not found in release ${version}"
    fi

    rm -f "${auth_cfg}"
    printf '%s\n' "${bin_path}"
}

ensure_system_user_and_dirs() {
    if ! id -u "${SERVICE_USER}" >/dev/null 2>&1; then
        log "Creating system user ${SERVICE_USER}"
        useradd --system --home-dir "${DATA_DIR}" --shell /usr/sbin/nologin --user-group "${SERVICE_USER}"
    fi

    install -d -m 0755 "${INSTALL_ROOT}" "${RELEASES_DIR}"
    install -d -m 0750 -o root -g root "${CONFIG_DIR}"
    install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
        "${DATA_DIR}" "${DATA_DIR}/config" "${DATA_DIR}/instances"
}

ensure_env_file() {
    local port="$1"
    if [[ -f "${ENV_FILE}" ]]; then
        log "Keeping existing ${ENV_FILE}"
        return 0
    fi

    local hmac_secret pool_key
    hmac_secret="$(generate_hex_32)"
    pool_key="$(generate_hex_32)"

    log "Generating new ${ENV_FILE} with random secrets (mode 0600)"
    (
        umask 077
        cat > "${ENV_FILE}" <<EOF
NOVEL_CORE_BIND=127.0.0.1:${port}
# Optional admin panel. See deploy/vps/README.md before enabling.
# NOVEL_CORE_ADMIN_BIND=127.0.0.1:18922
# NOVEL_CORE_ADMIN_PASSWORD_HASH=
# NOVEL_CORE_ADMIN_SECURE_COOKIE=true
# NOVEL_CORE_TELEGRAM_BOT_TOKEN=
# NOVEL_CORE_TELEGRAM_CHAT_ID=
NOVEL_CORE_HMAC_SECRET=${hmac_secret}
NOVEL_CORE_HMAC_SECRET_PREV=
NOVEL_CORE_DEVICE_POOL_KEY=${pool_key}
NOVEL_CORE_DATA_DIR=${DATA_DIR}
NOVEL_CORE_MAX_INSTANCES=128
NOVEL_CORE_DISABLED=false
NOVEL_CORE_TIMESTAMP_SKEW_SECS=300
NOVEL_CORE_RATE_LIMIT_RPS=10
NOVEL_CORE_RATE_LIMIT_BURST=30
NOVEL_CORE_GLOBAL_RATE_LIMIT_RPS=100
NOVEL_CORE_GLOBAL_RATE_LIMIT_BURST=200
NOVEL_CORE_REQUEST_TIMEOUT_SECS=25
NOVEL_CORE_TRUST_PROXY_HEADERS=true
NOVEL_CORE_ALLOW_DEVICE_WRITES=false
NOVEL_CORE_ALLOW_ACCOUNT_ROUTES=false
NOVEL_CORE_LOG_LEVEL=info
EOF
    )
    chown root:root "${ENV_FILE}"
    chmod 0600 "${ENV_FILE}"
    log "Secrets written to ${ENV_FILE}. Inspect HMAC secret with: sudo grep '^NOVEL_CORE_HMAC_SECRET=' ${ENV_FILE}"
}

install_systemd_unit() {
    local src_unit="${SCRIPT_DIR}/${SERVICE_NAME}.service"
    [[ -f "${src_unit}" ]] || die "missing systemd unit template at ${src_unit}"
    install -m 0644 "${src_unit}" "${UNIT_PATH}"
    systemctl daemon-reload
    systemctl enable "${SERVICE_NAME}" >/dev/null
}

configure_caddy() {
    local domain="$1"
    local port="$2"

    [[ -n "${domain}" ]] || return 0
    command -v caddy >/dev/null 2>&1 || die "caddy is not installed; install bare-metal Caddy before using --domain"

    local template="${SCRIPT_DIR}/Caddyfile.template"
    [[ -f "${template}" ]] || die "missing Caddyfile.template at ${template}"

    install -d -m 0755 "${CADDY_CONF_DIR}" /var/log/caddy
    if id -u caddy >/dev/null 2>&1; then
        chown caddy:caddy /var/log/caddy
    fi

    local backup_dir="${WORK_DIR:-$(mktemp -d)}"
    local had_site="false"
    local had_main="false"
    if [[ -f "${CADDY_SITE_FILE}" ]]; then
        cp -a "${CADDY_SITE_FILE}" "${backup_dir}/novel-core.caddy.bak"
        had_site="true"
    fi
    if [[ -f "${CADDY_MAIN_FILE}" ]]; then
        cp -a "${CADDY_MAIN_FILE}" "${backup_dir}/Caddyfile.bak"
        had_main="true"
    fi

    local rendered="${CADDY_SITE_FILE}.tmp"
    sed \
        -e "s|__DOMAIN__|${domain}|g" \
        -e "s|__UPSTREAM__|127.0.0.1:${port}|g" \
        "${template}" > "${rendered}"
    mv -f "${rendered}" "${CADDY_SITE_FILE}"
    chmod 0644 "${CADDY_SITE_FILE}"

    if [[ -f "${CADDY_MAIN_FILE}" ]]; then
        if ! grep -Fq "import ${CADDY_CONF_DIR}/*.caddy" "${CADDY_MAIN_FILE}"; then
            printf '\nimport %s/*.caddy\n' "${CADDY_CONF_DIR}" >> "${CADDY_MAIN_FILE}"
        fi
    else
        printf 'import %s/*.caddy\n' "${CADDY_CONF_DIR}" > "${CADDY_MAIN_FILE}"
        chmod 0644 "${CADDY_MAIN_FILE}"
    fi

    if ! caddy validate --config "${CADDY_MAIN_FILE}" --adapter caddyfile; then
        err "Caddy validation failed; restoring previous Caddy configuration"
        if [[ "${had_site}" == "true" ]]; then
            cp -a "${backup_dir}/novel-core.caddy.bak" "${CADDY_SITE_FILE}"
        else
            rm -f "${CADDY_SITE_FILE}"
        fi
        if [[ "${had_main}" == "true" ]]; then
            cp -a "${backup_dir}/Caddyfile.bak" "${CADDY_MAIN_FILE}"
        else
            rm -f "${CADDY_MAIN_FILE}"
        fi
        die "Caddy configuration validation failed for domain ${domain}"
    fi
    systemctl enable --now caddy >/dev/null 2>&1 || true
    systemctl reload caddy
    log "Configured and reloaded Caddy for ${domain} -> 127.0.0.1:${port}"
}

atomic_swap_symlink() {
    local target="$1"
    local link_path="$2"
    local tmp_link="${link_path}.tmp.$$"
    rm -f "${tmp_link}"
    ln -s "${target}" "${tmp_link}"
    mv -Tf "${tmp_link}" "${link_path}"
}

stage_release() {
    local binary_path="$1"
    local release_label="$2"
    local release_id
    release_id="$(date -u +%Y%m%dT%H%M%SZ)-${release_label}"
    local release_dir="${RELEASES_DIR}/${release_id}"

    install -d -m 0755 "${release_dir}"
    install -m 0755 "${binary_path}" "${release_dir}/${SERVICE_NAME}"
    printf '%s\n' "${release_dir}"
}

wait_for_healthz() {
    local port="$1"
    local url="http://127.0.0.1:${port}/healthz"
    local attempt body
    for attempt in $(seq 1 30); do
        if body="$(curl -fsS --max-time 2 "${url}" 2>/dev/null)"; then
            if [[ "${body}" == *'"status":"ok"'* || "${body}" == *'"status": "ok"'* ]]; then
                log "Healthcheck passed (${url})"
                return 0
            fi
        fi
        sleep 0.5
    done
    err "Healthcheck failed after 15s (${url})"
    return 1
}

prune_old_releases() {
    local keep=5
    local active prev
    active="$(readlink -f "${CURRENT_LINK}" 2>/dev/null || true)"
    prev="$(readlink -f "${PREVIOUS_LINK}" 2>/dev/null || true)"

    local count=0
    local entry
    while IFS= read -r entry; do
        [[ -n "${entry}" ]] || continue
        count=$((count + 1))
        if (( count > keep )); then
            local full="${RELEASES_DIR}/${entry}"
            if [[ "${full}" != "${active}" && "${full}" != "${prev}" ]]; then
                rm -rf "${full}"
            fi
        fi
    done < <(ls -1t "${RELEASES_DIR}" 2>/dev/null || true)
}

resolve_binary_input() {
    local binary_arg="$1"
    local version_arg="$2"
    local repo_arg="$3"
    local sha_arg="$4"
    local work_dir="$5"

    local resolved=""
    if [[ -n "${binary_arg}" && -n "${version_arg}" ]]; then
        die "specify either --binary or --version, not both"
    elif [[ -n "${binary_arg}" ]]; then
        [[ -f "${binary_arg}" ]] || die "binary not found: ${binary_arg}"
        resolved="${binary_arg}"
    elif [[ -n "${version_arg}" ]]; then
        resolved="$(download_release_binary "${version_arg}" "${repo_arg}" "${work_dir}")"
    else
        die "either --binary <path> or --version <tag> is required"
    fi

    if [[ -n "${sha_arg}" ]]; then
        verify_sha256 "${resolved}" "${sha_arg}"
    fi
    printf '%s\n' "${resolved}"
}

cmd_install() {
    require_root
    local binary_arg="$1"
    local version_arg="$2"
    local repo_arg="$3"
    local sha_arg="$4"
    local domain_arg="$5"
    local port_arg="$6"

    WORK_DIR="$(mktemp -d)"

    local bin_path
    bin_path="$(resolve_binary_input "${binary_arg}" "${version_arg}" "${repo_arg}" "${sha_arg}" "${WORK_DIR}")"

    ensure_system_user_and_dirs
    ensure_env_file "${port_arg}"

    local label="${version_arg:-local}"
    local release_dir
    release_dir="$(stage_release "${bin_path}" "${label}")"
    atomic_swap_symlink "${release_dir}" "${CURRENT_LINK}"

    install_systemd_unit
    systemctl restart "${SERVICE_NAME}"

    local active_port
    active_port="$(read_configured_port "${port_arg}")"
    wait_for_healthz "${active_port}"
    configure_caddy "${domain_arg}" "${active_port}"
    prune_old_releases
    log "Install complete (active release: ${release_dir})"
}

restart_rollback() {
    # A crash loop in the failed release can exhaust StartLimitBurst before
    # the health check expires. Reset only after switching to the old binary.
    systemctl reset-failed "${SERVICE_NAME}" || die "Rollback could not reset the service start limit"
    systemctl restart "${SERVICE_NAME}" || die "Rollback could not restart ${SERVICE_NAME}; check journalctl -u ${SERVICE_NAME}"
}

cmd_upgrade() {
    require_root
    local binary_arg="$1"
    local version_arg="$2"
    local repo_arg="$3"
    local sha_arg="$4"
    local domain_arg="$5"
    local port_arg="$6"

    [[ -L "${CURRENT_LINK}" ]] || die "no existing installation at ${CURRENT_LINK}; run 'install' first"

    WORK_DIR="$(mktemp -d)"

    local bin_path
    bin_path="$(resolve_binary_input "${binary_arg}" "${version_arg}" "${repo_arg}" "${sha_arg}" "${WORK_DIR}")"

    local prev_target prior_prev_target=""
    prev_target="$(readlink -f "${CURRENT_LINK}")"
    if [[ -L "${PREVIOUS_LINK}" ]]; then
        prior_prev_target="$(readlink -f "${PREVIOUS_LINK}")"
    fi
    local label="${version_arg:-local}"
    local new_release_dir
    new_release_dir="$(stage_release "${bin_path}" "${label}")"

    atomic_swap_symlink "${prev_target}" "${PREVIOUS_LINK}"
    atomic_swap_symlink "${new_release_dir}" "${CURRENT_LINK}"

    local active_port
    active_port="$(read_configured_port "${port_arg}")"
    if ! install_systemd_unit || ! systemctl restart "${SERVICE_NAME}" || ! wait_for_healthz "${active_port}"; then
        err "Upgrade failed; rolling back automatically to ${prev_target}"
        atomic_swap_symlink "${prev_target}" "${CURRENT_LINK}"
        if [[ -n "${prior_prev_target}" && "${prior_prev_target}" != "${prev_target}" ]]; then
            atomic_swap_symlink "${prior_prev_target}" "${PREVIOUS_LINK}"
        else
            rm -f "${PREVIOUS_LINK}"
        fi
        restart_rollback
        if wait_for_healthz "${active_port}"; then
            err "Automatic rollback succeeded; previous release is healthy"
        else
            err "Automatic rollback also failed healthcheck; check journalctl -u ${SERVICE_NAME}"
        fi
        exit 1
    fi

    if [[ -n "${domain_arg}" ]]; then
        configure_caddy "${domain_arg}" "${active_port}"
    fi
    prune_old_releases
    log "Upgrade complete (active release: ${new_release_dir})"
}

cmd_rollback() {
    require_root
    local port_arg="$1"

    [[ -L "${PREVIOUS_LINK}" ]] || die "no previous release recorded at ${PREVIOUS_LINK}"
    local target
    target="$(readlink -f "${PREVIOUS_LINK}")"
    [[ -x "${target}/${SERVICE_NAME}" ]] || die "previous release binary missing at ${target}/${SERVICE_NAME}"

    local current_before=""
    if [[ -L "${CURRENT_LINK}" ]]; then
        current_before="$(readlink -f "${CURRENT_LINK}")"
    fi

    atomic_swap_symlink "${target}" "${CURRENT_LINK}"
    if [[ -n "${current_before}" && "${current_before}" != "${target}" ]]; then
        atomic_swap_symlink "${current_before}" "${PREVIOUS_LINK}"
    fi

    restart_rollback
    local active_port
    active_port="$(read_configured_port "${port_arg}")"
    wait_for_healthz "${active_port}"
    log "Rollback complete (active release: ${target})"
}

cmd_status() {
    local port_arg="$1"
    local active_port
    active_port="$(read_configured_port "${port_arg}")"

    if [[ -L "${CURRENT_LINK}" ]]; then
        log "Active release:   $(readlink -f "${CURRENT_LINK}")"
    else
        log "Active release:   (not installed)"
    fi
    if [[ -L "${PREVIOUS_LINK}" ]]; then
        log "Previous release: $(readlink -f "${PREVIOUS_LINK}")"
    fi

    systemctl status "${SERVICE_NAME}" --no-pager || true
    if command -v curl >/dev/null 2>&1; then
        local body
        if body="$(curl -fsS --max-time 2 "http://127.0.0.1:${active_port}/healthz" 2>/dev/null)"; then
            log "Local /healthz:   OK (${body})"
        else
            log "Local /healthz:   UNREACHABLE (127.0.0.1:${active_port})"
        fi
    fi
}

cmd_uninstall() {
    require_root
    local purge="$1"

    systemctl disable --now "${SERVICE_NAME}" >/dev/null 2>&1 || true
    rm -f "${UNIT_PATH}"
    systemctl daemon-reload
    rm -rf "${INSTALL_ROOT}"

    if [[ -f "${CADDY_SITE_FILE}" ]]; then
        rm -f "${CADDY_SITE_FILE}"
        if command -v caddy >/dev/null 2>&1 && systemctl is-active --quiet caddy; then
            systemctl reload caddy || true
        fi
    fi

    if [[ "${purge}" == "true" ]]; then
        rm -rf "${CONFIG_DIR}" "${DATA_DIR}"
        if id -u "${SERVICE_USER}" >/dev/null 2>&1; then
            userdel "${SERVICE_USER}" || true
        fi
        log "Uninstalled and purged config/data directories"
    else
        log "Uninstalled binaries and systemd unit (preserved ${CONFIG_DIR} and ${DATA_DIR}; pass --purge to remove)"
    fi
}

main() {
    if [[ $# -lt 1 ]]; then
        usage
        exit 1
    fi

    local cmd="$1"
    shift

    local binary_arg=""
    local version_arg=""
    local repo_arg="${NOVEL_CORE_REPO:-}"
    local sha_arg=""
    local domain_arg=""
    local port_arg="18921"
    local purge="false"

    while [[ $# -gt 0 ]]; do
        case "$1" in
            --binary)
                [[ $# -ge 2 ]] || die "--binary requires an argument"
                binary_arg="$2"
                shift 2
                ;;
            --version)
                [[ $# -ge 2 ]] || die "--version requires an argument"
                version_arg="$2"
                shift 2
                ;;
            --repo)
                [[ $# -ge 2 ]] || die "--repo requires an argument"
                repo_arg="$2"
                shift 2
                ;;
            --sha256)
                [[ $# -ge 2 ]] || die "--sha256 requires an argument"
                sha_arg="$2"
                shift 2
                ;;
            --domain)
                [[ $# -ge 2 ]] || die "--domain requires an argument"
                domain_arg="$2"
                shift 2
                ;;
            --port)
                [[ $# -ge 2 ]] || die "--port requires an argument"
                port_arg="$2"
                shift 2
                ;;
            --purge)
                purge="true"
                shift
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                die "unknown option: $1"
                ;;
        esac
    done

    case "${cmd}" in
        install)
            cmd_install "${binary_arg}" "${version_arg}" "${repo_arg}" "${sha_arg}" "${domain_arg}" "${port_arg}"
            ;;
        upgrade)
            cmd_upgrade "${binary_arg}" "${version_arg}" "${repo_arg}" "${sha_arg}" "${domain_arg}" "${port_arg}"
            ;;
        rollback)
            cmd_rollback "${port_arg}"
            ;;
        status)
            cmd_status "${port_arg}"
            ;;
        uninstall)
            cmd_uninstall "${purge}"
            ;;
        -h|--help)
            usage
            ;;
        *)
            die "unknown command: ${cmd}"
            ;;
    esac
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    trap cleanup_work_dir EXIT
    main "$@"
fi
