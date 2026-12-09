#!/usr/bin/env python3
"""Exercise the real Rust controller against the Go driver over loopback TLS."""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import selectors
import subprocess
import tempfile

from podman_fixture import wait_for
from smoke import ROOT, body, loopback_address, new_client, request, start_server, stop_server, write_tls_fixture_key, write_token


def exercise(manager, fixture, root, stack):
    tls = ROOT / 'fixtures/kubernetes-tls'
    key = write_tls_fixture_key(root, tls)
    driver_token = write_token(root / 'driver-token')
    driver = subprocess.Popen([fixture, '--tls-cert', tls / 'server.pem', '--tls-key', key,
                               '--token-file', driver_token], stdout=subprocess.PIPE, text=True)
    stack.callback(stop_server, driver)
    with selectors.DefaultSelector() as selector:
        selector.register(driver.stdout, selectors.EVENT_READ)
        if not selector.select(timeout=10):
            raise RuntimeError('Go driver fixture did not publish its loopback address')
        driver_address = driver.stdout.readline().strip()
    if not driver_address.startswith('127.0.0.1:'):
        raise RuntimeError(f'invalid Go driver fixture address {driver_address!r}')

    controller_token = write_token(root / 'controller-token')
    client = new_client(tls / 'ca.pem')
    path = '/internal/v1/status'
    env = {key: value for key, value in os.environ.items() if not key.startswith('STRIX_')}
    env.update(STRIX_BACKEND='driver-fixture', STRIX_CATALOG_FILE=str(ROOT / 'fixtures/catalog.json'),
               STRIX_CONTROLLER_TOKEN_FILE=str(controller_token), STRIX_CONTROLLER_TLS_CERT=str(tls / 'server.pem'),
               STRIX_CONTROLLER_TLS_KEY=str(key), STRIX_DRIVER_URL=f'https://{driver_address}',
               STRIX_DRIVER_CA_FILE=str(tls / 'ca.pem'), STRIX_DRIVER_INSTALLATION='driver-fixture')

    def observe_with(token_file, state, predicate):
        address = loopback_address()
        base = f'https://{address}'
        controller = start_server(
            manager, ['controller'],
            dict(env, STRIX_CONTROLLER_LISTEN=address, STRIX_STATE=str(root / state),
                 STRIX_DRIVER_TOKEN_FILE=str(token_file)),
            lambda: request(base, client, path, token=controller_token.read_text())[0] == 200)
        try:
            assert request(base, client, path)[0] == 401

            def status_sample():
                status = body(request(base, client, path, token=controller_token.read_text()), 200)
                assert status['simulated']
                return status if any(predicate(sample) for sample in status['history']) else None

            return wait_for(status_sample, state)
        finally:
            stop_server(controller)

    status = observe_with(driver_token, 'authorized', lambda sample:
                          sample['observed'] and sample['backend_status'] == 'ready'
                          and sample['active_profile'] == 'driver-fixture-profile'
                          and sample['host_available_bytes'] == 13 << 30)
    assert status['deployment']['active'] == 'driver-fixture-profile'
    rejected = observe_with(write_token(root / 'wrong-token'), 'rejected', lambda sample:
                            not sample['observed'] and sample['backend_status'] == 'unavailable')
    assert rejected['deployment']['active'] is None
    assert not any(sample['observed'] for sample in rejected['history'])
    reused = subprocess.run([manager, 'controller'], capture_output=True, text=True, timeout=10,
                            env=dict(env, STRIX_CONTROLLER_LISTEN=loopback_address(),
                                     STRIX_STATE=str(root / 'reused'),
                                     STRIX_DRIVER_TOKEN_FILE=str(controller_token)))
    assert reused.returncode != 0 and 'driver credential must differ' in reused.stderr, reused.stderr
    print('PASS: Rust controller read typed Go status over TLS and rejected invalid or shared credentials')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manager', type=Path)
    parser.add_argument('fixture', type=Path)
    args = parser.parse_args()
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='strix-driver-')))
        exercise(args.manager.resolve(strict=True), args.fixture.resolve(strict=True), root, stack)


if __name__ == '__main__':
    main()
