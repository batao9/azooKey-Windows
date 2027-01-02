"""Behavioral and concurrency tests for scripts/vm_pool.py and ephemeral mode in scripts/vm.py."""
import contextlib
import fcntl
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location('vm', Path(__file__).with_name('vm.py'))
vm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vm)
vm_pool = vm.vm_pool


class VmPoolUnitTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.locks = self.root / '.cache/azookey-vm-locks'
        self.locks.mkdir(parents=True, exist_ok=True)
        self.key = self.root / 'id_test'
        self.key.write_text('fixture key')
        (self.root / 'rust-toolchain.toml').write_text('[toolchain]\nchannel = "1.90.0"\n')
        self.base_profile = {
            'vm': '11111111-2222-3333-4444-555555555555',
            'host': '127.0.0.1',
            'port': 2222,
            'user': 'guest',
            'key': str(self.key),
            'vbox': 'not-a-real-vbox',
            'role': 'build',
            'snapshot': 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
            'ephemeral': True,
            'memory_mb': 8192,
            'cpus': 4,
            'estimated_disk_mb': 18000,
            'min_free_ram_mb': 10240,
            'min_free_disk_mb': 25600,
            'max_total_vcpus': 12,
            'port_range': [2240, 2245],
            'ephemeral_base_folder': str(self.root / 'ephemeral-vms'),
        }

    def test_smbios_guest_uuid_matching_accepts_exact_and_endian_swapped(self):
        uid = '12345678-9abc-def0-1122-334455667788'
        swapped = '78563412-bc9a-f0de-1122-334455667788'
        self.assertTrue(vm_pool.guest_uuid_matches(uid, uid.upper()))
        self.assertTrue(vm_pool.guest_uuid_matches(uid, '{' + swapped + '}'))
        self.assertFalse(vm_pool.guest_uuid_matches(uid, '00000000-0000-0000-0000-000000000000'))
        self.assertFalse(vm_pool.guest_uuid_matches(uid, ''))

    def test_ready_rejects_mismatched_guest_uuid_immediately(self):
        profile = {**self.base_profile, 'expected_guest_uuid': '12345678-9abc-def0-1122-334455667788'}
        machine = vm.VM(profile, self.root / 'log')
        machine.capture = Mock(return_value=subprocess.CompletedProcess(
            ['ssh'], 0, stdout='VM_READY=aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\r\n'))
        machine.vbox = Mock()
        with self.assertRaisesRegex(vm.VmError, 'unexpected guest UUID'):
            machine.ready(seconds=30)
        machine.capture.assert_called_once()
        machine.vbox.assert_not_called()

    def test_ready_accepts_matching_guest_uuid(self):
        uid = '12345678-9abc-def0-1122-334455667788'
        profile = {**self.base_profile, 'expected_guest_uuid': uid}
        machine = vm.VM(profile, self.root / 'log')
        machine.capture = Mock(return_value=subprocess.CompletedProcess(
            ['ssh'], 0, stdout='VM_READY=78563412-BC9A-F0DE-1122-334455667788\r\n'))
        machine.vbox = Mock()
        machine.ready(seconds=30)
        machine.vbox.assert_not_called()

    def test_known_hosts_passed_consistently_to_ssh_and_scp(self):
        kh = str(self.root / 'lease.hosts')
        machine = vm.VM({**self.base_profile, 'known_hosts': kh}, self.root / 'log')
        ssh_argv = machine.ssh_args()
        self.assertIn(f'UserKnownHostsFile={kh}', ssh_argv)
        machine.run = Mock()
        machine.transfer(str(self.key), r'C:\Temp\f.bin')
        scp_argv = machine.run.call_args.args[0]
        self.assertIn(f'UserKnownHostsFile={kh}', scp_argv)

    def test_classify_exclusivity_mirrors_vm_test_ps1_case_insensitively(self):
        for flt in ('zenzBackendABEvaluation', 'ZENZMODELEVALUATION', 'rightContextEvaluation',
                    'englishDictionary', 'englishDictionaryPerformance', 'EnglishDictionaryExtra'):
            with self.subTest(flt=flt):
                args = vm.parser().parse_args(['--profile', 'build', 'test', 'feat', 'skip', flt])
                mode, reason, mandatory = vm_pool.classify_exclusivity('test', args)
                self.assertEqual(mode, 'exclusive')
                self.assertIn('auto-benchmark', reason)
                self.assertFalse(mandatory)

                args_par = vm.parser().parse_args(['--allow-parallel', '--profile', 'build', 'test', 'feat', 'skip', flt])
                mode2, _, _ = vm_pool.classify_exclusivity('test', args_par)
                self.assertEqual(mode2, 'shared')

        # Resource validation filter is NOT a benchmark in vm-test.ps1.
        args_val = vm.parser().parse_args([
            '--profile', 'build', 'test', 'feat', 'skip', 'englishDictionaryResourceValidationAndDefaults'
        ])
        mode_val, _, _ = vm_pool.classify_exclusivity('test', args_val)
        self.assertEqual(mode_val, 'shared')

        # Maintenance cannot be downgraded by --allow-parallel.
        args_maint = vm.parser().parse_args(['--allow-parallel', '--profile', 'build', 'prepare'])
        mode_m, reason_m, mandatory_m = vm_pool.classify_exclusivity('prepare', args_maint)
        self.assertEqual((mode_m, reason_m, mandatory_m), ('exclusive', 'maintenance', True))

    def test_budget_evaluation_accounts_for_reserves_credits_and_ports(self):
        probe = {
            'total_ram_mb': 65536,
            'free_ram_mb': 32000,
            'disk_free_mb': 100000,
            'listening_ports': {2240},
            'vbox_ws_mb_by_uuid': {
                'aaaaaaaa-0000-0000-0000-000000000001': 9000,  # exceeds reservation -> capped at 8192
                'ffffffff-0000-0000-0000-000000000099': 8000,  # unmanaged -> must NOT subsidize creating lease
            },
        }
        ledger = {
            'leases': {
                'l1': {
                    'clone_uuid': 'aaaaaaaa-0000-0000-0000-000000000001',
                    'state': 'active', 'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000, 'port': 2241,
                },
                'l2': {
                    'clone_uuid': 'aaaaaaaa-0000-0000-0000-000000000002',
                    'state': 'creating', 'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000, 'port': 2242,
                },
            }
        }
        with patch.object(vm_pool, 'local_port_is_free', return_value=True):
            b = vm_pool.evaluate_budget(
                probe, ledger,
                req_memory_mb=8192, req_cpus=4, req_disk_mb=18000,
                min_free_ram_mb=10240, min_free_disk_mb=25600, max_total_vcpus=12,
                port_range=[2240, 2245], static_ports=(2222, 2223),
            )
        # l1 is active with 9000MB ws -> credit capped at 8192 -> 0 uncommitted.
        # l2 is creating -> 8192 uncommitted -> effective free = 32000 - 8192 = 23808.
        # headroom = 23808 - 10240 = 13568 >= 8192 -> admitted!
        self.assertTrue(b['admitted'])
        self.assertEqual(b['uncommitted_ram_mb'], 8192)
        self.assertEqual(b['port'], 2243)  # 2240 listening, 2241/2242 leased

        # Requesting 16384MB exceeds 13568MB headroom -> denied.
        with patch.object(vm_pool, 'local_port_is_free', return_value=True):
            b2 = vm_pool.evaluate_budget(
                probe, ledger,
                req_memory_mb=16384, req_cpus=4, req_disk_mb=18000,
                min_free_ram_mb=10240, min_free_disk_mb=25600, max_total_vcpus=12,
                port_range=[2240, 2245],
            )
        self.assertFalse(b2['admitted'])
        self.assertTrue(any('RAM' in r for r in b2['reasons']))

        # Requesting 5 vCPUs with 8 used and cap 12 -> denied.
        with patch.object(vm_pool, 'local_port_is_free', return_value=True):
            b3 = vm_pool.evaluate_budget(
                probe, ledger,
                req_memory_mb=4096, req_cpus=5, req_disk_mb=5000,
                min_free_ram_mb=10240, min_free_disk_mb=25600, max_total_vcpus=12,
                port_range=[2240, 2245],
            )
        self.assertFalse(b3['admitted'])
        self.assertTrue(any('vCPU' in r for r in b3['reasons']))

    def test_create_clone_discards_saved_state_before_modifyvm_and_replaces_nat(self):
        clone_uuid = '99999999-8888-7777-6666-555555555555'
        calls = []
        show_responses = iter([
            # After clonevm: saved state with inherited NAT ssh rule on nic1
            f'UUID="{clone_uuid}"\nVMState="saved"\nnic1="nat"\nForwarding(0)="ssh,tcp,,2222,,22"\n',
            # After discardstate: poweroff
            f'UUID="{clone_uuid}"\nVMState="poweroff"\nnic1="nat"\nForwarding(0)="ssh,tcp,,2222,,22"\n',
            # After modifyvm: verified
            f'UUID="{clone_uuid}"\nVMState="poweroff"\nmemory="8192"\ncpus="4"\n'
            f'Forwarding(0)="ssh,tcp,127.0.0.1,2240,,22"\nCfgFile="{self.root / "ephemeral-vms/c/c.vbox"}"\n',
        ])

        def fake_vbox(*args, timeout=30, check=True):
            calls.append(args)
            if args[0] == 'showvminfo':
                return next(show_responses)
            return ''

        lease = {
            'template_vm': self.base_profile['vm'],
            'snapshot': self.base_profile['snapshot'],
            'clone_uuid': clone_uuid,
            'clone_name': 'azookey-eph-build-test1234',
            'base_folder': str(self.root / 'ephemeral-vms'),
            'memory_mb': 8192,
            'cpus': 4,
            'port': 2240,
        }
        info = vm_pool.create_and_configure_clone(fake_vbox, lease, error_cls=vm.VmError)
        self.assertEqual(info['port'], 2240)
        ops = [c[0] for c in calls]
        self.assertLess(ops.index('discardstate'), ops.index('modifyvm'))
        self.assertIn(('modifyvm', clone_uuid, '--natpf1', 'delete', 'ssh'), calls)
        self.assertIn(('modifyvm', clone_uuid, '--memory', '8192', '--cpus', '4', '--natpf1', 'ssh,tcp,127.0.0.1,2240,,22'), calls)

    def test_destroy_clone_verifies_unregistration_and_directory_removal(self):
        clone_uuid = '99999999-1111-2222-3333-444444444444'
        clone_name = 'azookey-eph-build-deadbeef'
        base_dir = self.root / 'ephemeral-vms'
        clone_dir = base_dir / clone_name
        clone_dir.mkdir(parents=True)
        (clone_dir / 'leftover.log').write_text('log')
        kh = self.locks / 'kh.hosts'
        kh.write_text('host key')
        lease = {
            'lease_id': 'lease1', 'clone_uuid': clone_uuid, 'clone_name': clone_name,
            'base_folder': str(base_dir), 'clone_dir_host': str(clone_dir), 'known_hosts': str(kh),
            'state': 'active', 'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000, 'port': 2240,
        }
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['lease1'] = dict(lease)
            vm_pool.save_ledger(self.locks, data)

        state_seq = iter([
            f'VMState="running"\nUUID="{clone_uuid}"\n',
            f'VMState="poweroff"\nUUID="{clone_uuid}"\n',
            vm.VmError('Could not find a registered machine', 'failed'),
        ])
        calls = []

        def fake_vbox(*args, timeout=30, check=True):
            calls.append(args)
            if args[0] == 'showvminfo':
                nxt = next(state_seq)
                if isinstance(nxt, Exception):
                    raise nxt
                return nxt
            return ''

        report = vm_pool.destroy_clone(fake_vbox, self.locks, lease, graceful=False, error_cls=vm.VmError)
        self.assertEqual(report['task_status'], 'succeeded')
        self.assertFalse(report['registered'])
        self.assertFalse(report['directory_exists'])
        self.assertFalse(clone_dir.exists())
        self.assertFalse(kh.exists())
        self.assertIn(('unregistervm', clone_uuid, '--delete'), calls)
        self.assertEqual(vm_pool.load_ledger(self.locks)['leases'], {})

    def test_destroy_clone_marks_orphaned_when_unregister_fails(self):
        clone_uuid = '99999999-1111-2222-3333-555555555555'
        lease = {
            'lease_id': 'lease-fail', 'clone_uuid': clone_uuid, 'clone_name': 'azookey-eph-build-fail0001',
            'state': 'active', 'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000, 'port': 2240,
        }
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['lease-fail'] = dict(lease)
            vm_pool.save_ledger(self.locks, data)

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'showvminfo':
                return f'VMState="poweroff"\nUUID="{clone_uuid}"\n'
            if args[0] == 'unregistervm':
                raise vm.VmError('VBox locked file handle', 'failed')
            return ''

        with self.assertRaisesRegex(vm.VmError, 'locked file handle'):
            vm_pool.destroy_clone(fake_vbox, self.locks, lease, error_cls=vm.VmError)
        stored = vm_pool.load_ledger(self.locks)['leases']['lease-fail']
        self.assertEqual(stored['state'], 'orphaned')
        self.assertIn('locked file handle', stored['last_error'])

    def test_gc_reaps_dead_non_session_preserves_session_and_never_deletes_untracked_prefix(self):
        dead_uuid = '11111111-aaaa-bbbb-cccc-000000000001'
        sess_uuid = '11111111-aaaa-bbbb-cccc-000000000002'
        untracked_uuid = '11111111-aaaa-bbbb-cccc-000000000003'
        base_dir = self.root / 'ephemeral-vms'
        dead_dir = base_dir / 'azookey-eph-build-dead0001'
        dead_dir.mkdir(parents=True)
        my_pid, my_start = vm_pool.process_identity()
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['dead1'] = {
                'lease_id': 'dead1', 'clone_uuid': dead_uuid, 'clone_name': 'azookey-eph-build-dead0001',
                'base_folder': str(base_dir), 'clone_dir_host': str(dead_dir),
                'state': 'active', 'pid': 99999999, 'pid_starttime': '1', 'workspace': '/w1',
            }
            data['leases']['sess1'] = {
                'lease_id': 'sess1', 'clone_uuid': sess_uuid, 'clone_name': 'azookey-eph-manual-sess0001',
                'state': 'session', 'pid': my_pid, 'pid_starttime': my_start, 'workspace': '/w2',
            }
            vm_pool.save_ledger(self.locks, data)

        unregistered = []

        def fake_vbox(*args, timeout=30, check=True):
            if args == ('list', 'vms'):
                return (f'"azookey-eph-manual-sess0001" {{{sess_uuid}}}\n'
                        f'"azookey-eph-build-untracked" {{{untracked_uuid}}}\n')
            if args[0] == 'showvminfo':
                if args[1] in unregistered:
                    raise vm.VmError('Could not find a registered machine', 'failed')
                return f'VMState="poweroff"\nUUID="{args[1]}"\n'
            if args[0] == 'unregistervm':
                unregistered.append(args[1])
                return ''
            return ''

        report = vm_pool.collect_garbage(fake_vbox, self.locks, include_sessions=False, error_cls=vm.VmError)
        self.assertEqual([r['clone_uuid'] for r in report['reaped']], [dead_uuid])
        self.assertEqual(unregistered, [dead_uuid])
        self.assertIn('sess1', vm_pool.load_ledger(self.locks)['leases'])
        self.assertEqual(report['untracked_ephemeral_vms'], [
            {'name': 'azookey-eph-build-untracked', 'uuid': untracked_uuid}
        ])

    def test_template_lock_bridge_shared_vs_legacy_exclusive_across_subprocesses(self):
        tpl_uuid = self.base_profile['vm']
        # Subprocess holds legacy LOCK_EX on template UUID lock file.
        ready_file = self.root / 'locked.flag'
        release_file = self.root / 'release.flag'
        holder = subprocess.Popen([
            sys.executable, '-c',
            (
                'import fcntl, hashlib, pathlib, time\n'
                f'p = pathlib.Path({str(self.locks)!r}) / (hashlib.sha256({tpl_uuid!r}.encode()).hexdigest() + ".lock")\n'
                'f = p.open("a+")\n'
                'fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)\n'
                f'pathlib.Path({str(ready_file)!r}).write_text("1")\n'
                f'while not pathlib.Path({str(release_file)!r}).exists(): time.sleep(0.02)\n'
            )
        ])
        try:
            for _ in range(100):
                if ready_file.exists():
                    break
                time.sleep(0.02)
            self.assertTrue(ready_file.exists())
            # New shared clone lock MUST conflict with legacy LOCK_EX.
            self.assertIsNone(vm_pool.try_acquire_template_locks(self.locks, [tpl_uuid], exclusive=False))
            release_file.write_text('go')
            holder.wait(timeout=5)
            # After legacy releases, two shared locks CAN coexist.
            h1 = vm_pool.try_acquire_template_locks(self.locks, [tpl_uuid], exclusive=False)
            h2 = vm_pool.try_acquire_template_locks(self.locks, [tpl_uuid], exclusive=False)
            self.assertIsNotNone(h1)
            self.assertIsNotNone(h2)
            # Exclusive lock conflicts while shared is held.
            self.assertIsNone(vm_pool.try_acquire_template_locks(self.locks, [tpl_uuid], exclusive=True))
            vm_pool.release_lock_handles(h1)
            vm_pool.release_lock_handles(h2)
            h_ex = vm_pool.try_acquire_template_locks(self.locks, [tpl_uuid], exclusive=True)
            self.assertIsNotNone(h_ex)
            vm_pool.release_lock_handles(h_ex)
        finally:
            release_file.write_text('go')
            holder.wait(timeout=5)

    def test_writer_preferred_exclusive_queue_blocks_new_shared_admissions(self):
        my_pid, my_start = vm_pool.process_identity()
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['exclusive_queue'].append({
                'waiter_id': 'w-live', 'pid': my_pid, 'pid_starttime': my_start,
                'workspace': '/bench', 'reason': 'auto-benchmark:zenzBackendABEvaluation',
            })
            vm_pool.save_ledger(self.locks, data)

        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })
        fake_vbox = Mock(return_value='')
        with self.assertRaisesRegex(vm.VmError, 'queued exclusive requester'):
            vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace=str(self.root), mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=fake_probe, error_cls=vm.VmError,
            )

    def test_exclusive_admission_blocks_on_unmanaged_running_vm(self):
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })

        def fake_vbox(*args, timeout=30, check=True):
            if args == ('list', 'runningvms'):
                return '"Legacy-VM" {aaaaaaaa-1111-2222-3333-444444444444}\n'
            return ''

        with self.assertRaisesRegex(vm.VmError, 'unmanaged running VM'):
            vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace=str(self.root), mode='exclusive', exclusive_reason='explicit',
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=fake_probe, error_cls=vm.VmError,
            )
        # Exclusive waiter must be cleaned from queue on timeout/failure.
        self.assertEqual(vm_pool.load_ledger(self.locks)['exclusive_queue'], [])

    def test_ephemeral_cli_session_continuation_bypasses_writer_queue_and_rejects_exclusive_upgrade(self):
        my_pid, my_start = vm_pool.process_identity()
        clone_uuid = '77777777-1111-2222-3333-444444444444'
        tpl_uuid = self.base_profile['vm']
        manual_profile = {**self.base_profile, 'role': 'manual'}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'manual': manual_profile}}))

        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['s1'] = {
                'lease_id': 's1', 'profile': 'manual', 'role': 'manual',
                'template_vm': tpl_uuid, 'snapshot': manual_profile['snapshot'],
                'clone_uuid': clone_uuid, 'clone_name': 'azookey-eph-manual-s1',
                'base_folder': str(self.root / 'ephemeral-vms'),
                'clone_dir_host': str(self.root / 'ephemeral-vms/azookey-eph-manual-s1'),
                'port': 2260, 'known_hosts': str(self.locks / 's1.hosts'),
                'memory_mb': 6144, 'cpus': 3, 'estimated_disk_mb': 5000,
                'mode': 'shared', 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': str(self.root),
            }
            # Another live exclusive waiter is queued.
            data['exclusive_queue'].append({
                'waiter_id': 'w1', 'pid': my_pid, 'pid_starttime': my_start,
                'workspace': '/other', 'reason': 'explicit',
            })
            vm_pool.save_ledger(self.locks, data)

        # 1. Explicit --exclusive against existing shared session is rejected cleanly.
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', '--exclusive', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        self.assertIn('Cannot run --exclusive against an existing shared session', json.loads(out.getvalue())['error'])

        # 2. Normal owner continuation (`doctor` and `handoff`) succeeds despite queued writer.
        out2 = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': clone_uuid}), \
                patch.object(vm.VM, 'guest', return_value={'rust_ready': True}), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'doctor']), \
                contextlib.redirect_stdout(out2):
            code2 = vm.main()
        self.assertEqual(code2, 0)
        res2 = json.loads(out2.getvalue())
        self.assertEqual(res2['scheduling']['reason'], 'session-continuation')
        self.assertIn('s1', vm_pool.load_ledger(self.locks)['leases'])

        # 3. `handoff` records identity and destroys clone cleanly.
        out3 = io.StringIO()
        reclaim_result = {'lease_id': 's1', 'task_status': 'succeeded', 'registered': False, 'directory_exists': False}
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': clone_uuid}), \
                patch.object(vm.VM, 'guest', return_value={'installed': {'version': '1.0'}}), \
                patch.object(vm_pool, 'destroy_clone', return_value=reclaim_result) as destroy_mock, \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'handoff']), \
                contextlib.redirect_stdout(out3):
            code3 = vm.main()
        self.assertEqual(code3, 0)
        destroy_mock.assert_called_once()
        res3 = json.loads(out3.getvalue())
        self.assertEqual(res3['after']['VMState'], 'destroyed')

    def test_foreign_session_discard_requires_lease_id_when_ambiguous(self):
        my_pid, my_start = vm_pool.process_identity()
        tpl_uuid = self.base_profile['vm']
        manual_profile = {**self.base_profile, 'role': 'manual'}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'manual': manual_profile}}))

        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            for lid, ws in (('l-a', '/other-a'), ('l-b', '/other-b')):
                data['leases'][lid] = {
                    'lease_id': lid, 'profile': 'manual', 'role': 'manual',
                    'template_vm': tpl_uuid, 'clone_uuid': f'88888888-1111-2222-3333-44444444444{lid[-1]}',
                    'clone_name': f'azookey-eph-manual-{lid}', 'port': 2260, 'state': 'session',
                    'pid': my_pid, 'pid_starttime': my_start, 'workspace': ws,
                }
            vm_pool.save_ledger(self.locks, data)

        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'reset', '--discard-session']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        self.assertIn('specify --lease-id', json.loads(out.getvalue())['error'])

        # Providing --lease-id succeeds and targets only that session.
        out2 = io.StringIO()
        reclaim_result = {'lease_id': 'l-a', 'task_status': 'succeeded', 'registered': False, 'directory_exists': False}
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'destroy_clone', return_value=reclaim_result) as destroy_mock, \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'reset', '--discard-session', '--lease-id', 'l-a']), \
                contextlib.redirect_stdout(out2):
            code2 = vm.main()
        self.assertEqual(code2, 0)
        self.assertEqual(destroy_mock.call_args.args[2]['lease_id'], 'l-a')

    def test_ephemeral_run_failure_still_reclaims_clone_and_preserves_original_error(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile}}))
        lease = {
            'lease_id': 'failrun', 'profile': 'build', 'role': 'build',
            'template_vm': self.base_profile['vm'], 'snapshot': self.base_profile['snapshot'],
            'clone_uuid': '66666666-1111-2222-3333-444444444444', 'clone_name': 'azookey-eph-build-failrun',
            'base_folder': str(self.root / 'ephemeral-vms'), 'clone_dir_win': str(self.root / 'ephemeral-vms/c'),
            'clone_dir_host': str(self.root / 'ephemeral-vms/c'), 'port': 2240,
            'known_hosts': str(self.locks / 'failrun.hosts'),
            'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000, 'mode': 'shared', 'state': 'creating',
        }
        reclaim = {'lease_id': 'failrun', 'task_status': 'succeeded', 'registered': False, 'directory_exists': False}
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'derive_ephemeral_base_folder', return_value=str(self.root / 'ephemeral-vms')), \
                patch.object(vm_pool, 'admit_ephemeral_lease', return_value=(lease, [], Mock(), {'admitted': True})), \
                patch.object(vm_pool, 'create_and_configure_clone', return_value={'clone_dir_win': lease['clone_dir_win'], 'clone_dir_host': lease['clone_dir_host']}), \
                patch.object(vm_pool, 'update_lease_state', return_value=lease), \
                patch.object(vm_pool, 'destroy_clone', return_value=reclaim) as destroy_mock, \
                patch.object(vm_pool, 'release_lock_handles'), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'poweroff', 'UUID': lease['clone_uuid']}), \
                patch.object(vm, 'execute', side_effect=vm.VmError('guest test crashed', 'failed')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        res = json.loads(out.getvalue())
        self.assertEqual(res['task_status'], 'failed')
        self.assertIn('guest test crashed', res['error'])
        self.assertEqual(res['reclamation']['task_status'], 'succeeded')
        self.assertEqual(res['after']['VMState'], 'destroyed')
        destroy_mock.assert_called_once()
        self.assertFalse(destroy_mock.call_args.kwargs['graceful'])

    def test_host_probe_failure_fails_closed(self):
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        with self.assertRaisesRegex(vm.VmError, 'probe unavailable'):
            vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=Mock(return_value=''), profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace=str(self.root), mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=Mock(side_effect=vm.VmError('probe unavailable', 'blocked')),
                error_cls=vm.VmError,
            )

    def test_second_persistent_session_in_same_workspace_is_rejected(self):
        my_pid, my_start = vm_pool.process_identity()
        tpl_uuid = self.base_profile['vm']
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['existing'] = {
                'lease_id': 'existing', 'profile': 'build', 'role': 'build',
                'template_vm': tpl_uuid, 'clone_uuid': '12121212-1111-2222-3333-444444444444',
                'clone_name': 'azookey-eph-build-exist', 'port': 2240,
                'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000,
                'mode': 'shared', 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': str(self.root),
            }
            vm_pool.save_ledger(self.locks, data)

        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })
        with self.assertRaisesRegex(vm.VmError, 'already open'):
            vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=Mock(return_value=''), profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[tpl_uuid], static_ports=(2222,),
                workspace=str(self.root), mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                for_session=True, host_probe_fn=fake_probe, error_cls=vm.VmError,
            )

    def test_maintenance_continuation_in_ephemeral_profile_does_not_deadlock(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile}}))
        tpl_hash = vm_pool.vm_hash(self.base_profile['vm'])
        (self.locks / f'{tpl_hash}.pending.json').write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': str(self.root),
        }))
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': self.base_profile['vm']}), \
                patch.object(vm.VM, 'guest', return_value={'rust_ready': True}), \
                patch.object(vm.VM, 'reset', side_effect=AssertionError('maintenance continuation must not reset')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 0)
        res = json.loads(out.getvalue())
        self.assertEqual(res['scheduling']['target'], 'template')
        self.assertEqual(res['scheduling']['reason'], 'maintenance')

    def test_pool_status_and_gc_cli_work_without_profile(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({
            'defaults': {'vbox': 'not-a-real-vbox', 'ephemeral': True, 'ephemeral_base_folder': str(self.root / 'ephemeral-vms')},
            'profiles': {'build': self.base_profile},
        }))
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'make_vbox_runner', return_value=Mock(return_value='')), \
                patch.object(vm_pool, 'probe_host_resources', return_value={
                    'total_ram_mb': 65536, 'free_ram_mb': 40000, 'disk_free_mb': 150000,
                    'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
                }), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), 'pool-status']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 0)
        res = json.loads(out.getvalue())
        self.assertTrue(res['pool']['budgets']['build']['admitted'])

        out_gc = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'make_vbox_runner', return_value=Mock(return_value='')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), 'gc']), \
                contextlib.redirect_stdout(out_gc):
            code_gc = vm.main()
        self.assertEqual(code_gc, 0)
        self.assertEqual(json.loads(out_gc.getvalue())['gc']['failed'], [])

    def test_parallel_shared_admissions_assign_distinct_ports_and_clones(self):
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })
        fake_vbox = Mock(return_value='')
        with patch.object(vm_pool, 'local_port_is_free', return_value=True):
            l1, t1, c1, _ = vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace='/wt1', mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=fake_probe, error_cls=vm.VmError,
            )
            l2, t2, c2, _ = vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace='/wt2', mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=fake_probe, error_cls=vm.VmError,
            )
        try:
            self.assertNotEqual(l1['port'], l2['port'])
            self.assertNotEqual(l1['clone_uuid'], l2['clone_uuid'])
            self.assertNotEqual(l1['clone_name'], l2['clone_name'])
        finally:
            vm_pool.release_lock_handles([c1, *t1, c2, *t2])

    def test_exclusive_and_allow_parallel_cannot_be_combined(self):
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.sys, 'argv', ['vm.py', '--profile', 'build', '--exclusive', '--allow-parallel', 'status']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        self.assertIn('Cannot combine', json.loads(out.getvalue())['error'])

    def test_exclusive_waiter_proceeds_after_shared_lease_releases(self):
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })
        fake_vbox = Mock(return_value='')
        with patch.object(vm_pool, 'local_port_is_free', return_value=True):
            lease1, t1, c1, _ = vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace='/wt1', mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=fake_probe, error_cls=vm.VmError,
            )

        # Spawn a helper process that releases the shared lease and locks after 0.3s.
        # Since t1/c1 are held in this process, release them from a background thread after 0.25s.
        import threading

        def release_soon():
            time.sleep(0.25)
            with vm_pool.scheduler_lock(self.locks):
                data = vm_pool.load_ledger(self.locks)
                data['leases'].pop(lease1['lease_id'], None)
                vm_pool.save_ledger(self.locks, data)
            vm_pool.release_lock_handles([c1, *t1])

        releaser = threading.Thread(target=release_soon)
        releaser.start()
        try:
            with patch.object(vm_pool, 'local_port_is_free', return_value=True), \
                    patch.dict(vm_pool.DEFAULT_LIMITS, {'poll_interval': 0.05}):
                lease_ex, t_ex, c_ex, _ = vm_pool.admit_ephemeral_lease(
                    lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                    profile=self.base_profile, settings=settings,
                    all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                    workspace='/wt-bench', mode='exclusive', exclusive_reason='explicit',
                    base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=5,
                    host_probe_fn=fake_probe, error_cls=vm.VmError,
                )
            self.assertEqual(lease_ex['mode'], 'exclusive')
            self.assertEqual(vm_pool.load_ledger(self.locks)['exclusive_queue'], [])
            vm_pool.release_lock_handles([c_ex, *t_ex])
        finally:
            releaser.join(timeout=5)


    def test_native_machinereadable_unquoted_numbers_and_escaped_windows_paths(self):
        clone_uuid = '99999999-8888-7777-6666-1234567890ab'
        clone_name = 'azookey-eph-build-native01'
        # Sanitized native VBoxManage 7.2.x showvminfo --machinereadable format:
        # unquoted memory/cpus and doubled backslashes in CfgFile.
        native_after = (
            f'name="{clone_name}"\n'
            f'UUID="{clone_uuid}"\n'
            f'CfgFile="D:\\\\VirtualBox\\\\VMs\\\\azookey-ephemeral\\\\{clone_name}\\\\{clone_name}.vbox"\n'
            'memory=8192\n'
            'cpus=4\n'
            'VMState="poweroff"\n'
            'nic1="nat"\n'
            'Forwarding(0)="ssh,tcp,127.0.0.1,2240,,22"\n'
        )
        parsed = vm_pool.parse_vbox_machinereadable(native_after)
        self.assertEqual(parsed['memory'], '8192')
        self.assertEqual(parsed['cpus'], '4')
        self.assertEqual(
            parsed['CfgFile'],
            f'D:\\VirtualBox\\VMs\\azookey-ephemeral\\{clone_name}\\{clone_name}.vbox',
        )
        # Verify create_and_configure_clone succeeds against native unquoted output.
        show_seq = iter([
            f'UUID="{clone_uuid}"\nVMState="poweroff"\nnic1="nat"\nForwarding(0)="ssh,tcp,,2222,,22"\n',
            native_after,
        ])

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'showvminfo':
                return next(show_seq)
            return ''

        lease = {
            'template_vm': self.base_profile['vm'], 'snapshot': self.base_profile['snapshot'],
            'clone_uuid': clone_uuid, 'clone_name': clone_name,
            'base_folder': 'D:\\VirtualBox\\VMs\\azookey-ephemeral',
            'memory_mb': 8192, 'cpus': 4, 'port': 2240,
        }
        with patch.object(vm_pool, 'win_to_host_path', return_value=Path(f'/mnt/d/VirtualBox/VMs/azookey-ephemeral/{clone_name}')):
            info = vm_pool.create_and_configure_clone(fake_vbox, lease, error_cls=vm.VmError)
        self.assertEqual(info['clone_dir_win'], f'D:\\VirtualBox\\VMs\\azookey-ephemeral\\{clone_name}')
        self.assertEqual(info['clone_dir_host'], f'/mnt/d/VirtualBox/VMs/azookey-ephemeral/{clone_name}')

    def test_destroy_clone_retains_orphaned_when_directory_cannot_be_verified(self):
        clone_uuid = '99999999-1111-2222-3333-666666666666'
        lease = {
            'lease_id': 'unverified-dir', 'clone_uuid': clone_uuid,
            'clone_name': 'azookey-eph-build-unver01',
            'base_folder': str(self.root / 'ephemeral-vms'),
            'clone_dir_host': None,
            'state': 'active',
        }
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['unverified-dir'] = dict(lease)
            vm_pool.save_ledger(self.locks, data)

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'showvminfo':
                raise vm.VmError('Could not find a registered machine', 'failed')
            return ''

        with self.assertRaisesRegex(vm.VmError, 'reclamation incomplete'):
            vm_pool.destroy_clone(fake_vbox, self.locks, lease, error_cls=vm.VmError)
        self.assertEqual(vm_pool.load_ledger(self.locks)['leases']['unverified-dir']['state'], 'orphaned')

    def test_explicit_lease_id_reset_targets_foreign_lease_even_with_local_session_or_maintenance(self):
        my_pid, my_start = vm_pool.process_identity()
        tpl_uuid = self.base_profile['vm']
        manual_profile = {**self.base_profile, 'role': 'manual'}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'manual': manual_profile}}))

        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['local-a'] = {
                'lease_id': 'local-a', 'profile': 'manual', 'role': 'manual',
                'template_vm': tpl_uuid, 'clone_uuid': 'aaaaaaaa-1111-2222-3333-444444444441',
                'clone_name': 'azookey-eph-manual-locala', 'port': 2260, 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': str(self.root),
            }
            data['leases']['foreign-b'] = {
                'lease_id': 'foreign-b', 'profile': 'manual', 'role': 'manual',
                'template_vm': tpl_uuid, 'clone_uuid': 'aaaaaaaa-1111-2222-3333-444444444442',
                'clone_name': 'azookey-eph-manual-forgnb', 'port': 2261, 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': '/foreign-ws',
            }
            vm_pool.save_ledger(self.locks, data)

        # Even if a template maintenance reservation exists, explicit --lease-id targets ONLY foreign-b.
        tpl_hash = vm_pool.vm_hash(tpl_uuid)
        (self.locks / f'{tpl_hash}.pending.json').write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': str(self.root),
        }))

        out = io.StringIO()
        reclaim = {'lease_id': 'foreign-b', 'task_status': 'succeeded', 'registered': False, 'directory_exists': False}
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'destroy_clone', return_value=reclaim) as destroy_mock, \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual',
                                              'reset', '--discard-session', '--lease-id', 'foreign-b']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 0)
        destroy_mock.assert_called_once()
        self.assertEqual(destroy_mock.call_args.args[2]['lease_id'], 'foreign-b')

        # Unknown --lease-id fails without touching local-a or template maintenance.
        out_bad = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'destroy_clone') as destroy_bad, \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual',
                                              'reset', '--discard-session', '--lease-id', 'does-not-exist']), \
                contextlib.redirect_stdout(out_bad):
            code_bad = vm.main()
        self.assertEqual(code_bad, 1)
        destroy_bad.assert_not_called()

    def test_failed_managed_session_continuation_reclaims_clone_while_readonly_preserves_session(self):
        my_pid, my_start = vm_pool.process_identity()
        clone_uuid = '77777777-aaaa-bbbb-cccc-444444444444'
        tpl_uuid = self.base_profile['vm']
        manual_profile = {**self.base_profile, 'role': 'manual'}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'manual': manual_profile}}))

        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['s-fail'] = {
                'lease_id': 's-fail', 'profile': 'manual', 'role': 'manual',
                'template_vm': tpl_uuid, 'snapshot': manual_profile['snapshot'],
                'clone_uuid': clone_uuid, 'clone_name': 'azookey-eph-manual-sfail',
                'base_folder': str(self.root / 'ephemeral-vms'),
                'clone_dir_host': str(self.root / 'ephemeral-vms/azookey-eph-manual-sfail'),
                'port': 2260, 'known_hosts': str(self.locks / 's-fail.hosts'),
                'memory_mb': 6144, 'cpus': 3, 'estimated_disk_mb': 5000,
                'mode': 'shared', 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': str(self.root),
            }
            vm_pool.save_ledger(self.locks, data)

        # Read-only screenshot failure preserves the session.
        out_ro = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': clone_uuid}), \
                patch.object(vm, 'execute', side_effect=vm.VmError('screenshot error', 'failed')), \
                patch.object(vm_pool, 'destroy_clone') as destroy_ro, \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'screenshot', str(self.root / 'shot.png')]), \
                contextlib.redirect_stdout(out_ro):
            code_ro = vm.main()
        self.assertEqual(code_ro, 1)
        destroy_ro.assert_not_called()

        # Managed `doctor` failure reclaims the disposable clone and preserves original error.
        out_m = io.StringIO()
        reclaim = {'lease_id': 's-fail', 'task_status': 'succeeded', 'registered': False, 'directory_exists': False}
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': clone_uuid}), \
                patch.object(vm, 'execute', side_effect=vm.VmError('SSH timed out during exec', uncertain=True)), \
                patch.object(vm_pool, 'destroy_clone', return_value=reclaim) as destroy_m, \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'doctor']), \
                contextlib.redirect_stdout(out_m):
            code_m = vm.main()
        self.assertEqual(code_m, 1)
        destroy_m.assert_called_once()
        res_m = json.loads(out_m.getvalue())
        self.assertIn('SSH timed out during exec', res_m['error'])
        self.assertEqual(res_m['reclamation']['task_status'], 'succeeded')
        self.assertEqual(res_m['after']['VMState'], 'destroyed')

    def test_overlapping_session_intent_admissions_reject_second_session(self):
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })
        fake_vbox = Mock(return_value='')
        with patch.object(vm_pool, 'local_port_is_free', return_value=True):
            l1, t1, c1, _ = vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace=str(self.root), mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                for_session=True, host_probe_fn=fake_probe, error_cls=vm.VmError,
            )
            try:
                self.assertEqual(l1['state'], 'creating')
                self.assertTrue(l1['session_intent'])
                with self.assertRaisesRegex(vm.VmError, 'already open or starting'):
                    vm_pool.admit_ephemeral_lease(
                        lock_root=self.locks, vbox_runner=fake_vbox, profile_name='build',
                        profile=self.base_profile, settings=settings,
                        all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                        workspace=str(self.root), mode='shared', exclusive_reason=None,
                        base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                        for_session=True, host_probe_fn=fake_probe, error_cls=vm.VmError,
                    )
            finally:
                vm_pool.release_lock_handles([c1, *t1])

    def test_sibling_template_maintenance_blocks_new_admissions_across_profiles(self):
        build_uuid = '11111111-2222-3333-4444-555555555555'
        manual_uuid = '22222222-3333-4444-5555-666666666666'
        # Manual template has an open maintenance session (between commands, no flock held).
        manual_hash = vm_pool.vm_hash(manual_uuid)
        (self.locks / f'{manual_hash}.pending.json').write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': '/maint-ws',
        }))
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })
        with self.assertRaisesRegex(vm.VmError, 'host-wide template maintenance active'):
            vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=Mock(return_value=''), profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[build_uuid, manual_uuid], static_ports=(2222, 2223),
                workspace='/other-ws', mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=fake_probe, error_cls=vm.VmError,
            )

    def test_generation_mismatch_with_zero_wait_raises_structured_blocked_error(self):
        settings = vm_pool.resolve_ephemeral_settings(self.base_profile, error_cls=vm.VmError)

        def probe_that_bumps_generation(*args, **kwargs):
            with vm_pool.scheduler_lock(self.locks):
                data = vm_pool.load_ledger(self.locks)
                vm_pool.save_ledger(self.locks, data)
            return {
                'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
                'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
            }

        with self.assertRaises(vm.VmError) as caught:
            vm_pool.admit_ephemeral_lease(
                lock_root=self.locks, vbox_runner=Mock(return_value=''), profile_name='build',
                profile=self.base_profile, settings=settings,
                all_template_uuids=[self.base_profile['vm']], static_ports=(2222,),
                workspace=str(self.root), mode='shared', exclusive_reason=None,
                base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                host_probe_fn=probe_that_bumps_generation, error_cls=vm.VmError,
            )
        self.assertEqual(caught.exception.status, 'blocked')
        self.assertIn('concurrent scheduler state changed', str(caught.exception))

    def test_empty_selectors_and_non_ephemeral_lease_id_reset_are_rejected(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        non_eph = {k: v for k, v in self.base_profile.items() if k != 'ephemeral'}
        cfg.write_text(json.dumps({'profiles': {'build': non_eph}}))

        for argv, expected in (
            (['vm.py', '--config', str(cfg), 'gc', '--include-sessions', '--lease-id', ''], 'non-empty'),
            (['vm.py', '--config', str(cfg), 'gc', '--workspace', '   '], 'non-empty'),
            (['vm.py', '--config', str(cfg), '--profile', 'build', 'reset', '--lease-id', ''], 'non-empty'),
            (['vm.py', '--config', str(cfg), '--profile', 'build', 'reset', '--lease-id', 'abc123'], 'only valid for ephemeral'),
        ):
            with self.subTest(argv=argv):
                out = io.StringIO()
                with patch.object(vm, 'ROOT', self.root), \
                        patch.object(vm.Path, 'home', return_value=self.root), \
                        patch.object(vm.VM, 'reset', side_effect=AssertionError('must not fall through to reset')), \
                        patch.object(vm.sys, 'argv', argv), \
                        contextlib.redirect_stdout(out):
                    code = vm.main()
                self.assertEqual(code, 1)
                self.assertIn(expected, json.loads(out.getvalue())['error'])

    def test_maintenance_gate_blocks_unmanaged_running_target_template_without_reservation(self):
        tpl_uuid = self.base_profile['vm']

        def fake_vbox(*args, timeout=30, check=True):
            if args == ('list', 'runningvms'):
                return f'"Example-Build-VM" {{{tpl_uuid}}}\n'
            return ''

        with self.assertRaisesRegex(vm.VmError, 'unmanaged running VM'):
            with vm_pool.exclusive_maintenance_gate(
                self.locks, fake_vbox, tpl_uuid, [tpl_uuid],
                str(self.root), 'build', wait_timeout=0, error_cls=vm.VmError,
            ):
                self.fail('Maintenance gate must not exempt an unreserved running template')

    def test_name_based_ephemeral_profile_resolves_canonical_uuid_consistently(self):
        canonical_uuid = '11111111-2222-3333-4444-555555555555'
        named_profile = {**self.base_profile, 'vm': 'Example-Build-VM'}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': named_profile}}))
        # Reservation lives under the canonical UUID hash (as created by run_single_vm_main).
        tpl_hash = vm_pool.vm_hash(canonical_uuid)
        (self.locks / f'{tpl_hash}.pending.json').write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': str(self.root),
        }))

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'showvminfo':
                return f'UUID="{canonical_uuid}"\nVMState="running"\n'
            return ''

        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'make_vbox_runner', return_value=fake_vbox), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': canonical_uuid}), \
                patch.object(vm.VM, 'guest', return_value={'rust_ready': True}), \
                patch.object(vm.VM, 'reset', side_effect=AssertionError('must continue maintenance without reset')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(out.getvalue())['scheduling']['target'], 'template')

    def test_gc_acquires_clone_lock_before_mutating_state_so_duplicate_session_stays_blocked(self):
        my_pid, my_start = vm_pool.process_identity()
        tpl_uuid = self.base_profile['vm']
        u1 = '11111111-aaaa-bbbb-cccc-000000000011'
        u2 = '11111111-aaaa-bbbb-cccc-000000000022'
        base_dir = self.root / 'ephemeral-vms'
        d1 = base_dir / 'azookey-eph-build-c1'
        d2 = base_dir / 'azookey-eph-build-c2'
        d1.mkdir(parents=True)
        d2.mkdir(parents=True)
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['s1'] = {
                'lease_id': 's1', 'template_vm': tpl_uuid, 'clone_uuid': u1,
                'clone_name': 'azookey-eph-build-c1', 'base_folder': str(base_dir),
                'clone_dir_host': str(d1), 'port': 2240, 'state': 'session',
                'session_intent': True, 'pid': my_pid, 'pid_starttime': my_start, 'workspace': '/ws1',
            }
            data['leases']['s2'] = {
                'lease_id': 's2', 'template_vm': tpl_uuid, 'clone_uuid': u2,
                'clone_name': 'azookey-eph-build-c2', 'base_folder': str(base_dir),
                'clone_dir_host': str(d2), 'port': 2241, 'state': 'session',
                'session_intent': True, 'pid': my_pid, 'pid_starttime': my_start, 'workspace': '/ws2',
            }
            vm_pool.save_ledger(self.locks, data)

        # Hold clone lock on s2 (simulating an active continuation) while GC processes s1.
        s2_lock = vm_pool.try_acquire_clone_lock(self.locks, u2)
        self.assertIsNotNone(s2_lock)
        observed_s2_state_during_s1_destroy = []

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'unregistervm':
                # Inspect s2 state in ledger while s1 is being destroyed: s2 MUST still be 'session'.
                observed_s2_state_during_s1_destroy.append(
                    vm_pool.load_ledger(self.locks)['leases']['s2']['state']
                )
                return ''
            if args[0] == 'showvminfo':
                if observed_s2_state_during_s1_destroy:
                    raise vm.VmError('Could not find a registered machine', 'failed')
                return f'VMState="poweroff"\nUUID="{args[1]}"\n'
            return ''

        try:
            report = vm_pool.collect_garbage(fake_vbox, self.locks, include_sessions=True, error_cls=vm.VmError)
        finally:
            vm_pool.release_lock_handles([s2_lock])

        self.assertEqual(observed_s2_state_during_s1_destroy, ['session'])
        self.assertEqual([r['lease_id'] for r in report['reaped']], ['s1'])
        self.assertEqual(vm_pool.load_ledger(self.locks)['leases']['s2']['state'], 'session')

    def test_maintenance_script_completion_restores_maintenance_session_reservation(self):
        machine = vm.VM(self.base_profile, self.root / 'log')
        machine.session_mode = 'maintenance'
        source = self.root / 'maint.ps1'
        source.write_text("Write-Output 'ok'\n", encoding='utf-8')
        machine.start = Mock()
        machine.transfer = Mock()
        machine.ps = Mock(return_value='ok')
        with vm.ownership(self.base_profile, self.locks) as reservation:
            machine.reservation = reservation
            machine.begin_operation('session', workspace=str(self.root), mode='maintenance')
            self.assertEqual(machine.script(source), 'ok')
            self.assertTrue(reservation.exists())
            stored = json.loads(reservation.read_text())
            self.assertEqual(stored['mode'], 'maintenance')
            self.assertEqual(stored['operation'], 'session')

    def test_failed_ephemeral_run_preserves_vm_commands_and_evidence_in_result_json(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile}}))
        lease = {
            'lease_id': 'evid1', 'profile': 'build', 'role': 'build',
            'template_vm': self.base_profile['vm'], 'snapshot': self.base_profile['snapshot'],
            'clone_uuid': '66666666-1111-2222-3333-444444444449', 'clone_name': 'azookey-eph-build-evid1',
            'base_folder': str(self.root / 'ephemeral-vms'), 'clone_dir_win': str(self.root / 'ephemeral-vms/c'),
            'clone_dir_host': str(self.root / 'ephemeral-vms/c'), 'port': 2240,
            'known_hosts': str(self.locks / 'evid1.hosts'),
            'memory_mb': 8192, 'cpus': 4, 'estimated_disk_mb': 18000, 'mode': 'shared', 'state': 'creating',
        }
        reclaim = {'lease_id': 'evid1', 'task_status': 'succeeded', 'registered': False, 'directory_exists': False}

        def failing_exec(machine, args, result):
            machine.commands.append({'command': ['ssh', 'probe'], 'exit_code': 7})
            machine.evidence.append({'kind': 'installer log', 'task_status': 'succeeded'})
            raise vm.VmError('guest script failed', 'failed')

        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'derive_ephemeral_base_folder', return_value=str(self.root / 'ephemeral-vms')), \
                patch.object(vm_pool, 'admit_ephemeral_lease', return_value=(lease, [], Mock(), {'admitted': True})), \
                patch.object(vm_pool, 'create_and_configure_clone', return_value={'clone_dir_win': lease['clone_dir_win'], 'clone_dir_host': lease['clone_dir_host']}), \
                patch.object(vm_pool, 'update_lease_state', return_value=lease), \
                patch.object(vm_pool, 'destroy_clone', return_value=reclaim), \
                patch.object(vm_pool, 'release_lock_handles'), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'poweroff', 'UUID': lease['clone_uuid']}), \
                patch.object(vm, 'execute', side_effect=failing_exec), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        printed = json.loads(out.getvalue())
        self.assertEqual(printed['evidence'], [{'kind': 'installer log', 'task_status': 'succeeded'}])
        saved = json.loads((Path(printed['log']).parent / 'result.json').read_text())
        self.assertIn({'command': ['ssh', 'probe'], 'exit_code': 7}, saved['commands'])

    def test_failed_sibling_uuid_resolution_fails_closed(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({
            'profiles': {
                'build': self.base_profile,
                'manual': {**self.base_profile, 'role': 'manual', 'vm': 'Unresolvable-Manual-Name', 'port': 2223},
            }
        }))

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'showvminfo' and args[1] == 'Unresolvable-Manual-Name':
                raise vm.VmError('VBoxManage exited 1: Could not find a registered machine', 'failed')
            return f'UUID="{self.base_profile["vm"]}"\nVMState="poweroff"\n'

        with self.assertRaisesRegex(vm.VmError, 'Could not find a registered machine'):
            vm.load_config_topology(cfg, self.base_profile, vbox_runner=fake_vbox)

    def test_stale_maintenance_routing_aborts_after_lock_acquisition_without_resetting_template(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile}}))
        tpl_hash = vm_pool.vm_hash(self.base_profile['vm'])
        reservation_path = self.locks / f'{tpl_hash}.pending.json'
        reservation_path.write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': str(self.root),
        }))

        real_ownership = vm.ownership

        @contextlib.contextmanager
        def racing_ownership(*args, **kwargs):
            # Simulate a concurrent `snapshot` finishing and removing the maintenance reservation
            # after initial routing observed it but before ownership lock acquisition.
            reservation_path.unlink(missing_ok=True)
            with real_ownership(*args, **kwargs) as res:
                yield res

        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm, 'ownership', side_effect=racing_ownership), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'poweroff', 'UUID': self.base_profile['vm']}), \
                patch.object(vm.VM, 'reset', side_effect=AssertionError('stale maintenance continuation must not reset template')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        res = json.loads(out.getvalue())
        self.assertEqual(res['task_status'], 'blocked')
        self.assertIn('Maintenance reservation changed or ended', res['error'])

    def test_interactive_maintenance_completion_and_known_failure_restore_maintenance_reservation(self):
        for responses, expect_raise, expect_mode in (
            (['', json.dumps({'code': '0', 'output': 'ok'}), ''], False, 'session'),
            ([vm.VmError('start failed', 'failed'), 'absent'], True, 'session'),
            (['', vm.VmError('SSH disconnected', uncertain=True)], True, 'interactive'),
        ):
            with self.subTest(expect_mode=expect_mode):
                locks = self.root / ('locks-int-' + expect_mode + str(expect_raise))
                machine = vm.VM(self.base_profile, self.root / 'log')
                machine.session_mode = 'maintenance'
                machine.ps = Mock(side_effect=responses)
                with vm.ownership(self.base_profile, locks, allow_pending=True) as reservation:
                    machine.reservation = reservation
                    machine.begin_operation('session', workspace=str(self.root), mode='maintenance')
                    if expect_raise:
                        with self.assertRaises(vm.VmError):
                            machine.interactive('C:\\probe.ps1', '', 'azookey-vm-maint', 30)
                    else:
                        self.assertEqual(machine.interactive('C:\\probe.ps1', '', 'azookey-vm-maint', 30), 'ok')
                    self.assertTrue(reservation.exists())
                    stored = json.loads(reservation.read_text())
                    self.assertEqual(stored['mode'], 'maintenance')
                    self.assertEqual(stored['operation'], expect_mode)

    def test_interrupted_ephemeral_session_unresolved_operation_blocks_next_managed_continuation(self):
        my_pid, my_start = vm_pool.process_identity()
        clone_uuid = '77777777-dead-beef-cccc-444444444444'
        tpl_uuid = self.base_profile['vm']
        manual_profile = {**self.base_profile, 'role': 'manual'}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'manual': manual_profile}}))

        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['s-int'] = {
                'lease_id': 's-int', 'profile': 'manual', 'role': 'manual',
                'template_vm': tpl_uuid, 'snapshot': manual_profile['snapshot'],
                'clone_uuid': clone_uuid, 'clone_name': 'azookey-eph-manual-sint',
                'base_folder': str(self.root / 'ephemeral-vms'),
                'clone_dir_host': str(self.root / 'ephemeral-vms/azookey-eph-manual-sint'),
                'port': 2260, 'known_hosts': str(self.locks / 's-int.hosts'),
                'memory_mb': 6144, 'cpus': 3, 'estimated_disk_mb': 5000,
                'mode': 'shared', 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': str(self.root),
            }
            vm_pool.save_ledger(self.locks, data)

        # Persisted unresolved interactive operation after a killed controller.
        clone_res = self.locks / (vm_pool.vm_hash(clone_uuid) + '.pending.json')
        clone_res.write_text(json.dumps({
            'operation': 'interactive', 'task': 'azookey-vm-stuck', 'workspace': str(self.root),
        }))

        # Managed continuation (`doctor`) must be blocked without starting new guest work or deleting evidence.
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': clone_uuid}), \
                patch.object(vm, 'execute', side_effect=AssertionError('must not execute while unresolved')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        res = json.loads(out.getvalue())
        self.assertEqual(res['task_status'], 'blocked')
        self.assertIn('Unresolved guest operation', res['error'])
        self.assertTrue(clone_res.exists())

        # Inspection (`operation-status`) is still allowed.
        out_status = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'state', return_value={'VMState': 'running', 'UUID': clone_uuid}), \
                patch.object(vm.VM, 'operation_status', return_value={'pending': {'operation': 'interactive'}, 'guest': {}}), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'manual', 'operation-status']), \
                contextlib.redirect_stdout(out_status):
            code_status = vm.main()
        self.assertEqual(code_status, 0)

    def test_linux_host_probe_walks_up_to_existing_parent_for_fresh_directory(self):
        nonexistent = self.root / 'brand-new-parent' / 'azookey-ephemeral'
        self.assertFalse(nonexistent.exists())
        probe = vm_pool.probe_linux_host_resources(nonexistent, error_cls=vm.VmError)
        self.assertGreater(probe['total_ram_mb'], 0)
        self.assertGreaterEqual(probe['disk_free_mb'], 0)
        self.assertEqual(Path(probe['drive']), self.root)

    def test_foreign_maintenance_plain_reset_rejected_immediately_and_stale_discard_aborts(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile}}))
        tpl_hash = vm_pool.vm_hash(self.base_profile['vm'])
        reservation_path = self.locks / f'{tpl_hash}.pending.json'
        reservation_path.write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': '/other-owner',
        }))

        # 1. Plain `reset` (without --discard-session) must be rejected BEFORE entering the exclusive gate.
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'exclusive_maintenance_gate', side_effect=AssertionError('must reject before waiting')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'reset']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        self.assertIn('--discard-session', json.loads(out.getvalue())['error'])

        # 2. If foreign maintenance finishes OR is replaced by a third workspace while `reset --discard-session` waits, abort without resetting.
        for case, replacement in (
            ('removed', None),
            ('replaced', json.dumps({'operation': 'session', 'mode': 'maintenance', 'workspace': '/third-owner'})),
        ):
            with self.subTest(case=case):
                reservation_path.write_text(json.dumps({
                    'operation': 'session', 'mode': 'maintenance', 'workspace': '/other-owner',
                }))

                @contextlib.contextmanager
                def racing_gate(*args, **kwargs):
                    if replacement is None:
                        reservation_path.unlink(missing_ok=True)
                    else:
                        reservation_path.write_text(replacement)
                    yield reservation_path

                out2 = io.StringIO()
                with patch.object(vm, 'ROOT', self.root), \
                        patch.object(vm.Path, 'home', return_value=self.root), \
                        patch.object(vm_pool, 'exclusive_maintenance_gate', side_effect=racing_gate), \
                        patch.object(vm.VM, 'state', return_value={'VMState': 'poweroff', 'UUID': self.base_profile['vm']}), \
                        patch.object(vm.VM, 'reset', side_effect=AssertionError('stale foreign discard must not reset template')), \
                        patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'reset', '--discard-session']), \
                        contextlib.redirect_stdout(out2):
                    code2 = vm.main()
                self.assertEqual(code2, 1)
                res2 = json.loads(out2.getvalue())
                self.assertEqual(res2['task_status'], 'blocked')
                self.assertIn('ended or was replaced', res2['error'])

    def test_maintenance_gate_allows_authorized_foreign_discard_of_running_target(self):
        tpl_uuid = self.base_profile['vm']
        tpl_hash = vm_pool.vm_hash(tpl_uuid)
        res_path = self.locks / f'{tpl_hash}.pending.json'
        observed_bytes = json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': '/other-owner',
        }).encode('utf-8')
        res_path.write_bytes(observed_bytes)

        def fake_vbox(*args, timeout=30, check=True):
            if args == ('list', 'runningvms'):
                return f'"Example-Build-VM" {{{tpl_uuid}}}\n'
            return ''

        # Matching expected_reservation_bytes passes the gate for the running target template.
        with vm_pool.exclusive_maintenance_gate(
            self.locks, fake_vbox, tpl_uuid, [tpl_uuid],
            str(self.root), 'build', wait_timeout=0,
            expected_reservation_bytes=observed_bytes, error_cls=vm.VmError,
        ) as res:
            self.assertEqual(res, res_path)

        # Mismatched bytes (or None) still blocks the running target template.
        with self.assertRaisesRegex(vm.VmError, 'unmanaged running VM'):
            with vm_pool.exclusive_maintenance_gate(
                self.locks, fake_vbox, tpl_uuid, [tpl_uuid],
                str(self.root), 'build', wait_timeout=0,
                expected_reservation_bytes=b'{"mode":"maintenance","workspace":"/different"}',
                error_cls=vm.VmError,
            ):
                self.fail('Mismatched reservation bytes must not pass the gate')

    def test_maintenance_reset_retains_maintenance_mode_blocking_sibling_admission_until_complete(self):
        build_uuid = '11111111-2222-3333-4444-555555555555'
        manual_uuid = '22222222-3333-4444-5555-666666666666'
        manual_profile = {**self.base_profile, 'role': 'manual', 'vm': manual_uuid, 'port': 2223}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile, 'manual': manual_profile}}))

        tpl_hash = vm_pool.vm_hash(build_uuid)
        reservation_path = self.locks / f'{tpl_hash}.pending.json'
        reservation_path.write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': str(self.root),
        }))

        sibling_blocked_during_reset = []
        manual_settings = vm_pool.resolve_ephemeral_settings(manual_profile, error_cls=vm.VmError)
        fake_probe = Mock(return_value={
            'total_ram_mb': 65536, 'free_ram_mb': 48000, 'disk_free_mb': 200000,
            'listening_ports': set(), 'vbox_ws_mb_by_uuid': {},
        })

        def fake_vbox(machine_self, *args, **kwargs):
            if args[:1] == ('snapshot',) and len(args) >= 3 and args[2] == 'restore':
                # Mid-reset: reservation MUST still carry mode='maintenance' and block sibling admission.
                stored = json.loads(reservation_path.read_text())
                self.assertEqual(stored['mode'], 'maintenance')
                self.assertEqual(stored['operation'], 'reset')
                try:
                    vm_pool.admit_ephemeral_lease(
                        lock_root=self.locks, vbox_runner=Mock(return_value=''), profile_name='manual',
                        profile=manual_profile, settings=manual_settings,
                        all_template_uuids=[build_uuid, manual_uuid], static_ports=(2222, 2223),
                        workspace='/sibling-ws', mode='shared', exclusive_reason=None,
                        base_folder=str(self.root / 'ephemeral-vms'), wait_timeout=0,
                        host_probe_fn=fake_probe, error_cls=vm.VmError,
                    )
                except vm.VmError as err:
                    sibling_blocked_during_reset.append(str(err))
            return ''

        for recovery_cmd in ('reset', 'shutdown'):
            with self.subTest(recovery_cmd=recovery_cmd):
                sibling_blocked_during_reset.clear()
                reservation_path.write_text(json.dumps({
                    'operation': 'session', 'mode': 'maintenance', 'workspace': str(self.root),
                }))
                out = io.StringIO()
                restored = {'VMState': 'poweroff', 'UUID': build_uuid, 'CurrentSnapshotUUID': self.base_profile['snapshot']}
                with patch.object(vm, 'ROOT', self.root), \
                        patch.object(vm.Path, 'home', return_value=self.root), \
                        patch.object(vm.VM, 'state', return_value=restored), \
                        patch.object(vm.VM, 'vbox', autospec=True, side_effect=fake_vbox), \
                        patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', recovery_cmd]), \
                        contextlib.redirect_stdout(out):
                    code = vm.main()
                self.assertEqual(code, 0)
                self.assertEqual(len(sibling_blocked_during_reset), 1)
                self.assertIn('host-wide template maintenance active', sibling_blocked_during_reset[0])
                self.assertFalse(reservation_path.exists())

    def test_ephemeral_reboot_and_operation_status_verify_guest_uuid_before_ssh_commands(self):
        expected_uid = '12345678-9abc-def0-1122-334455667788'
        wrong_uid = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'
        profile = {**self.base_profile, 'expected_guest_uuid': expected_uid}
        machine = vm.VM(profile, self.root / 'log')
        machine.reservation = self.locks / 'clone.pending.json'
        machine.state = Mock(return_value={'VMState': 'running', 'UUID': expected_uid})

        # 1. shutdown_current() (used by reboot) must reject mismatched UUID BEFORE sending shutdown.exe.
        seen_cmds = []

        def fake_capture(argv, timeout=60, check=True):
            seen_cmds.append(argv[-1])
            return subprocess.CompletedProcess(argv, 0, stdout=f'VM_READY={wrong_uid}\r\n', stderr='')

        machine.capture = Mock(side_effect=fake_capture)
        with self.assertRaisesRegex(vm.VmError, 'unexpected guest UUID'):
            machine.shutdown_current()
        self.assertEqual(len(seen_cmds), 1)
        self.assertNotIn('shutdown.exe', seen_cmds[0])

        # 2. operation_status() (used by resolve-operation) must also reject mismatched UUID BEFORE querying/mutating guest.
        seen_cmds.clear()
        machine.ps = Mock(side_effect=AssertionError('must not run ps before UUID verification'))
        with self.assertRaisesRegex(vm.VmError, 'unexpected guest UUID'):
            machine.operation_status()
        self.assertEqual(len(seen_cmds), 1)

    def test_load_config_topology_fails_closed_on_malformed_sibling_profile(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        for bad_entry, expected in (
            ({'vm': '11111111-1111-1111-1111-111111111111', 'port': 'not-an-int'}, 'SSH port'),
            ({'vm': '11111111-1111-1111-1111-111111111111'}, 'SSH port'),
            ({'vm': '11111111-1111-1111-1111-111111111111', 'port': None}, 'SSH port'),
            ({'port': 2224}, 'VM identifier'),
            ({'vm': '   ', 'port': 2224}, 'VM identifier'),
        ):
            with self.subTest(bad_entry=bad_entry):
                cfg.write_text(json.dumps({
                    'profiles': {
                        'broken': bad_entry,
                        'manual': {**self.base_profile, 'role': 'manual', 'vm': '22222222-3333-4444-5555-666666666666', 'port': 2223},
                    }
                }))
                with self.assertRaisesRegex(vm.VmError, expected):
                    vm.load_config_topology(cfg, self.base_profile)

    def test_initial_reservation_disappearing_or_corrupt_never_resets_template(self):
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': self.base_profile}}))
        tpl_hash = vm_pool.vm_hash(self.base_profile['vm'])
        reservation_path = self.locks / f'{tpl_hash}.pending.json'

        # 1. FileNotFoundError during initial read (reservation existed then vanished) -> no template reset.
        reservation_path.write_text(json.dumps({
            'operation': 'session', 'mode': 'maintenance', 'workspace': '/other-owner',
        }))
        real_read_bytes = Path.read_bytes

        def vanishing_read(path_self):
            if path_self == reservation_path:
                raise FileNotFoundError(str(path_self))
            return real_read_bytes(path_self)

        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(Path, 'read_bytes', autospec=True, side_effect=vanishing_read), \
                patch.object(vm.VM, 'reset', side_effect=AssertionError('must not reset template after vanishing reservation')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'reset', '--discard-session']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)

        # 2. Corrupt/unreadable reservation -> fails closed as blocked without resetting template.
        reservation_path.write_text('{not-json')
        out2 = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.VM, 'reset', side_effect=AssertionError('must not reset template on corrupt reservation')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', 'reset', '--discard-session']), \
                contextlib.redirect_stdout(out2):
            code2 = vm.main()
        self.assertEqual(code2, 1)
        res2 = json.loads(out2.getvalue())
        self.assertEqual(res2['task_status'], 'blocked')
        self.assertIn('Corrupt template reservation', res2['error'])

    def test_destroy_clone_retries_transient_locked_log_file_removal(self):
        clone_uuid = '99999999-1111-2222-3333-777777777777'
        clone_name = 'azookey-eph-manual-retry01'
        base_dir = self.root / 'ephemeral-vms'
        clone_dir = base_dir / clone_name
        (clone_dir / 'Logs').mkdir(parents=True)
        (clone_dir / 'Logs/VBoxHardening.log').write_text('locked briefly')
        lease = {
            'lease_id': 'retry1', 'clone_uuid': clone_uuid, 'clone_name': clone_name,
            'base_folder': str(base_dir), 'clone_dir_host': str(clone_dir), 'state': 'active',
        }
        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['retry1'] = dict(lease)
            vm_pool.save_ledger(self.locks, data)

        def fake_vbox(*args, timeout=30, check=True):
            if args[0] == 'showvminfo':
                raise vm.VmError('Could not find a registered machine', 'failed')
            return ''

        real_rmtree = vm_pool.shutil.rmtree
        attempts = [0]

        def flaky_rmtree(path):
            attempts[0] += 1
            if attempts[0] < 3:
                raise PermissionError('VBoxHardening.log temporarily held')
            real_rmtree(path)

        with patch.object(vm_pool.shutil, 'rmtree', side_effect=flaky_rmtree), \
                patch.object(vm_pool.time, 'sleep'):
            report = vm_pool.destroy_clone(
                fake_vbox, self.locks, lease, cleanup_retry_seconds=5.0, error_cls=vm.VmError,
            )
        self.assertEqual(attempts[0], 3)
        self.assertEqual(report['task_status'], 'succeeded')
        self.assertFalse(report['directory_exists'])
        self.assertFalse(clone_dir.exists())

    def test_explicit_exclusive_on_non_ephemeral_profile_blocks_while_ephemeral_lease_active(self):
        my_pid, my_start = vm_pool.process_identity()
        manual_uuid = '22222222-3333-4444-5555-666666666666'
        non_eph_build = {k: v for k, v in self.base_profile.items() if k != 'ephemeral'}
        non_eph_build['ephemeral'] = False
        eph_manual = {**self.base_profile, 'role': 'manual', 'vm': manual_uuid, 'port': 2223, 'ephemeral': True}
        cfg = self.root / '.local/vm.json'
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(json.dumps({'profiles': {'build': non_eph_build, 'manual': eph_manual}}))

        with vm_pool.scheduler_lock(self.locks):
            data = vm_pool.empty_ledger()
            data['leases']['m-sess'] = {
                'lease_id': 'm-sess', 'profile': 'manual', 'role': 'manual',
                'template_vm': manual_uuid, 'clone_uuid': '77777777-2222-3333-4444-555555555555',
                'clone_name': 'azookey-eph-manual-msess', 'port': 2260,
                'memory_mb': 6144, 'cpus': 3, 'estimated_disk_mb': 5000,
                'mode': 'shared', 'state': 'session',
                'pid': my_pid, 'pid_starttime': my_start, 'workspace': '/other-ws',
            }
            vm_pool.save_ledger(self.locks, data)

        # --exclusive on non-ephemeral build MUST block while manual clone session is open.
        out = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm_pool, 'make_vbox_runner', return_value=Mock(return_value='')), \
                patch.object(vm.VM, 'reset', side_effect=AssertionError('must not start while ephemeral session is open')), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', '--exclusive', '--wait', '0', 'doctor']), \
                contextlib.redirect_stdout(out):
            code = vm.main()
        self.assertEqual(code, 1)
        res = json.loads(out.getvalue())
        self.assertEqual(res['task_status'], 'blocked')
        self.assertIn('active/session/orphaned lease', res['error'])
        self.assertEqual(res['scheduling']['mode'], 'exclusive')

        # --memory-mb / --cpus on non-ephemeral profile are rejected rather than silently ignored.
        out_bad = io.StringIO()
        with patch.object(vm, 'ROOT', self.root), \
                patch.object(vm.Path, 'home', return_value=self.root), \
                patch.object(vm.sys, 'argv', ['vm.py', '--config', str(cfg), '--profile', 'build', '--memory-mb', '4096', 'doctor']), \
                contextlib.redirect_stdout(out_bad):
            code_bad = vm.main()
        self.assertEqual(code_bad, 1)
        self.assertIn('only valid for ephemeral', json.loads(out_bad.getvalue())['error'])


if __name__ == '__main__':
    unittest.main()
