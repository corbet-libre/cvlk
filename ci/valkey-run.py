#!/usr/bin/env python3
"""Own a real disposable Valkey and its exact restart for the original tests."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile

if os.environ.get('CI') != 'crow' or sys.argv[1:] not in [['native'], ['coverage']]:
    raise SystemExit('Fixed Crow native/coverage fixture only')
phase = sys.argv[1]
root = Path(os.environ['CI_ACCEPTANCE_ARTIFACTS']).resolve(strict=True)
server = shutil.which('valkey-server')
cli = shutil.which('valkey-cli')
if not server or not cli:
    raise SystemExit('Maintained Valkey server and CLI must be provisioned before compilation')
identity = {}
for name, executable in [('server', server), ('cli', cli)]:
    path = Path(executable).resolve(strict=True)
    identity[name] = {'path': str(path), 'sha256': hashlib.sha256(path.read_bytes()).hexdigest(),
                      'version': subprocess.check_output([executable, '--version'], text=True).strip()}

async def main():
    with tempfile.TemporaryDirectory(prefix='cvlk-valkey.', dir=os.environ['TMPDIR']) as scratch:
        scratch = Path(scratch)
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            port = reservation.getsockname()[1]
        process = None
        restarts = []
        handlers = set()
        lock = asyncio.Lock()
        log = (root / ('valkey-' + phase + '.log')).open('xb')
        async def command(*arguments):
            child = await asyncio.create_subprocess_exec(cli, '--raw', '-h', '127.0.0.1', '-p', str(port),
                *arguments, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
            try:
                stdout, _ = await asyncio.wait_for(child.communicate(), 5)
            except BaseException:
                child.kill()
                await child.wait()
                raise
            if child.returncode:
                raise RuntimeError('Original Valkey CLI refused the scoped test endpoint')
            return stdout.decode('utf-8')
        async def stop():
            nonlocal process
            if process is not None and process.returncode is None:
                process.terminate()
                try:
                    await asyncio.wait_for(process.wait(), 10)
                except TimeoutError:
                    process.kill()
                    await process.wait()
            process = None
        async def start():
            nonlocal process
            process = await asyncio.create_subprocess_exec(server,
                '--bind', '127.0.0.1', '--port', str(port), '--daemonize', 'no',
                '--protected-mode', 'yes', '--save', '', '--appendonly', 'no',
                '--maxmemory-policy', 'noeviction', '--dir', str(scratch),
                '--loglevel', 'warning', '--logfile', '', stdout=log, stderr=log)
            for _ in range(100):
                if process.returncode is not None:
                    raise RuntimeError('Disposable Valkey exited before readiness')
                try:
                    if (await command('PING')).strip() == 'PONG':
                        info = await command('INFO', 'server')
                        fields = dict(line.split(':', 1) for line in info.splitlines() if ':' in line)
                        if fields.get('process_id', '').strip() != str(process.pid):
                            raise RuntimeError('Endpoint is not the owned Valkey process')
                        return fields['run_id'].strip()
                except (RuntimeError, ConnectionError):
                    pass
                await asyncio.sleep(0.1)
            raise RuntimeError('Disposable Valkey readiness timed out')
        async def restart(reader, writer):
            task = asyncio.current_task()
            handlers.add(task)
            try:
                request = await asyncio.wait_for(reader.readline(), 5)
                if request != b'restart\n':
                    raise RuntimeError('Invalid scoped fixture command')
                async with lock:
                    if restarts:
                        raise RuntimeError('Original suite requires exactly one restart')
                    before = await command('INFO', 'server')
                    before = next(line.split(':', 1)[1].strip() for line in before.splitlines()
                                  if line.startswith('run_id:'))
                    # Preserve the SAME private directory and actual RDB: the
                    # original test intentionally saved old-incarnation bytes.
                    await stop()
                    after = await start()
                    if not before or before == after:
                        raise RuntimeError('Original Valkey process did not restart')
                    restarts.append({'before': before, 'after': after})
                    writer.write(b'ready\n')
                    await writer.drain()
            except (RuntimeError, TimeoutError, OSError, StopIteration, ValueError):
                writer.write(b'failed\n')
                await writer.drain()
            finally:
                handlers.discard(task)
                writer.close()
                await writer.wait_closed()
        listener = None
        child = None
        result = None
        try:
            await start()
            endpoint = scratch / 'restart.sock'
            listener = await asyncio.start_unix_server(restart, path=endpoint, limit=32)
            endpoint.chmod(0o600)
            environment = dict(os.environ, VALKEY_URL=f'redis://127.0.0.1:{port}/',
                               VALKEY_RESTART_SOCKET=str(endpoint))
            environment.pop('VALKEY_CONTAINER', None)
            child = await asyncio.create_subprocess_exec('bash', 'ci/check.sh', phase, env=environment)
            result = await child.wait()
            if result == 0 and len(restarts) != 1:
                raise RuntimeError('Original real restart vector did not complete')
        finally:
            if child is not None and child.returncode is None:
                child.terminate()
                await child.wait()
            if listener is not None:
                listener.close()
                await listener.wait_closed()
            pending = list(handlers)
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)
            await stop()
            log.close()
            (root / ('valkey-' + phase + '.json')).write_text(json.dumps({
                'tools': identity, 'phase': phase, 'test_exit_code': result,
                'restarts': restarts, 'scratch_lifetime': 'temporary-directory',
            }, indent=2) + '\n')
        return result

raise SystemExit(asyncio.run(main()))
