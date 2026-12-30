#!/usr/bin/env bash
set -euo pipefail

REPO="zennbuilds/kanso-try"
BIN_DIR="${HOME}/.local/bin"
BIN_PATH="${BIN_DIR}/kanso-try"

mkdir -p "${BIN_DIR}"

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64)              printf 'x86_64-unknown-linux-gnu' ;;
    Linux:aarch64|Linux:arm64) printf 'aarch64-unknown-linux-gnu' ;;
    Darwin:arm64)              printf 'aarch64-apple-darwin' ;;
    Darwin:x86_64)             printf 'x86_64-apple-darwin' ;;
    *)                         return 1 ;;
  esac
}

verify_sha256() {
  local file="$1"
  local sums_file="$2"
  local asset_name="$3"
  local expected actual
  expected="$(awk -v name="${asset_name}" '$2 == name || $2 == ("*" name) { print tolower($1); exit }' "${sums_file}")"
  if [[ -z "${expected}" ]]; then
    return 0
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "${file}" | awk '{ print tolower($1) }')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "${file}" | awk '{ print tolower($1) }')"
  else
    return 0
  fi
  if [[ "${actual}" != "${expected}" ]]; then
    echo "error: SHA-256 checksum mismatch for ${asset_name} (expected ${expected}, got ${actual})" >&2
    return 1
  fi
  return 0
}

install_from_release() {
  local target version base_url asset url sums_url tmpdir
  target="$(detect_target)" || return 1
  command -v curl >/dev/null 2>&1 || return 1
  command -v tar >/dev/null 2>&1 || return 1

  version="${KANSO_TRY_VERSION:-latest}"
  if [[ "${version}" == "latest" ]]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
  else
    base_url="https://github.com/${REPO}/releases/download/${version}"
  fi
  asset="kanso-try-${target}.tar.gz"
  url="${base_url}/${asset}"
  sums_url="${base_url}/SHA256SUMS"

  tmpdir="$(mktemp -d)"
  if curl -fsSL "${url}" -o "${tmpdir}/kanso-try.tar.gz" 2>/dev/null; then
    if curl -fsSL "${sums_url}" -o "${tmpdir}/SHA256SUMS" 2>/dev/null; then
      if ! verify_sha256 "${tmpdir}/kanso-try.tar.gz" "${tmpdir}/SHA256SUMS" "${asset}"; then
        rm -rf "${tmpdir}"
        exit 1
      fi
    fi
    tar -xzf "${tmpdir}/kanso-try.tar.gz" -C "${tmpdir}"
    install -m 755 "${tmpdir}/kanso-try" "${BIN_PATH}"
    rm -rf "${tmpdir}"
    return 0
  fi
  rm -rf "${tmpdir}"
  return 1
}

install_from_source() {
  local script_path script_dir
  script_path="${BASH_SOURCE[0]:-}"
  if [[ -n "${script_path}" ]]; then
    script_dir="$(cd "$(dirname "${script_path}")" && pwd)"
    if [[ -f "${script_dir}/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
      echo "Building kanso-try from local checkout..."
      cargo build --release --manifest-path "${script_dir}/Cargo.toml"
      install -m 755 "${script_dir}/target/release/kanso-try" "${BIN_PATH}"
      return 0
    fi
  fi
  if command -v cargo >/dev/null 2>&1; then
    echo "Installing kanso-try from GitHub source via cargo..."
    cargo install --git "https://github.com/${REPO}.git" --root "${HOME}/.local" --locked
    return 0
  fi
  return 1
}

if [[ "${KANSO_TRY_FROM_SOURCE:-0}" == "1" ]]; then
  install_from_source
elif ! install_from_release; then
  install_from_source || {
    echo "error: could not download a prebuilt kanso-try binary and cargo is not installed." >&2
    echo "Install Rust from https://rustup.rs/ or download a binary from https://github.com/${REPO}/releases" >&2
    exit 1
  }
fi

echo ""
echo "Opening Try Kanso OS..."
case ":${PATH}:" in
  *":${BIN_DIR}:"*)
    echo "Tip: run \`kanso-try\` anytime to try again, or \`kanso-try uninstall\` to clean up."
    ;;
  *)
    echo "Tip: run \`${BIN_PATH}\` anytime to try again, or \`${BIN_PATH} uninstall\` to clean up."
    ;;
esac
echo ""

if [[ ! -t 0 ]] && ( : </dev/tty ) 2>/dev/null; then
  if [[ $# -gt 0 ]]; then
    exec "${BIN_PATH}" "$@" </dev/tty
  fi
  exec "${BIN_PATH}" </dev/tty
fi
if [[ $# -gt 0 ]]; then
  exec "${BIN_PATH}" "$@"
fi
exec "${BIN_PATH}"
