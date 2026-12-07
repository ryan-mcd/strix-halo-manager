#!/usr/bin/env python3
"""Verify adapter counters, model identity and fixed SSE result against a local fixture."""
import secrets
import errno
import http.server
import importlib.util
import json
from pathlib import Path
import socket
import sys
import tempfile
from threading import Thread
from unittest.mock import patch

checkout = Path(sys.argv[1])
source = checkout / 'system_files/usr/share/ai-box/service.py'
spec = importlib.util.spec_from_file_location('strix_bridge_fixture', source)
bridge = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)
key = secrets.token_hex(32)
state = {'served': 'fixture', 'metrics': True, 'requests': 0, 'adapter': None}


class Backend(http.server.BaseHTTPRequestHandler):
    def respond(self, data, media='application/json', status=200):
        self.send_response(status)
        self.send_header('Content-Type', media)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path != '/health':
            assert self.headers['Authorization'] == 'Bearer ' + key
        if self.path in ('/metrics', '/metrics/prometheus'):
            if not state['metrics']:
                self.respond(b'{}', status=503)
                return
            if state['adapter'] == 'vllm_rocm_v1':
                assert self.path == '/metrics'
                self.respond(b'''vllm:num_requests_running{model_name="fixture"} 0.0
vllm:num_requests_waiting{model_name="fixture"} 0.0
vllm:prompt_tokens_total{model_name="fixture"} 50.0
vllm:generation_tokens_total{model_name="fixture"} 25.0
vllm:kv_cache_usage_perc{model_name="fixture",engine="0"} 0.25
vllm:time_to_first_token_seconds_sum{model_name="fixture",engine="0"} 2.5
vllm:time_to_first_token_seconds_count{model_name="fixture",engine="0"} 10
vllm:inter_token_latency_seconds_sum{model_name="fixture",engine="0"} 3
vllm:inter_token_latency_seconds_count{model_name="fixture",engine="0"} 24
vllm:e2e_request_latency_seconds_sum{model_name="fixture",engine="0"} 6.5
vllm:e2e_request_latency_seconds_count{model_name="fixture",engine="0"} 12
vllm:request_success_total{engine="0",finished_reason="stop",model_name="fixture"} 20
vllm:request_success_total{engine="0",finished_reason="length",model_name="fixture"} 3
vllm:request_success_total{engine="0",finished_reason="repetition",model_name="fixture"} 2
vllm:request_success_total{engine="0",finished_reason="abort",model_name="fixture"} 0
vllm:request_success_total{engine="0",finished_reason="error",model_name="fixture"} 2
vllm:request_success_total{engine="0",finished_reason="stop",model_name="other"} 500
vllm:request_success_total{engine="0",finished_reason="unknown",model_name="fixture"} 500
''', 'text/plain')
                return
            assert self.path == ('/metrics/prometheus' if state['adapter'] == 'strata_hip_v1' else '/metrics')
            self.respond(f'''# TYPE llamacpp:requests_processing gauge
llamacpp:requests_processing {state["requests"]}
llamacpp:requests_deferred 0
llamacpp:prompt_tokens_total 50
llamacpp:tokens_predicted_total 25
strata:model_loaded 1
strata:requests_total 19
wrong_counter{{user="opaque"}} 11
'''.encode(), 'text/plain')
        elif self.path == '/health':
            assert state['adapter'] != 'strata_hip_v1'
            self.respond(b'' if state['adapter'] else b'{"status":"ok"}')
        else:
            assert self.path == '/v1/models'
            self.respond(json.dumps({'data': [{'id': state['served']}]}).encode())

    def do_POST(self):
        assert self.path == '/v1/chat/completions'
        assert self.headers['Authorization'] == 'Bearer ' + key
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert request['model'] == 'fixture'
        assert request['stream'] and request['max_tokens'] == 100
        frames = [
            {'model':'fixture','choices':[{'delta':{'content':'synthetic response discarded'}}]},
            {'model':'fixture','usage':{'prompt_tokens':31,'completion_tokens':10},
             'timings':{'prompt_per_second':800.5,'predicted_per_second':50.75}},
        ]
        if state['adapter'] == 'vllm_rocm_v1':
            frames[-1].pop('timings')
        payload = b''.join(b'data: ' + json.dumps(frame).encode() + b'\n\n' for frame in frames)
        self.respond(payload + b'data: [DONE]\n\n', 'text/event-stream')

    def log_message(self, *_):
        pass


with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Backend) as server:
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()
    config = {'port': server.server_port, 'model_alias':'fixture', 'model_file':'model.gguf'}
    process = type('Watch', (), {'returncode':0, 'stdout':
                    'MemoryCurrent=12345\nActiveEnterTimestampMonotonic=10\nControlGroup=\n'})()
    try:
        with patch.object(bridge, 'console_backend_key', return_value=key), \
             patch.object(bridge, 'status', return_value={'linger':True, 'service':{'ActiveState':'active'}}), \
             patch.object(bridge.runtime, 'validated', side_effect=lambda c: c), \
             patch.object(bridge.runtime, 'read_config', return_value=config), \
             patch.object(bridge.subprocess, 'run', return_value=process):
            sample = bridge.console_observe()
            assert sample['state'] == 'ready' and sample['runtime_memory_bytes'] == 12345
            assert sample['queued_requests'] == 0 and sample['prompt_counter'] == 50
            assert 'request_counts' not in sample
            result = bridge.console_benchmark({'config':config,'pci':None})
            assert result['prompt_tokens'] == 31 and result['output_tokens'] == 10
            assert result['prefill_tokens_per_second'] == 800.5 and result['decode_tokens_per_second'] == 50.75
            assert result['ttft_ms'] is not None and result['power_samples'] == []
            assert 'synthetic response discarded' not in json.dumps(result)
            state['metrics'] = False
            assert 'prompt_counter' not in bridge.console_observe()
            state['served'] = 'wrong-id'
            assert bridge.console_observe()['state'] == 'identity_mismatch'
            state.update(served='fixture', metrics=True)
            for name in ('vllm_rocm_v1', 'strata_hip_v1'):
                state['adapter'] = config['adapter'] = name
                assert bridge.console_observe()['state'] == 'ready'
                sample = bridge.console_observe()
                assert sample['queued_requests'] == 0 and sample['decode_counter'] == 25
                assert sample['runtime_epoch'] == 10
                if name == 'vllm_rocm_v1':
                    assert sample['request_counts'] == {'finished':27,'completed':25,'failed':2,'cancelled':0}
                    assert sample['kv_cache_fraction'] == 0.25
                    assert sample['ttft_seconds_sum'] == 2.5 and sample['ttft_seconds_count'] == 10
                    assert sample['itl_seconds_sum'] == 3 and sample['itl_seconds_count'] == 24
                    assert sample['e2e_seconds_sum'] == 6.5 and sample['e2e_seconds_count'] == 12
                else:
                    assert 'ttft_seconds_count' not in sample
                    assert sample['request_counts'] == {'finished':19}
                result = bridge.console_benchmark({'config':config,'pci':None})
                assert result['output_tokens'] == 10
                assert (result['prefill_tokens_per_second'] is None) == (name == 'vllm_rocm_v1')
    finally:
        server.shutdown()
        thread.join(timeout=3)

with tempfile.TemporaryDirectory(prefix='strix-cgroup-fixture-') as directory:
    root = Path(directory)
    group = '/user.slice/user-1000.slice/user@1000.service/app.slice/ai-box-llama.service'
    counters = root / group.lstrip('/') / 'memory.events'
    counters.parent.mkdir(parents=True)
    counters.write_text('high 3\noom 2\noom_kill 1\n')
    assert bridge.service_oom_kills(group, root) == 1
    assert bridge.service_oom_kills('/system.slice/ai-box-llama.service', root) is None
    assert bridge.service_oom_kills('/user.slice/../ai-box-llama.service', root) is None
    counters.unlink()
    assert bridge.service_oom_kills(group, root) is None

with patch.object(bridge, 'console_config', side_effect=lambda config: config), \
     patch.object(bridge, 'status', return_value={'service': {'ActiveState': 'inactive'}}), \
     patch.object(bridge, 'console_preflight'), patch.object(bridge, 'install') as install:
    with socket.socket() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        address = listener.getsockname()
        config = {'port':address[1], 'memory_gib':0, 'reserve_gib':0}
        try:
            bridge.console_manage('console_load', {'config':config})
        except OSError as error:
            assert error.errno == errno.EADDRINUSE
        else:
            raise AssertionError('preflight allowed a port with a live listener')
        install.assert_not_called()
        with socket.create_connection(address, timeout=2) as client, listener.accept()[0] as accepted:
            accepted.shutdown(socket.SHUT_WR)
            assert client.recv(1) == b''
            client.shutdown(socket.SHUT_WR)
            assert accepted.recv(1) == b''
    with socket.socket() as original_probe:
        try:
            original_probe.bind(address)
        except OSError as error:
            assert error.errno == errno.EADDRINUSE
        else:
            raise AssertionError('the fixture did not leave the former listener in TIME_WAIT')
    assert bridge.console_manage('console_load', {'config':config}) == {'accepted': True}
    install.assert_called_once_with(config)

print('PASS: authenticated runtime probe, telemetry gaps, OOM counters, benchmark privacy and backend port reuse')
