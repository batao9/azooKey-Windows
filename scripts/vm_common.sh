#!/usr/bin/env bash
# Shared VirtualBox / SSH / snapshot helpers for legacy VM Bash scripts.
# Standard VM workflows should enter via `python3 scripts/vm.py`.

vm_resolve_vbox_manage() {
  if [[ -z "${VBOX_MANAGE:-}" ]]; then
    if command -v VBoxManage >/dev/null 2>&1; then
      VBOX_MANAGE="$(command -v VBoxManage)"
    elif [[ -x "/mnt/c/Program Files/Oracle/VirtualBox/VBoxManage.exe" ]]; then
      VBOX_MANAGE="/mnt/c/Program Files/Oracle/VirtualBox/VBoxManage.exe"
    fi
  fi
}

vm_init_ssh_hosts() {
  DEFAULT_GATEWAY_IP="$(ip route | awk '/default/ {print $3; exit}' || true)"
  HOST_IP="${SSH_HOST:-${DEFAULT_GATEWAY_IP:-127.0.0.1}}"
  FALLBACK_HOST=""
  if [[ "$HOST_IP" == "127.0.0.1" && -n "$DEFAULT_GATEWAY_IP" ]]; then
    FALLBACK_HOST="$DEFAULT_GATEWAY_IP"
  elif [[ "$HOST_IP" != "127.0.0.1" ]]; then
    FALLBACK_HOST="127.0.0.1"
  fi
  ACTIVE_HOST="$HOST_IP"
}

vm_init_ssh_opts() {
  local known_hosts_file="${1:-}"
  local connect_timeout="${2:-5}"
  SSH_OPTS=(-i "$SSH_KEY" -p "$SSH_PORT")
  SCP_OPTS=(-i "$SSH_KEY" -P "$SSH_PORT")
  if [[ -n "$known_hosts_file" ]]; then
    SSH_OPTS+=(-o "UserKnownHostsFile=$known_hosts_file")
    SCP_OPTS+=(-o "UserKnownHostsFile=$known_hosts_file")
  fi
  SSH_OPTS+=(
    -o StrictHostKeyChecking=accept-new
    -o BatchMode=yes
    -o "ConnectTimeout=$connect_timeout"
    -o ServerAliveInterval=5
    -o ServerAliveCountMax=2
  )
  SCP_OPTS+=(
    -o StrictHostKeyChecking=accept-new
    -o BatchMode=yes
    -o "ConnectTimeout=$connect_timeout"
    -o ServerAliveInterval=5
    -o ServerAliveCountMax=2
  )
}

require_env() {
  local name="$1"
  if [[ -z "${!name:-}" ]]; then
    log "環境変数 $name を設定してください"
    exit 1
  fi
}

vbox() {
  "$VBOX_MANAGE" "$@"
}

matches_fixed() {
  if command -v rg >/dev/null 2>&1; then
    rg -F "$1" -q
  else
    grep -F "$1" -q
  fi
}

matches_regex() {
  if command -v rg >/dev/null 2>&1; then
    rg -q "$1"
  else
    grep -q -- "$1"
  fi
}

is_vm_running() {
  local running_vms
  running_vms="$(vbox list runningvms)"
  if printf '%s\n' "$running_vms" | matches_fixed "\"$VM_NAME\""; then
    return 0
  fi
  printf '%s\n' "$running_vms" | matches_fixed "{$VM_NAME}"
}

snapshot_exists() {
  vbox snapshot "$VM_NAME" list --machinereadable | matches_fixed "=\"$SNAPSHOT_NAME\""
}

prune_orphan_media_after_restore() {
  if [[ "${PRUNE_ORPHAN_MEDIA_AFTER_RESTORE:-0}" != "1" ]]; then
    return 0
  fi

  if ! "$REPO_ROOT/scripts/vm_prune_orphan_media.sh" "$VM_NAME"; then
    log "orphan media prune に失敗しました。処理を続行します"
  fi
}

wait_for_ssh() {
  local tries=120
  local ready_timeout="${SSH_READY_TIMEOUT_SEC:-10}"
  local hosts=("$HOST_IP")
  if [[ -n "$FALLBACK_HOST" && "$FALLBACK_HOST" != "$HOST_IP" ]]; then
    hosts+=("$FALLBACK_HOST")
  fi

  for ((i=1; i<=tries; i++)); do
    local host
    for host in "${hosts[@]}"; do
      # sshd 起動直後の banner 待ちでハングしないよう 1 試行ごとに上限時間を設ける。
      if timeout --foreground "${ready_timeout}s" ssh "${SSH_OPTS[@]}" "$SSH_USER@$host" "echo ready" >/dev/null 2>&1; then
        ACTIVE_HOST="$host"
        log "SSH 接続確認: OK (host=$ACTIVE_HOST, try $i/$tries)"
        return 0
      fi
    done
    sleep 2
  done
  return 1
}

wait_for_vm_poweroff() {
  local tries=60
  for ((i=1; i<=tries; i++)); do
    if ! is_vm_running; then
      return 0
    fi
    sleep 2
  done
  return 1
}

shutdown_vm_normally() {
  if ! is_vm_running; then
    return 0
  fi
  log "VM を通常停止します: $VM_NAME"
  vbox controlvm "$VM_NAME" acpipowerbutton >/dev/null || true
  if ! wait_for_vm_poweroff; then
    log "通常停止がタイムアウトしました。VM の状態を保持します: $VM_NAME"
    return 1
  fi
}

ensure_submodules() {
  log "サブモジュールを同期・初期化します"
  git -C "$REPO_ROOT" submodule sync --recursive
  git -C "$REPO_ROOT" submodule update --init --recursive

  local submodule_status
  submodule_status="$(git -C "$REPO_ROOT" submodule status --recursive || true)"
  if echo "$submodule_status" | matches_regex "^-"; then
    log "未初期化サブモジュールがあります。続行できません。"
    echo "$submodule_status"
    exit 1
  fi
}
