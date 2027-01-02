"""Dynamic Linked Clone pool, resource admission, exclusivity, and GC for scripts/vm.py."""
import base64
import contextlib
import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import time
import uuid

EPHEMERAL_PREFIX = 'azookey-eph-'

DEFAULT_LIMITS = {
    'min_free_ram_mb': 10240,
    'min_free_disk_mb': 25600,
    'max_total_vcpus': 12,
    'wait_timeout': 1800,
    'clone_timeout': 180,
    'delete_timeout': 180,
    'poll_interval': 2.0,
}

ROLE_DEFAULTS = {
    'build': {
        'memory_mb': 8192,
        'cpus': 4,
        'estimated_disk_mb': 18000,
        'port_range': [2240, 2259],
    },
    'manual': {
        'memory_mb': 6144,
        'cpus': 3,
        'estimated_disk_mb': 5000,
        'port_range': [2260, 2279],
    },
    'disposable': {
        'memory_mb': 6144,
        'cpus': 3,
        'estimated_disk_mb': 5000,
        'port_range': [2260, 2279],
    },
}

ACTIVE_LEASE_STATES = ('creating', 'active', 'session', 'deleting')
ALL_RESERVED_STATES = ('creating', 'active', 'session', 'deleting', 'orphaned')
SESSION_CONTINUATION_COMMANDS = (
    'reboot', 'exec', 'doctor', 'upload', 'download', 'handoff',
    'screenshot', 'wake', 'shutdown', 'reset', 'recover-poweroff',
    'diagnostics', 'operation-status', 'resolve-operation',
)
MAINTENANCE_COMMANDS = (
    'prepare', 'snapshot', 'restore', 'detach-install-media',
)


def utc_now():
    return dt.datetime.now(dt.timezone.utc).isoformat()


def vm_hash(vm_id):
    return hashlib.sha256(str(vm_id).encode()).hexdigest()


def normalize_uuid(value):
    return str(value or '').strip().strip('{}').lower()


def is_uuid_string(value):
    return bool(re.fullmatch(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', normalize_uuid(value)))


def resolve_canonical_vm_uuid(vbox_runner, vm_identifier, error_cls=RuntimeError):
    """Resolve a configured VM name or UUID to its canonical lowercase UUID."""
    norm = normalize_uuid(vm_identifier)
    if is_uuid_string(norm):
        return norm
    raw = vbox_runner('showvminfo', str(vm_identifier), '--machinereadable', timeout=30)
    info = parse_vbox_machinereadable(raw)
    resolved = normalize_uuid(info.get('UUID'))
    if not is_uuid_string(resolved):
        raise error_cls(f'Could not resolve canonical UUID for VM {vm_identifier!r}', 'failed')
    return resolved


def smbios_swapped_uuid(value):
    """Return the SMBIOS 2.6+ little-endian field-swapped equivalent of a UUID."""
    raw = normalize_uuid(value)
    parts = raw.split('-')
    if len(parts) != 5 or [len(p) for p in parts] != [8, 4, 4, 4, 12]:
        return None
    try:
        swapped = [
            ''.join(reversed([parts[0][i:i + 2] for i in range(0, 8, 2)])),
            ''.join(reversed([parts[1][i:i + 2] for i in range(0, 4, 2)])),
            ''.join(reversed([parts[2][i:i + 2] for i in range(0, 4, 2)])),
            parts[3],
            parts[4],
        ]
    except ValueError:
        return None
    return '-'.join(swapped)


def guest_uuid_matches(expected_uuid, observed_uuid):
    exp = normalize_uuid(expected_uuid)
    obs = normalize_uuid(observed_uuid)
    if not exp or not obs:
        return False
    if exp == obs:
        return True
    swapped = smbios_swapped_uuid(exp)
    return bool(swapped and swapped == obs)


def process_identity(pid=None):
    pid = os.getpid() if pid is None else int(pid)
    try:
        stat = Path(f'/proc/{pid}/stat').read_text(encoding='ascii', errors='replace')
        rparen = stat.rindex(')')
        fields = stat[rparen + 2:].split()
        # fields[0] is state (field 3 in proc(5)); starttime is field 22 => index 19.
        return pid, fields[19]
    except (OSError, ValueError, IndexError):
        return pid, None


def is_process_alive(pid, expected_starttime=None):
    if pid is None:
        return False
    try:
        pid = int(pid)
    except (TypeError, ValueError):
        return False
    if pid <= 0:
        return False
    try:
        stat = Path(f'/proc/{pid}/stat').read_text(encoding='ascii', errors='replace')
        rparen = stat.rindex(')')
        fields = stat[rparen + 2:].split()
        state = fields[0]
        starttime = fields[19]
    except (OSError, ValueError, IndexError):
        return False
    if state == 'Z':
        return False
    if expected_starttime is not None and starttime != str(expected_starttime):
        return False
    return True


def validate_int(profile, key, default, minimum=1, error_cls=RuntimeError):
    value = profile.get(key, default)
    if type(value) is not int or value < minimum:
        raise error_cls(f'{key} must be an integer >= {minimum}')
    return value


def resolve_ephemeral_settings(profile, error_cls=RuntimeError):
    role = profile.get('role', 'manual')
    role_defaults = ROLE_DEFAULTS.get(role, ROLE_DEFAULTS['manual'])
    memory_mb = validate_int(profile, 'memory_mb', role_defaults['memory_mb'], minimum=1024, error_cls=error_cls)
    cpus = validate_int(profile, 'cpus', role_defaults['cpus'], minimum=1, error_cls=error_cls)
    estimated_disk_mb = validate_int(profile, 'estimated_disk_mb', role_defaults['estimated_disk_mb'], minimum=256, error_cls=error_cls)
    min_free_ram_mb = validate_int(profile, 'min_free_ram_mb', DEFAULT_LIMITS['min_free_ram_mb'], minimum=0, error_cls=error_cls)
    min_free_disk_mb = validate_int(profile, 'min_free_disk_mb', DEFAULT_LIMITS['min_free_disk_mb'], minimum=0, error_cls=error_cls)
    max_total_vcpus = validate_int(profile, 'max_total_vcpus', DEFAULT_LIMITS['max_total_vcpus'], minimum=0, error_cls=error_cls)
    wait_timeout = validate_int(profile, 'wait_timeout', DEFAULT_LIMITS['wait_timeout'], minimum=0, error_cls=error_cls)
    clone_timeout = validate_int(profile, 'clone_timeout', DEFAULT_LIMITS['clone_timeout'], minimum=10, error_cls=error_cls)
    delete_timeout = validate_int(profile, 'delete_timeout', DEFAULT_LIMITS['delete_timeout'], minimum=10, error_cls=error_cls)

    port_range = profile.get('port_range', role_defaults['port_range'])
    if (not isinstance(port_range, list) or len(port_range) != 2 or
            any(type(v) is not int for v in port_range) or
            not (1024 <= port_range[0] <= port_range[1] <= 65535)):
        raise error_cls('port_range must be [low, high] integers within 1024..65535')

    return {
        'ephemeral': bool(profile.get('ephemeral', False)),
        'memory_mb': memory_mb,
        'cpus': cpus,
        'estimated_disk_mb': estimated_disk_mb,
        'min_free_ram_mb': min_free_ram_mb,
        'min_free_disk_mb': min_free_disk_mb,
        'max_total_vcpus': max_total_vcpus,
        'wait_timeout': wait_timeout,
        'clone_timeout': clone_timeout,
        'delete_timeout': delete_timeout,
        'port_range': [port_range[0], port_range[1]],
        'ephemeral_base_folder': profile.get('ephemeral_base_folder'),
    }


def classify_exclusivity(command, args, maintenance_active=False):
    """Return (mode, reason, mandatory).

    Mirrors scripts/vm-test.ps1 benchmark detection (case-insensitive).
    `--allow-parallel` may only downgrade non-mandatory automatic benchmark exclusivity.
    """
    preserve = command in ('start', 'shutdown') and bool(getattr(args, 'keep_current', False))
    if command in MAINTENANCE_COMMANDS or preserve or maintenance_active:
        return 'exclusive', 'maintenance', True

    if getattr(args, 'exclusive', False):
        return 'exclusive', 'explicit', True

    if command == 'test':
        swift_filter = (getattr(args, 'swift_filter', '') or '').strip()
        lower = swift_filter.lower()
        is_bench = False
        if lower in ('rightcontextevaluation', 'zenzmodelevaluation', 'zenzbackendabevaluation'):
            is_bench = True
        elif 'englishdictionary' in lower and lower != 'englishdictionaryresourcevalidationanddefaults':
            is_bench = True
        if is_bench:
            if getattr(args, 'allow_parallel', False):
                return 'shared', f'benchmark-parallel-override:{swift_filter}', False
            return 'exclusive', f'auto-benchmark:{swift_filter}', False

    return 'shared', None, False


def win_to_host_path(win_path):
    cleaned = str(win_path or '').strip().replace('\\\\', '\\')
    match = re.match(r'^([A-Za-z]):[\\/](.*)$', cleaned)
    if not match:
        return None
    drive = match.group(1).lower()
    rest = match.group(2).replace('\\', '/')
    candidate = Path(f'/mnt/{drive}') / rest
    if Path(f'/mnt/{drive}').exists():
        return candidate
    try:
        out = subprocess.check_output(['wslpath', '-u', cleaned], text=True, timeout=10).strip()
        return Path(out) if out else None
    except (OSError, subprocess.SubprocessError):
        return None


def windows_drive_letter(win_path):
    match = re.match(r'^([A-Za-z]):', str(win_path or '').strip())
    return match.group(1).upper() if match else 'C'


def directory_allocated_mb(path):
    if not path:
        return 0
    root = Path(path)
    if not root.exists():
        return 0
    total_bytes = 0
    try:
        for dirpath, _, filenames in os.walk(root):
            for name in filenames:
                try:
                    st = os.lstat(os.path.join(dirpath, name))
                    blocks = getattr(st, 'st_blocks', 0)
                    total_bytes += blocks * 512 if blocks and blocks > 0 else st.st_size
                except OSError:
                    continue
    except OSError:
        return 0
    return total_bytes // (1024 * 1024)


@contextlib.contextmanager
def scheduler_lock(lock_root):
    lock_root = Path(lock_root)
    lock_root.mkdir(parents=True, exist_ok=True)
    with (lock_root / 'scheduler.lock').open('a+') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)


@contextlib.contextmanager
def vbox_ctl_lock(lock_root):
    lock_root = Path(lock_root)
    lock_root.mkdir(parents=True, exist_ok=True)
    with (lock_root / 'vbox-ctl.lock').open('a+') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)


def ledger_path(lock_root):
    return Path(lock_root) / 'leases.json'


def empty_ledger():
    return {'version': 1, 'generation': 0, 'leases': {}, 'exclusive_queue': []}


def load_ledger(lock_root):
    path = ledger_path(lock_root)
    if not path.exists():
        return empty_ledger()
    data = json.loads(path.read_text(encoding='utf-8'))
    if not isinstance(data, dict):
        raise RuntimeError(f'Corrupt VM lease ledger: {path}')
    data.setdefault('version', 1)
    data.setdefault('generation', 0)
    data.setdefault('leases', {})
    data.setdefault('exclusive_queue', [])
    return data


def save_ledger(lock_root, data):
    path = ledger_path(lock_root)
    path.parent.mkdir(parents=True, exist_ok=True)
    data['generation'] = int(data.get('generation', 0)) + 1
    tmp = path.with_suffix('.json.tmp.' + uuid.uuid4().hex[:8])
    payload = json.dumps(data, ensure_ascii=False, indent=2) + '\n'
    with tmp.open('w', encoding='utf-8') as handle:
        handle.write(payload)
        handle.flush()
        os.fsync(handle.fileno())
    tmp.replace(path)
    return data['generation']


def prune_dead_exclusive_waiters(data):
    before = len(data.get('exclusive_queue', []))
    alive = [w for w in data.get('exclusive_queue', [])
             if is_process_alive(w.get('pid'), w.get('pid_starttime'))]
    if len(alive) != before:
        data['exclusive_queue'] = alive
        return True
    return False


def release_lock_handles(handles):
    for handle in handles:
        try:
            fcntl.flock(handle, fcntl.LOCK_UN)
        except OSError:
            pass
        try:
            handle.close()
        except OSError:
            pass


def try_acquire_template_locks(lock_root, template_uuids, exclusive=False):
    """Acquire non-blocking template UUID locks in canonical sorted order.

    Returns list of open locked file handles on success, or None if any conflicts.
    """
    lock_root = Path(lock_root)
    lock_root.mkdir(parents=True, exist_ok=True)
    mode = (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB
    ordered = sorted({normalize_uuid(u) or str(u) for u in template_uuids if u})
    handles = []
    for ident in ordered:
        path = lock_root / (vm_hash(ident) + '.lock')
        handle = path.open('a+')
        try:
            fcntl.flock(handle, mode)
        except BlockingIOError:
            handle.close()
            release_lock_handles(handles)
            return None
        handles.append(handle)
    return handles


def try_acquire_clone_lock(lock_root, clone_uuid):
    lock_root = Path(lock_root)
    lock_root.mkdir(parents=True, exist_ok=True)
    path = lock_root / (vm_hash(normalize_uuid(clone_uuid) or clone_uuid) + '.lock')
    handle = path.open('a+')
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        handle.close()
        return None
    return handle


def template_pending_blocks(lock_root, template_uuids, allow_workspace=None,
                            allow_maintenance_continuation=False, maintenance_only=False):
    """Return blocking pending reservation details for any template UUID, or None."""
    lock_root = Path(lock_root)
    for ident in sorted({normalize_uuid(u) or str(u) for u in template_uuids if u}):
        reservation = lock_root / (vm_hash(ident) + '.pending.json')
        if not reservation.exists():
            continue
        try:
            pending = json.loads(reservation.read_text(encoding='utf-8'))
        except (OSError, ValueError):
            return {'template_vm': ident, 'reservation': str(reservation), 'reason': 'unreadable pending reservation'}
        if maintenance_only and pending.get('mode') != 'maintenance':
            continue
        if (allow_maintenance_continuation and allow_workspace and
                pending.get('mode') == 'maintenance' and
                pending.get('operation') == 'session' and
                pending.get('workspace') == allow_workspace):
            continue
        return {'template_vm': ident, 'reservation': str(reservation), 'pending': pending}
    return None


def probe_windows_host_resources(storage_win_path, timeout=20, error_cls=RuntimeError):
    drive = windows_drive_letter(storage_win_path)
    ps = (
        "$ProgressPreference='SilentlyContinue'; "
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
        "$os = Get-CimInstance Win32_OperatingSystem; "
        f"$disk = Get-CimInstance Win32_LogicalDisk -Filter \"DeviceID='{drive}:'\"; "
        "$ports = @(); "
        "try { $ports = @(Get-NetTCPConnection -State Listen -ErrorAction Stop | Select-Object -ExpandProperty LocalPort -Unique) } catch { $ports = @() }; "
        "$procs = @(Get-CimInstance Win32_Process -Filter \"Name='VBoxHeadless.exe' OR Name='VirtualBoxVM.exe'\" | "
        "Select-Object ProcessId,Name,WorkingSetSize,CommandLine); "
        "@{ total_kb=[int64]$os.TotalVisibleMemorySize; free_kb=[int64]$os.FreePhysicalMemory; "
        "disk_free_bytes=if($disk){[int64]$disk.FreeSpace}else{-1}; "
        "disk_total_bytes=if($disk){[int64]$disk.Size}else{-1}; "
        f"drive='{drive}:'; "
        "listening_ports=$ports; vbox_procs=$procs } | ConvertTo-Json -Compress -Depth 4"
    )
    encoded = base64.b64encode(ps.encode('utf-16le')).decode()
    exe = '/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe'
    try:
        proc = subprocess.run(
            [exe, '-NoProfile', '-EncodedCommand', encoded],
            stdin=subprocess.DEVNULL, capture_output=True, text=True,
            encoding='utf-8', errors='replace', timeout=timeout,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise error_cls(f'Host resource probe failed: {error}', 'blocked') from error
    if proc.returncode != 0:
        raise error_cls(f'Host resource probe exited {proc.returncode}: {proc.stderr.strip()[:200]}', 'blocked')
    try:
        raw = json.loads(proc.stdout.lstrip('\ufeff').strip())
    except ValueError as error:
        raise error_cls(f'Host resource probe returned malformed JSON: {error}', 'blocked') from error
    if not isinstance(raw, dict):
        raise error_cls('Host resource probe returned non-object payload', 'blocked')
    total_kb = raw.get('total_kb')
    free_kb = raw.get('free_kb')
    disk_free_bytes = raw.get('disk_free_bytes')
    if (type(total_kb) is not int or total_kb <= 0 or
            type(free_kb) is not int or free_kb < 0 or
            type(disk_free_bytes) is not int or disk_free_bytes < 0):
        raise error_cls(f'Host resource probe returned incomplete metrics: {raw}', 'blocked')

    vbox_ws_by_uuid = {}
    procs = raw.get('vbox_procs') or []
    if isinstance(procs, dict):
        procs = [procs]
    for item in procs:
        if not isinstance(item, dict):
            continue
        cmd = str(item.get('CommandLine') or '')
        ws = item.get('WorkingSetSize')
        if type(ws) is not int or ws < 0:
            continue
        match = re.search(r'--startvm\s+\{?([0-9a-fA-F-]{36})\}?', cmd)
        if match:
            uid = normalize_uuid(match.group(1))
            vbox_ws_by_uuid[uid] = vbox_ws_by_uuid.get(uid, 0) + ws

    ports_raw = raw.get('listening_ports') or []
    if isinstance(ports_raw, int):
        ports_raw = [ports_raw]
    listening_ports = {int(p) for p in ports_raw if type(p) is int and 1 <= p <= 65535}

    return {
        'probed_at': utc_now(),
        'source': 'windows-powershell',
        'drive': raw.get('drive', f'{drive}:'),
        'total_ram_mb': total_kb // 1024,
        'free_ram_mb': free_kb // 1024,
        'disk_free_mb': disk_free_bytes // (1024 * 1024),
        'listening_ports': listening_ports,
        'vbox_ws_mb_by_uuid': {k: v // (1024 * 1024) for k, v in vbox_ws_by_uuid.items()},
    }


def probe_linux_host_resources(storage_path, error_cls=RuntimeError):
    try:
        meminfo = {}
        for line in Path('/proc/meminfo').read_text(encoding='ascii').splitlines():
            parts = line.split()
            if len(parts) >= 2 and parts[0].endswith(':'):
                meminfo[parts[0][:-1]] = int(parts[1])
        total_kb = meminfo['MemTotal']
        free_kb = meminfo.get('MemAvailable', meminfo['MemFree'])
        target = Path(storage_path or Path.home())
        while not target.exists() and target.parent != target:
            target = target.parent
        stat = os.statvfs(str(target))
        disk_free_mb = (stat.f_bavail * stat.f_frsize) // (1024 * 1024)
    except (OSError, KeyError, ValueError) as error:
        raise error_cls(f'Linux host resource probe failed: {error}', 'blocked') from error
    return {
        'probed_at': utc_now(),
        'source': 'linux-proc',
        'drive': str(target),
        'total_ram_mb': total_kb // 1024,
        'free_ram_mb': free_kb // 1024,
        'disk_free_mb': disk_free_mb,
        'listening_ports': set(),
        'vbox_ws_mb_by_uuid': {},
    }


def probe_host_resources(vbox_path, storage_path, error_cls=RuntimeError):
    if str(vbox_path).lower().endswith('.exe'):
        return probe_windows_host_resources(storage_path, error_cls=error_cls)
    return probe_linux_host_resources(storage_path, error_cls=error_cls)


def local_port_is_free(host, port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.settimeout(0.2)
        return sock.connect_ex((host, int(port))) != 0
    except OSError:
        return False
    finally:
        sock.close()


def select_available_port(port_range, used_ports, listening_ports, host='127.0.0.1'):
    low, high = port_range
    for port in range(low, high + 1):
        if port in used_ports or port in listening_ports:
            continue
        if not local_port_is_free(host, port):
            continue
        return port
    return None


def evaluate_budget(probe, ledger, req_memory_mb, req_cpus, req_disk_mb,
                    min_free_ram_mb, min_free_disk_mb, max_total_vcpus,
                    port_range, static_ports=(), host='127.0.0.1'):
    leases = ledger.get('leases', {})
    ws_map = probe.get('vbox_ws_mb_by_uuid', {})
    uncommitted_ram_mb = 0
    uncommitted_disk_mb = 0
    used_vcpus = 0
    used_ports = set(int(p) for p in static_ports if p)

    for lease in leases.values():
        state = lease.get('state')
        if state not in ALL_RESERVED_STATES:
            continue
        if lease.get('port'):
            used_ports.add(int(lease['port']))
        lease_ram = int(lease.get('memory_mb', 0))
        lease_disk = int(lease.get('estimated_disk_mb', 0))
        lease_cpus = int(lease.get('cpus', 0))
        uid = normalize_uuid(lease.get('clone_uuid'))

        # Cap any measured RAM credit strictly by the lease reservation and
        # match only by exact clone UUID so unmanaged VMs never subsidize a lease.
        measured_ram = int(ws_map.get(uid, 0)) if state in ('active', 'session') else 0
        ram_credit = min(lease_ram, max(0, measured_ram))
        uncommitted_ram_mb += max(0, lease_ram - ram_credit)

        actual_disk = directory_allocated_mb(lease.get('clone_dir_host'))
        disk_credit = min(lease_disk, max(0, actual_disk))
        uncommitted_disk_mb += max(0, lease_disk - disk_credit)

        if state in ACTIVE_LEASE_STATES:
            used_vcpus += lease_cpus

    effective_free_ram_mb = probe['free_ram_mb'] - uncommitted_ram_mb
    effective_free_disk_mb = probe['disk_free_mb'] - uncommitted_disk_mb
    ram_headroom_mb = effective_free_ram_mb - min_free_ram_mb
    disk_headroom_mb = effective_free_disk_mb - min_free_disk_mb

    reasons = []
    if ram_headroom_mb < req_memory_mb:
        reasons.append(
            f'insufficient RAM (effective_free={effective_free_ram_mb}MB, reserve={min_free_ram_mb}MB, needed={req_memory_mb}MB)'
        )
    if disk_headroom_mb < req_disk_mb:
        reasons.append(
            f'insufficient disk (effective_free={effective_free_disk_mb}MB, reserve={min_free_disk_mb}MB, needed={req_disk_mb}MB)'
        )
    if max_total_vcpus > 0 and (used_vcpus + req_cpus) > max_total_vcpus:
        reasons.append(
            f'vCPU cap reached (used={used_vcpus}, requested={req_cpus}, max={max_total_vcpus})'
        )
    port = select_available_port(port_range, used_ports, probe.get('listening_ports', set()), host=host)
    if port is None:
        reasons.append(f'no free SSH port in range {port_range[0]}..{port_range[1]}')

    return {
        'admitted': not reasons,
        'reasons': reasons,
        'port': port,
        'host_free_ram_mb': probe['free_ram_mb'],
        'host_total_ram_mb': probe['total_ram_mb'],
        'host_free_disk_mb': probe['disk_free_mb'],
        'uncommitted_ram_mb': uncommitted_ram_mb,
        'uncommitted_disk_mb': uncommitted_disk_mb,
        'effective_free_ram_mb': effective_free_ram_mb,
        'effective_free_disk_mb': effective_free_disk_mb,
        'ram_headroom_mb': ram_headroom_mb,
        'disk_headroom_mb': disk_headroom_mb,
        'used_vcpus': used_vcpus,
        'max_total_vcpus': max_total_vcpus,
    }


def _unescape_vbox_quoted(value):
    out = []
    i = 0
    n = len(value)
    while i < n:
        ch = value[i]
        if ch == '\\' and i + 1 < n and value[i + 1] in ('\\', '"'):
            out.append(value[i + 1])
            i += 2
        else:
            out.append(ch)
            i += 1
    return ''.join(out)


def parse_vbox_machinereadable(raw):
    """Parse both quoted (with VBox backslash escaping) and unquoted numeric VBoxManage fields."""
    result = {}
    for line in (raw or '').splitlines():
        line = line.rstrip('\r')
        if '=' not in line:
            continue
        key, val = line.split('=', 1)
        if len(key) >= 2 and key[0] == '"' and key[-1] == '"':
            key = _unescape_vbox_quoted(key[1:-1])
        if len(val) >= 2 and val[0] == '"' and val[-1] == '"':
            val = _unescape_vbox_quoted(val[1:-1])
        result[key] = val
    return result


def parse_vbox_vm_list(raw):
    """Parse `VBoxManage list vms` or `list runningvms` output into [(name, uuid)]."""
    items = []
    for line in (raw or '').splitlines():
        match = re.match(r'^"(.+)"\s+\{([0-9a-fA-F-]+)\}\r?$', line.strip())
        if match:
            items.append((match.group(1), normalize_uuid(match.group(2))))
    return items


def discover_nat_and_ssh_rules(info):
    """Return (nat_slot, ssh_rule_names) from machinereadable showvminfo dict."""
    nat_slot = None
    for slot in range(1, 9):
        if info.get(f'nic{slot}', '').lower() == 'nat':
            nat_slot = slot
            break
    if nat_slot is None:
        nat_slot = 1
    rules = []
    for key, val in info.items():
        if key.startswith('Forwarding('):
            parts = val.split(',')
            if len(parts) >= 6:
                name, guest_port = parts[0], parts[5]
                if name.lower() == 'ssh' or guest_port == '22':
                    rules.append(name)
    return nat_slot, rules


def derive_ephemeral_base_folder(vbox_runner, template_vm, configured_base=None):
    if configured_base:
        return str(configured_base).rstrip('\\/')
    raw = vbox_runner('showvminfo', template_vm, '--machinereadable', timeout=30)
    info = parse_vbox_machinereadable(raw)
    cfg = info.get('CfgFile', '')
    # Example: D:\VirtualBox\VMs\Example-Build-VM\Example-Build-VM.vbox
    # Parent of VM dir is D:\VirtualBox\VMs -> append \azookey-ephemeral
    if '\\' in cfg:
        parts = cfg.rstrip('\\').split('\\')
        if len(parts) >= 3:
            return '\\'.join(parts[:-2]) + '\\azookey-ephemeral'
    if '/' in cfg:
        parent = Path(cfg).parent.parent
        return str(parent / 'azookey-ephemeral')
    return None


def make_vbox_runner(vbox_exe, lock_root, logger=None, error_cls=RuntimeError):
    def run_vbox(*args, timeout=30, check=True):
        argv = [vbox_exe, *args]
        with vbox_ctl_lock(lock_root):
            try:
                proc = subprocess.run(
                    argv, stdin=subprocess.DEVNULL, capture_output=True,
                    text=True, encoding='utf-8', errors='replace', timeout=timeout,
                )
            except subprocess.TimeoutExpired as error:
                if logger:
                    logger(argv, None, f'timeout after {timeout}s')
                raise error_cls(f'VBoxManage {args[0]} timed out after {timeout}s', 'blocked', uncertain=True) from error
        if logger:
            logger(argv, proc.returncode, proc.stdout + proc.stderr)
        if check and proc.returncode != 0:
            raise error_cls(
                f'VBoxManage exited {proc.returncode}: {(proc.stderr or proc.stdout).strip()[:250]}',
                'failed',
            )
        return proc.stdout
    return run_vbox


def is_vm_not_found(error_message):
    msg = str(error_message or '').lower()
    return ('could not find a registered machine' in msg or
            'vbox_e_object_not_found' in msg)


def create_and_configure_clone(vbox_runner, lease, clone_timeout=180, error_cls=RuntimeError):
    """Create a linked clone with preallocated UUID, discard saved state if present, configure RAM/CPU/NAT."""
    template_vm = lease['template_vm']
    snapshot = lease['snapshot']
    clone_uuid = lease['clone_uuid']
    clone_name = lease['clone_name']
    base_folder = lease['base_folder']
    memory_mb = int(lease['memory_mb'])
    cpus = int(lease['cpus'])
    port = int(lease['port'])

    # Validate template snapshot exists before cloning.
    vbox_runner('snapshot', template_vm, 'showvminfo', snapshot, timeout=30)

    clone_args = [
        'clonevm', template_vm,
        '--snapshot', snapshot,
        '--mode', 'machine',
        '--options', 'link',
        '--uuid', clone_uuid,
        '--name', clone_name,
        '--register',
    ]
    if base_folder:
        clone_args.extend(['--basefolder', base_folder])
    vbox_runner(*clone_args, timeout=clone_timeout)

    raw = vbox_runner('showvminfo', clone_uuid, '--machinereadable', timeout=30)
    info = parse_vbox_machinereadable(raw)
    if normalize_uuid(info.get('UUID')) != normalize_uuid(clone_uuid):
        raise error_cls(f'Clone UUID mismatch: expected {clone_uuid}, got {info.get("UUID")}', 'failed')

    # Must be powered off before modifyvm (saved-state templates may yield a saved clone).
    if info.get('VMState') == 'saved':
        vbox_runner('discardstate', clone_uuid, timeout=60)
        raw = vbox_runner('showvminfo', clone_uuid, '--machinereadable', timeout=30)
        info = parse_vbox_machinereadable(raw)
    if info.get('VMState') != 'poweroff':
        raise error_cls(f'Expected cloned VM in poweroff state before configuration, got {info.get("VMState")}', 'failed')

    nat_slot, old_rules = discover_nat_and_ssh_rules(info)
    for rule_name in old_rules:
        vbox_runner('modifyvm', clone_uuid, f'--natpf{nat_slot}', 'delete', rule_name, timeout=30)

    vbox_runner(
        'modifyvm', clone_uuid,
        '--memory', str(memory_mb),
        '--cpus', str(cpus),
        f'--natpf{nat_slot}', f'ssh,tcp,127.0.0.1,{port},,22',
        timeout=30,
    )

    # Verify final configuration before booting.
    after_raw = vbox_runner('showvminfo', clone_uuid, '--machinereadable', timeout=30)
    after = parse_vbox_machinereadable(after_raw)
    if after.get('VMState') != 'poweroff':
        raise error_cls(f'Configured clone not in poweroff state: {after.get("VMState")}', 'failed')
    if str(after.get('memory')) != str(memory_mb) or str(after.get('cpus')) != str(cpus):
        raise error_cls(
            f'Clone resource verification failed: memory={after.get("memory")}/{memory_mb} cpus={after.get("cpus")}/{cpus}',
            'failed',
        )
    expected_pf = f'ssh,tcp,127.0.0.1,{port},,22'
    if not any(v == expected_pf for k, v in after.items() if k.startswith('Forwarding(')):
        raise error_cls(f'Clone NAT port forwarding verification failed (expected {expected_pf})', 'failed')

    cfg_file = after.get('CfgFile')
    clone_dir_win = str(Path(cfg_file).parent) if cfg_file and '/' in cfg_file else (
        '\\'.join(cfg_file.split('\\')[:-1]) if cfg_file and '\\' in cfg_file else lease.get('clone_dir_win')
    )
    return {
        'clone_uuid': clone_uuid,
        'clone_name': clone_name,
        'clone_dir_win': clone_dir_win,
        'clone_dir_host': str(win_to_host_path(clone_dir_win)) if clone_dir_win and '\\' in clone_dir_win else clone_dir_win,
        'nat_slot': nat_slot,
        'port': port,
        'memory_mb': memory_mb,
        'cpus': cpus,
    }


def is_safe_ephemeral_dir(dir_path, clone_name, base_folder_host=None):
    """Ensure filesystem cleanup only ever touches a proven managed clone directory."""
    if not dir_path or not clone_name or not str(clone_name).startswith(EPHEMERAL_PREFIX):
        return False
    target = Path(dir_path).resolve()
    if target.name != clone_name:
        return False
    if base_folder_host:
        base = Path(base_folder_host).resolve()
        try:
            target.relative_to(base)
        except ValueError:
            return False
    return True


def destroy_clone(vbox_runner, lock_root, lease, graceful=False, shutdown_timeout=10,
                  delete_timeout=180, cleanup_retry_seconds=10.0, error_cls=RuntimeError):
    """Power off, unregister --delete, and independently confirm registration + disk reclamation."""
    clone_uuid = lease['clone_uuid']
    clone_name = lease['clone_name']
    lease_id = lease['lease_id']
    reaper_pid, reaper_start = process_identity()
    report = {
        'lease_id': lease_id,
        'clone_uuid': clone_uuid,
        'clone_name': clone_name,
        'task_status': 'running',
        'registered': None,
        'directory_exists': None,
    }

    with scheduler_lock(lock_root):
        data = load_ledger(lock_root)
        if lease_id in data['leases']:
            data['leases'][lease_id].update(
                state='deleting',
                reaper_pid=reaper_pid,
                reaper_starttime=reaper_start,
                updated_at=utc_now(),
            )
            save_ledger(lock_root, data)

    def query_state():
        try:
            raw = vbox_runner('showvminfo', clone_uuid, '--machinereadable', timeout=30)
            return parse_vbox_machinereadable(raw)
        except error_cls as err:
            if is_vm_not_found(err):
                return None
            raise

    try:
        info = query_state()
        if info is not None:
            state = info.get('VMState')
            if graceful and state == 'running':
                try:
                    vbox_runner('controlvm', clone_uuid, 'acpipowerbutton', timeout=20)
                    end = time.monotonic() + shutdown_timeout
                    while time.monotonic() < end:
                        cur = query_state()
                        if cur is None or cur.get('VMState') == 'poweroff':
                            info = cur
                            state = 'poweroff' if cur else None
                            break
                        time.sleep(1)
                except error_cls as err:
                    report['graceful_shutdown_error'] = str(err)
                    info = query_state()
                    state = info.get('VMState') if info else None

            if info is not None:
                if state == 'saved':
                    vbox_runner('discardstate', clone_uuid, timeout=60)
                elif state in ('running', 'paused'):
                    vbox_runner('controlvm', clone_uuid, 'poweroff', timeout=30)
                    # Briefly wait for poweroff transition to settle before unregistervm.
                    end = time.monotonic() + 20
                    while time.monotonic() < end:
                        cur = query_state()
                        if cur is None or cur.get('VMState') in ('poweroff', 'aborted'):
                            break
                        time.sleep(0.5)
                elif state not in ('poweroff', 'aborted', None):
                    raise error_cls(f'Cannot destroy clone in VMState={state}', 'blocked', uncertain=True)

                vbox_runner('unregistervm', clone_uuid, '--delete', timeout=delete_timeout)

        # Independently verify VirtualBox registration is gone.
        still_registered = query_state() is not None
        report['registered'] = still_registered

        # Independently verify managed directory is gone (retry once if only leftover logs remain).
        # Never treat an unresolved or unverified directory path as proven disk reclamation.
        clone_dir_host = lease.get('clone_dir_host')
        base_host = win_to_host_path(lease.get('base_folder')) if lease.get('base_folder') and '\\' in str(lease.get('base_folder')) else lease.get('base_folder')
        dir_verified_safe = is_safe_ephemeral_dir(clone_dir_host, clone_name, base_host)
        if not dir_verified_safe:
            dir_exists = None
            report['directory_exists'] = None
            report['dir_verification_error'] = f'Unverified managed clone directory: {clone_dir_host!r}'
        else:
            dir_exists = Path(clone_dir_host).exists()
            if not still_registered and dir_exists:
                # Windows VBoxHeadless hardening wrapper may hold Logs/VBoxHardening.log
                # briefly after unregistervm --delete returns; retry boundedly.
                cleanup_deadline = time.monotonic() + max(0.0, float(cleanup_retry_seconds))
                while True:
                    try:
                        shutil.rmtree(clone_dir_host)
                        report.pop('dir_cleanup_error', None)
                        break
                    except OSError as err:
                        report['dir_cleanup_error'] = str(err)
                        if not Path(clone_dir_host).exists() or time.monotonic() >= cleanup_deadline:
                            break
                        time.sleep(0.5)
                dir_exists = Path(clone_dir_host).exists()
            report['directory_exists'] = dir_exists

        # Clean up lease-scoped known_hosts file.
        kh = lease.get('known_hosts')
        if kh:
            try:
                Path(kh).unlink(missing_ok=True)
            except OSError:
                pass

        if still_registered or dir_exists is not False:
            raise error_cls(
                f'Clone reclamation incomplete: registered={still_registered} directory_exists={dir_exists}',
                'blocked',
                uncertain=True,
            )

        with scheduler_lock(lock_root):
            data = load_ledger(lock_root)
            data['leases'].pop(lease_id, None)
            save_ledger(lock_root, data)
        # Clean up clone lock file best-effort.
        try:
            (Path(lock_root) / (vm_hash(normalize_uuid(clone_uuid) or clone_uuid) + '.lock')).unlink(missing_ok=True)
        except OSError:
            pass
        report['task_status'] = 'succeeded'
        return report
    except BaseException as error:
        report['task_status'] = 'failed'
        report['error'] = str(error)
        with scheduler_lock(lock_root):
            data = load_ledger(lock_root)
            if lease_id in data['leases']:
                data['leases'][lease_id].update(
                    state='orphaned',
                    reaper_pid=None,
                    reaper_starttime=None,
                    last_error=str(error),
                    updated_at=utc_now(),
                )
                save_ledger(lock_root, data)
        raise


def collect_garbage(vbox_runner, lock_root, include_sessions=False, target_lease_id=None,
                    target_workspace=None, delete_timeout=180, error_cls=RuntimeError):
    """Reap dead non-session leases and orphaned clones; report untracked prefix VMs without deleting them.

    Acquires each clone lock and revalidates eligibility BEFORE mutating its ledger state,
    preventing a temporary visibility gap during concurrent session admission.
    """
    if target_lease_id is not None and not str(target_lease_id).strip():
        raise error_cls('target_lease_id must be non-empty when specified', 'failed')
    if target_workspace is not None and not str(target_workspace).strip():
        raise error_cls('target_workspace must be non-empty when specified', 'failed')

    reaped = []
    failed = []
    skipped = []
    my_pid, my_start = process_identity()

    def is_eligible(lease):
        state = lease.get('state')
        owner_alive = is_process_alive(lease.get('pid'), lease.get('pid_starttime'))
        reaper_alive = is_process_alive(lease.get('reaper_pid'), lease.get('reaper_starttime'))
        if state == 'orphaned' and not reaper_alive:
            return True, owner_alive
        if state == 'deleting' and not reaper_alive:
            return True, owner_alive
        if state in ('creating', 'active') and not owner_alive:
            return True, owner_alive
        if state == 'session' and include_sessions:
            return True, owner_alive
        return False, owner_alive

    # Snapshot candidate lease IDs read-only without mutating their ledger state yet.
    candidate_ids = []
    with scheduler_lock(lock_root):
        data = load_ledger(lock_root)
        if prune_dead_exclusive_waiters(data):
            save_ledger(lock_root, data)
        for lease_id, lease in list(data['leases'].items()):
            if target_lease_id is not None and lease_id != target_lease_id:
                continue
            if target_workspace is not None and lease.get('workspace') != target_workspace:
                continue
            eligible, owner_alive = is_eligible(lease)
            if eligible:
                candidate_ids.append((lease_id, lease.get('clone_uuid')))
            else:
                skipped.append({'lease_id': lease_id, 'state': lease.get('state'), 'owner_alive': owner_alive})

    for lease_id, clone_uuid in candidate_ids:
        clone_lock = try_acquire_clone_lock(lock_root, clone_uuid)
        if clone_lock is None:
            skipped.append({'lease_id': lease_id, 'reason': 'clone lock busy'})
            continue
        try:
            # Revalidate under scheduler_lock while holding clone_lock before transitioning to deleting.
            lease = None
            with scheduler_lock(lock_root):
                data = load_ledger(lock_root)
                current = data['leases'].get(lease_id)
                if current is None:
                    continue
                if normalize_uuid(current.get('clone_uuid')) != normalize_uuid(clone_uuid):
                    continue
                eligible, owner_alive = is_eligible(current)
                if not eligible:
                    skipped.append({'lease_id': lease_id, 'state': current.get('state'), 'owner_alive': owner_alive})
                    continue
                current['state'] = 'deleting'
                current['reaper_pid'] = my_pid
                current['reaper_starttime'] = my_start
                current['updated_at'] = utc_now()
                lease = dict(current)
                save_ledger(lock_root, data)

            try:
                report = destroy_clone(
                    vbox_runner, lock_root, lease, graceful=False,
                    delete_timeout=delete_timeout, error_cls=error_cls,
                )
                reaped.append(report)
            except Exception as err:
                failed.append({'lease_id': lease_id, 'clone_uuid': lease['clone_uuid'], 'error': str(err)})
        finally:
            release_lock_handles([clone_lock])

    # Report (never auto-delete) untracked VMs matching the ephemeral prefix.
    untracked = []
    try:
        all_vms = parse_vbox_vm_list(vbox_runner('list', 'vms', timeout=30))
        with scheduler_lock(lock_root):
            tracked_uuids = {normalize_uuid(l.get('clone_uuid')) for l in load_ledger(lock_root)['leases'].values()}
        for name, uid in all_vms:
            if name.startswith(EPHEMERAL_PREFIX) and uid not in tracked_uuids:
                untracked.append({'name': name, 'uuid': uid})
    except Exception as err:
        untracked.append({'probe_error': str(err)})

    return {
        'reaped': reaped,
        'failed': failed,
        'skipped': skipped,
        'untracked_ephemeral_vms': untracked,
    }


def list_unmanaged_running_vms(vbox_runner, tracked_clone_uuids):
    running = parse_vbox_vm_list(vbox_runner('list', 'runningvms', timeout=30))
    tracked = {normalize_uuid(u) for u in tracked_clone_uuids if u}
    return [{'name': name, 'uuid': uid} for name, uid in running if uid not in tracked]


def find_workspace_session(lock_root, workspace, template_uuid):
    target_tpl = normalize_uuid(template_uuid)
    with scheduler_lock(lock_root):
        data = load_ledger(lock_root)
        matches = [
            dict(lease) for lease in data['leases'].values()
            if lease.get('state') == 'session'
            and lease.get('workspace') == workspace
            and normalize_uuid(lease.get('template_vm')) == target_tpl
        ]
    return matches


def find_profile_sessions(lock_root, template_uuid):
    target_tpl = normalize_uuid(template_uuid)
    with scheduler_lock(lock_root):
        data = load_ledger(lock_root)
        return [
            dict(lease) for lease in data['leases'].values()
            if lease.get('state') == 'session'
            and normalize_uuid(lease.get('template_vm')) == target_tpl
        ]


def admit_ephemeral_lease(
    lock_root,
    vbox_runner,
    profile_name,
    profile,
    settings,
    all_template_uuids,
    static_ports,
    workspace,
    mode,
    exclusive_reason,
    base_folder,
    wait_timeout,
    for_session=False,
    host_probe_fn=probe_host_resources,
    error_cls=RuntimeError,
):
    """Admit a new ephemeral linked-clone lease with writer-preferred exclusivity and resource budgets.

    Returns (lease_dict, template_lock_handles, clone_lock_handle, budget_snapshot).
    Caller MUST release template_lock_handles and clone_lock_handle and destroy/release lease.
    """
    my_pid, my_start = process_identity()
    waiter_id = uuid.uuid4().hex[:12] if mode == 'exclusive' else None
    template_uuid = normalize_uuid(profile['vm']) or profile['vm']
    deadline = time.monotonic() + wait_timeout
    last_reasons = []
    gen_retries = 0

    if mode == 'exclusive':
        with scheduler_lock(lock_root):
            data = load_ledger(lock_root)
            prune_dead_exclusive_waiters(data)
            data['exclusive_queue'].append({
                'waiter_id': waiter_id,
                'pid': my_pid,
                'pid_starttime': my_start,
                'workspace': workspace,
                'profile': profile_name,
                'reason': exclusive_reason,
                'created_at': utc_now(),
            })
            save_ledger(lock_root, data)

    try:
        while True:
            # Step 1: Reap any dead non-session leases before evaluating budgets.
            collect_garbage(
                vbox_runner, lock_root, include_sessions=False,
                delete_timeout=settings['delete_timeout'], error_cls=error_cls,
            )

            # Step 2: Snapshot generation & queue/lease eligibility under scheduler_lock.
            with scheduler_lock(lock_root):
                data = load_ledger(lock_root)
                if prune_dead_exclusive_waiters(data):
                    save_ledger(lock_root, data)
                gen_before = int(data.get('generation', 0))
                leases = data.get('leases', {})
                queue = data.get('exclusive_queue', [])

                blocked_reasons = []
                if mode == 'exclusive':
                    if not queue or queue[0].get('waiter_id') != waiter_id:
                        blocked_reasons.append('waiting behind earlier exclusive requester')
                    if leases:
                        blocked_reasons.append(f'waiting for {len(leases)} active/session/orphaned lease(s) to clear')
                else:
                    if queue:
                        blocked_reasons.append(f'waiting for queued exclusive requester ({queue[0].get("reason")})')
                    if any(l.get('mode') == 'exclusive' for l in leases.values()):
                        blocked_reasons.append('waiting for active exclusive VM run')
                tracked_uuids = [l.get('clone_uuid') for l in leases.values()]

            if not blocked_reasons:
                # Step 3: Probe host resources (and unmanaged running VMs if exclusive) outside scheduler_lock.
                probe = host_probe_fn(profile['vbox'], base_folder, error_cls=error_cls)
                if mode == 'exclusive':
                    unmanaged = list_unmanaged_running_vms(vbox_runner, tracked_uuids)
                    if unmanaged:
                        names = ', '.join(item['name'] for item in unmanaged)
                        blocked_reasons.append(f'waiting for unmanaged running VM(s): {names}')

            if not blocked_reasons:
                # Step 4: Acquire template locks (sorted, non-blocking) BEFORE scheduler_lock.
                lock_targets = all_template_uuids if mode == 'exclusive' else [template_uuid]
                tpl_handles = try_acquire_template_locks(lock_root, lock_targets, exclusive=(mode == 'exclusive'))
                if tpl_handles is None:
                    blocked_reasons.append('template VM lock busy (legacy controller or maintenance active)')
                else:
                    try:
                        with scheduler_lock(lock_root):
                            data = load_ledger(lock_root)
                            prune_dead_exclusive_waiters(data)
                            if int(data.get('generation', 0)) != gen_before:
                                # Concurrent state transition invalidated our host probe; retry boundedly.
                                release_lock_handles(tpl_handles)
                                tpl_handles = None
                                gen_retries += 1
                                if gen_retries <= 5 and time.monotonic() < deadline:
                                    continue
                                blocked_reasons.append('concurrent scheduler state changed during probe')
                            elif for_session and any(
                                l.get('state') in ('creating', 'active', 'session', 'deleting')
                                and (l.get('state') == 'session' or l.get('session_intent'))
                                and l.get('workspace') == workspace
                                and normalize_uuid(l.get('template_vm')) == template_uuid
                                for l in data['leases'].values()
                            ):
                                raise error_cls(
                                    'A persistent VM session is already open or starting for this workspace and profile; '
                                    'continue it or run handoff/reset before opening another',
                                    'blocked',
                                )
                            else:
                                # Recheck target template reservations AND host-wide sibling maintenance reservations.
                                pending_hit = template_pending_blocks(lock_root, lock_targets)
                                sibling_targets = [
                                    u for u in all_template_uuids
                                    if normalize_uuid(u) != template_uuid
                                ]
                                sibling_maint_hit = (
                                    template_pending_blocks(lock_root, sibling_targets, maintenance_only=True)
                                    if pending_hit is None and sibling_targets else None
                                )
                                if pending_hit is not None:
                                    blocked_reasons.append(
                                        f'template reservation active: {pending_hit.get("reservation")}'
                                    )
                                elif sibling_maint_hit is not None:
                                    blocked_reasons.append(
                                        f'host-wide template maintenance active: {sibling_maint_hit.get("reservation")}'
                                    )
                                elif mode == 'exclusive' and data['leases']:
                                    blocked_reasons.append('leases changed before exclusive promotion')
                                elif mode == 'shared' and (data['exclusive_queue'] or any(l.get('mode') == 'exclusive' for l in data['leases'].values())):
                                    blocked_reasons.append('exclusive requester entered queue')
                                else:
                                    budget = evaluate_budget(
                                        probe, data,
                                        req_memory_mb=settings['memory_mb'],
                                        req_cpus=settings['cpus'],
                                        req_disk_mb=settings['estimated_disk_mb'],
                                        min_free_ram_mb=settings['min_free_ram_mb'],
                                        min_free_disk_mb=settings['min_free_disk_mb'],
                                        max_total_vcpus=settings['max_total_vcpus'],
                                        port_range=settings['port_range'],
                                        static_ports=static_ports,
                                        host=profile['host'],
                                    )
                                    if not budget['admitted']:
                                        blocked_reasons.extend(budget['reasons'])
                                    else:
                                        lease_id = uuid.uuid4().hex[:12]
                                        clone_uuid = str(uuid.uuid4())
                                        safe_profile = re.sub(r'[^A-Za-z0-9_-]', '-', profile_name)[:16]
                                        clone_name = f'{EPHEMERAL_PREFIX}{safe_profile}-{lease_id[:8]}'
                                        clone_dir_win = (base_folder.rstrip('\\/') + '\\' + clone_name) if base_folder and '\\' in base_folder else (
                                            str(Path(base_folder) / clone_name) if base_folder else None
                                        )
                                        clone_dir_host = (
                                            str(win_to_host_path(clone_dir_win))
                                            if clone_dir_win and '\\' in clone_dir_win else clone_dir_win
                                        )
                                        kh_dir = Path(lock_root) / 'known-hosts'
                                        kh_dir.mkdir(parents=True, exist_ok=True)
                                        known_hosts = str(kh_dir / f'{lease_id}.hosts')
                                        clone_lock = try_acquire_clone_lock(lock_root, clone_uuid)
                                        if clone_lock is None:
                                            blocked_reasons.append('unexpected clone lock collision')
                                        else:
                                            now = utc_now()
                                            lease = {
                                                'lease_id': lease_id,
                                                'profile': profile_name,
                                                'role': profile.get('role'),
                                                'template_vm': template_uuid,
                                                'snapshot': profile.get('snapshot'),
                                                'clone_uuid': clone_uuid,
                                                'clone_name': clone_name,
                                                'base_folder': base_folder,
                                                'clone_dir_win': clone_dir_win,
                                                'clone_dir_host': clone_dir_host,
                                                'port': budget['port'],
                                                'known_hosts': known_hosts,
                                                'memory_mb': settings['memory_mb'],
                                                'cpus': settings['cpus'],
                                                'estimated_disk_mb': settings['estimated_disk_mb'],
                                                'mode': mode,
                                                'exclusive_reason': exclusive_reason,
                                                'session_intent': bool(for_session),
                                                'state': 'creating',
                                                'pid': my_pid,
                                                'pid_starttime': my_start,
                                                'reaper_pid': None,
                                                'reaper_starttime': None,
                                                'workspace': workspace,
                                                'created_at': now,
                                                'updated_at': now,
                                                'last_error': None,
                                            }
                                            data['leases'][lease_id] = lease
                                            if waiter_id:
                                                data['exclusive_queue'] = [
                                                    w for w in data['exclusive_queue'] if w.get('waiter_id') != waiter_id
                                                ]
                                                waiter_id = None
                                            save_ledger(lock_root, data)
                                            return lease, tpl_handles, clone_lock, budget
                        if tpl_handles is not None:
                            release_lock_handles(tpl_handles)
                    except BaseException:
                        if tpl_handles is not None:
                            release_lock_handles(tpl_handles)
                        raise

            last_reasons = blocked_reasons
            if time.monotonic() >= deadline:
                raise error_cls(
                    f'VM admission timed out after {wait_timeout}s: {"; ".join(last_reasons)}',
                    'blocked',
                )
            time.sleep(min(DEFAULT_LIMITS['poll_interval'], max(0.1, deadline - time.monotonic())))
    finally:
        if waiter_id is not None:
            with scheduler_lock(lock_root):
                data = load_ledger(lock_root)
                new_queue = [w for w in data['exclusive_queue'] if w.get('waiter_id') != waiter_id]
                if len(new_queue) != len(data['exclusive_queue']):
                    data['exclusive_queue'] = new_queue
                    save_ledger(lock_root, data)


@contextlib.contextmanager
def exclusive_maintenance_gate(lock_root, vbox_runner, target_template_uuid, all_template_uuids,
                               workspace, profile_name, wait_timeout, allow_pending=True,
                               expected_reservation_bytes=None, reason='maintenance', error_cls=RuntimeError):
    """Writer-preferred host-wide exclusive gate for template maintenance or explicit --exclusive single-VM runs.

    Acquires all configured template locks in sorted order and yields the target reservation path.
    """
    my_pid, my_start = process_identity()
    waiter_id = uuid.uuid4().hex[:12]
    deadline = time.monotonic() + wait_timeout
    last_reasons = []
    target_norm = normalize_uuid(target_template_uuid) or str(target_template_uuid)
    lock_targets = sorted({normalize_uuid(u) or str(u) for u in [*all_template_uuids, target_norm] if u})
    other_targets = [u for u in lock_targets if u != target_norm]

    with scheduler_lock(lock_root):
        data = load_ledger(lock_root)
        prune_dead_exclusive_waiters(data)
        data['exclusive_queue'].append({
            'waiter_id': waiter_id,
            'pid': my_pid,
            'pid_starttime': my_start,
            'workspace': workspace,
            'profile': profile_name,
            'reason': reason,
            'created_at': utc_now(),
        })
        save_ledger(lock_root, data)

    held_locks = []
    try:
        while True:
            collect_garbage(vbox_runner, lock_root, include_sessions=False, error_cls=error_cls)
            with scheduler_lock(lock_root):
                data = load_ledger(lock_root)
                if prune_dead_exclusive_waiters(data):
                    save_ledger(lock_root, data)
                queue = data.get('exclusive_queue', [])
                leases = data.get('leases', {})
                reasons = []
                if not queue or queue[0].get('waiter_id') != waiter_id:
                    reasons.append('waiting behind earlier exclusive requester')
                if leases:
                    reasons.append(f'waiting for {len(leases)} active/session/orphaned lease(s)')
                tracked_uuids = [l.get('clone_uuid') for l in leases.values()]
            if not reasons:
                unmanaged = list_unmanaged_running_vms(vbox_runner, tracked_uuids)
                # Exempt a running target template ONLY if this workspace holds a verified maintenance reservation
                # OR if an explicitly authorized recovery matches the exact observed maintenance reservation.
                target_res_path = Path(lock_root) / (vm_hash(target_norm) + '.pending.json')
                authorized_maint_target = False
                if target_res_path.exists():
                    try:
                        raw_res = target_res_path.read_bytes()
                        tp = json.loads(raw_res.decode('utf-8'))
                        if tp.get('mode') == 'maintenance':
                            if tp.get('workspace') == workspace:
                                authorized_maint_target = True
                            elif expected_reservation_bytes is not None and raw_res == expected_reservation_bytes:
                                authorized_maint_target = True
                    except (OSError, ValueError):
                        authorized_maint_target = False
                unmanaged_blocking = [
                    x for x in unmanaged
                    if not (authorized_maint_target and normalize_uuid(x['uuid']) == target_norm)
                ]
                if unmanaged_blocking:
                    reasons.append('waiting for unmanaged running VM(s): ' + ', '.join(x['name'] for x in unmanaged_blocking))
            if not reasons:
                handles = try_acquire_template_locks(lock_root, lock_targets, exclusive=True)
                if handles is None:
                    reasons.append('template lock is busy')
                else:
                    pending_other = template_pending_blocks(lock_root, other_targets)
                    target_reservation = Path(lock_root) / (vm_hash(target_norm) + '.pending.json')
                    if pending_other is not None:
                        release_lock_handles(handles)
                        reasons.append(f'sibling template reservation active: {pending_other.get("reservation")}')
                    elif target_reservation.exists() and not allow_pending:
                        release_lock_handles(handles)
                        raise error_cls(
                            f'Unresolved guest operation: {target_reservation}. Run operation-status, inspect its evidence, '
                            'then resolve-operation --reason after confirming work has stopped.'
                        )
                    else:
                        held_locks = handles
                        break
            last_reasons = reasons
            if time.monotonic() >= deadline:
                raise error_cls(
                    f'Exclusive maintenance gate timed out after {wait_timeout}s: {"; ".join(last_reasons)}',
                    'blocked',
                )
            time.sleep(min(DEFAULT_LIMITS['poll_interval'], max(0.1, deadline - time.monotonic())))
        yield Path(lock_root) / (vm_hash(target_norm) + '.pending.json')
    finally:
        release_lock_handles(held_locks)
        with scheduler_lock(lock_root):
            data = load_ledger(lock_root)
            new_queue = [w for w in data['exclusive_queue'] if w.get('waiter_id') != waiter_id]
            if len(new_queue) != len(data['exclusive_queue']):
                data['exclusive_queue'] = new_queue
                save_ledger(lock_root, data)


def update_lease_state(lock_root, lease_id, **fields):
    with scheduler_lock(lock_root):
        data = load_ledger(lock_root)
        if lease_id in data['leases']:
            data['leases'][lease_id].update(**fields, updated_at=utc_now())
            save_ledger(lock_root, data)
            return dict(data['leases'][lease_id])
    return None
