#!/usr/bin/env python3
"""Check a rebuilt Fusebox with a synthetic loopback provider and current UI assets.

Reuses runtime-benchmark fixtures. No personal credentials or history are used.
On thebeast run inside agent-resource; see docs/optimization-report.md.
"""
import argparse
import gzip
import hashlib
import http.client
import json
import os
import re
import runpy
import socket
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def main():
    root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=root / 'target/release/fusebox')
    args = parser.parse_args()
    binary = args.binary.resolve()
    workspace = os.environ.get('AGENT_RESOURCE_WORKSPACE')
    if socket.gethostname() == 'thebeast' and not workspace:
        parser.error('run inside agent-resource on thebeast (see docs/optimization-report.md)')
    helpers = runpy.run_path(str(root / 'scripts/runtime-benchmark.py'))
    entered, release = threading.Event(), threading.Event()

    class SyntheticProvider(helpers['Provider']):
        def do_POST(self):
            if self.server.hold:
                entered.set()
                release.wait(timeout=15)
                self.close_connection = True
                return
            super().do_POST()

    upstream = helpers['ProviderServer'](('127.0.0.1', 0), SyntheticProvider)
    upstream.hold = False
    thread = threading.Thread(target=upstream.serve_forever, daemon=True)
    thread.start()
    checks = []

    def request(port, path, body=None, headers=None):
        conn = http.client.HTTPConnection('127.0.0.1', port, timeout=30)
        try:
            conn.request('POST' if body is not None else 'GET', path, body,
                         headers or {'Content-Type': 'application/json'})
            response = conn.getresponse()
            return response.status, {name.lower(): value for name, value in response.getheaders()}, response.read()
        finally:
            conn.close()

    try:
        with tempfile.TemporaryDirectory(prefix='fusebox-dev-smoke-', dir=workspace) as directory:
            with helpers['service'](binary, directory, upstream.server_port, '4') as (process, port):
                for path in ['/healthz', '/readyz']:
                    status, _, _ = request(port, path)
                    assert status == 200, (path, status)
                checks.append('rebuilt service is live and ready with a loopback-only provider')
                for path, payload, kind in [
                    ('/v1/responses', {'model': 'gpt-6.1-sol', 'input': 'synthetic check', 'stream': False}, 'native'),
                    ('/v1/chat/completions', {'model': 'gpt-6.1-sol', 'messages': [{'role': 'user', 'content': 'synthetic check'}], 'stream': False}, 'translated'),
                ]:
                    status, _, body = request(port, path, json.dumps(payload).encode())
                    result = json.loads(body)
                    assert status == 200, (path, status, result)
                    if kind == 'native':
                        assert result['output'][0]['content'][0]['text'] == 'OK'
                        assert result['usage']['input_tokens'] == 10
                        assert result['usage']['output_tokens'] == 1
                    else:
                        assert result['choices'][0]['message']['content'] == 'OK'
                        assert result['usage']['prompt_tokens'] == 10
                        assert result['usage']['completion_tokens'] == 1
                    checks.append(kind + ' request returns expected response and token accounting')
                payload = gzip.compress(json.dumps({'model': 'gpt-6.1-sol', 'input': 'compressed synthetic check'}).encode())
                status, _, body = request(port, '/v1/responses', payload,
                                         {'Content-Type': 'application/json', 'Content-Encoding': 'gzip'})
                assert status == 200 and json.loads(body)['output'][0]['content'][0]['text'] == 'OK'
                checks.append('gzip request body decompresses and completes')
                status, _, page = request(port, '/')
                assert status == 200
                page = page.decode()
                urls = {}
                for file in ['usage.js', 'playground.js', 'app.js', 'requests.js', 'config.js']:
                    match = re.search(r'/ui/' + re.escape(file) + r'\?v=[a-f0-9]+', page)
                    assert match, file
                    urls[file] = match.group()
                    status, headers, body = request(port, match.group())
                    assert status == 200 and body == (root / 'ui' / file).read_bytes(), file
                    status, gz_headers, compressed = request(port, match.group(), headers={'Accept-Encoding': 'gzip'})
                    assert status == 200 and gz_headers.get('content-encoding') == 'gzip'
                    assert gzip.decompress(compressed) == body
                    status, _, empty = request(port, match.group(), headers={'If-None-Match': headers['etag']})
                    assert status == 304 and empty == b''
                assert page.index(urls['usage.js']) < page.index(urls['playground.js']) < page.index(urls['app.js'])
                checks.append('current app/usage/playground source is embedded, versioned, gzip-negotiated and conditionally cached')
                checks.append('shared UsageTools and the playground load before app consumers')
                SyntheticProvider.last_request = None
                inspected = {'body': {'model': 'gpt-6.1-sol', 'messages': [{'role': 'user', 'content': 'synthetic check'}]}}
                status, _, body = request(port, '/api/inspect', json.dumps(inspected).encode())
                shown = json.loads(body)
                assert status == 200 and shown['sent'] is False and shown['format'] == 'chat', shown
                assert shown['shape']['path'] == 'translated' and shown['request']['url'].endswith('/v1/responses'), shown
                assert SyntheticProvider.last_request is None, 'inspection reached the provider'
                checks.append('inspection shows the translated upstream request and sends nothing')
                status, _, body = request(port, '/metrics')
                assert status == 200 and b'fusebox_build_info' in body
                checks.append('rebuilt service exposes management metrics')
            assert process.poll() == 0, process.returncode
            checks.append('mock-backed service exits gracefully')
            # Exercise the actual SIGTERM path and its final usage flush. The
            # benchmark itself keeps its accounting-free configuration.
            if os.name == 'posix':
                settings = {'usage': {'enabled': True}, 'shutdown-timeout': 2, 'request-retry': 1}
                upstream.hold = True
                with helpers['service'](binary, directory, upstream.server_port, '4', settings=settings) as (process, port):
                    with ThreadPoolExecutor(max_workers=1) as pool:
                        payload = json.dumps({'model': 'gpt-6.1-sol', 'input': 'private smoke input'}).encode()
                        pending = pool.submit(request, port, '/v1/responses', payload)
                        try:
                            assert entered.wait(5), 'provider did not receive the request'
                            started = time.monotonic()
                            process.terminate()
                            status, headers, _ = pending.result(timeout=6)
                            elapsed = time.monotonic() - started
                            assert status == 503 and headers.get('retry-after') == '1', (status, headers)
                            assert 0.8 <= elapsed < 5, elapsed
                        finally:
                            release.set()
                assert process.returncode == 0
                checks.append('two-second stop budget reserves the last second to record an interrupted request')
                upstream.hold = False
                with helpers['service'](binary, directory, upstream.server_port, '4', settings=settings) as (_, port):
                    status, _, body = request(port, '/api/usage/requests', b'{"outcome":"shutdown"}')
                    history = json.loads(body)
                    assert status == 200 and history['total'] == 1, (status, history)
                    assert history['items'][0]['failure_kind'] == 'server_shutdown'
                    assert b'private smoke input' not in body and b'mock-only' not in body
                    checks.append('after restart history identifies the shutdown and leaves out the input and secret')
    finally:
        upstream.shutdown()
        upstream.server_close()
        thread.join(timeout=5)
    print(json.dumps({'passed': len(checks), 'checks': checks,
                      'binary_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
                      'mock_only': True, 'tokio_worker_threads': 4}, indent=2))


if __name__ == '__main__':
    main()
