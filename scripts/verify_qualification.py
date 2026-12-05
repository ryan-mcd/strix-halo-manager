#!/usr/bin/env python3
"""Validate the evidence index from the isolated gfx1151 workflow."""
import argparse
import datetime as dt
import json
import math
from pathlib import Path
import re

ADAPTERS = {'ai_box_gguf_v1', 'vllm_rocm_v1', 'strata_hip_v1'}
CHECKS = {
    'lan_or_tailnet_browser', 'browser_and_console_restart', 'host_reboot',
    'conflicting_switch_and_concurrent_inference', 'failed_load_and_recovery',
    'disk_full_and_interrupted_import', 'stale_or_unavailable_telemetry',
    'console_state_storage_limit',
}
MEASUREMENTS = {'idle_closed', 'idle_viewer', 'import', 'logs', 'switch'}
BASELINE = {'console_https', 'console_isolation', 'viewer_login', 'viewer_mutation_denied',
            'secure_viewer_cookie', 'csrf_denial', 'untrusted_identity_denied',
            'console_sse', 'logout_revokes_session', 'backend_readiness', 'authenticated_bifrost_completion'}
EXERCISE = {'approved_import', 'profile_stage', 'profile_activation', 'live_benchmark'}
DIGEST = r'sha256:[a-f0-9]{64}'


def require(condition, message):
    if not condition:
        raise ValueError(message)


def evidence_file(directory, filename):
    require(isinstance(filename, str) and re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_.-]{0,127}', filename),
            'evidence must identify a file in the report directory')
    path = directory / filename
    require(not path.is_symlink() and path.is_file() and path.stat().st_size > 0,
            f'missing or invalid evidence file {filename}')
    return path


def read_json(directory, filename):
    with evidence_file(directory, filename).open(encoding='utf-8') as source:
        content = source.read(2_000_001)
    require(len(content) <= 2_000_000, f'evidence JSON exceeds its limit in {filename}')
    result = json.loads(content)
    require(isinstance(result, dict), f'evidence must be a JSON object in {filename}')
    return result


def identity(data, commit, digest):
    require(data.get('commit') == commit and data.get('image_digest') == digest,
            'qualification must match the exact commit and image digest')
    require(data.get('gfx_target') == 'gfx1151' and data.get('selinux') == 'Enforcing',
            'qualification must cover gfx1151 with SELinux enforcing')


def positive(value):
    return type(value) in (int, float) and math.isfinite(value) and value > 0


def nonnegative(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def verify_benchmark_observations(benchmark, adapter):
    fields = {'timestamp', 'prompt_tokens', 'prefill_tokens_per_second', 'decode_tokens_per_second',
              'runtime_memory_bytes', 'avg_soc_watts', 'energy'}
    require(fields <= benchmark.keys(), f'benchmark observations must explicitly include unavailable values for {adapter}')
    require(type(benchmark['timestamp']) is int and benchmark['timestamp'] > 0,
            f'missing benchmark timestamp for {adapter}')
    prompt = benchmark['prompt_tokens']
    require(prompt is None or (type(prompt) is int and 0 < prompt <= benchmark['context']),
            f'invalid benchmark prompt length for {adapter}')
    for key in ('prefill_tokens_per_second', 'decode_tokens_per_second', 'avg_soc_watts'):
        require(benchmark[key] is None or nonnegative(benchmark[key]), f'invalid benchmark {key} for {adapter}')
    memory = benchmark['runtime_memory_bytes']
    require(memory is None or (type(memory) is int and memory > 0), f'invalid benchmark memory for {adapter}')
    energy = benchmark['energy']
    if energy is not None:
        require(isinstance(energy, dict) and {'joules', 'watt_hours', 'coverage', 'joules_per_output_token'} <= energy.keys(),
                f'incomplete benchmark energy for {adapter}')
        require(nonnegative(energy['joules']) and nonnegative(energy['watt_hours'])
                and math.isclose(energy['watt_hours'], energy['joules'] / 3600, rel_tol=1e-9, abs_tol=1e-12)
                and positive(energy['coverage']) and energy['coverage'] <= 1.000000001,
                f'invalid benchmark energy or coverage for {adapter}')
        per_token = energy['joules_per_output_token']
        require(per_token is None or (energy['coverage'] >= 1 and nonnegative(per_token)
                and math.isclose(per_token, energy['joules'] / benchmark['output_tokens'], rel_tol=1e-9, abs_tol=1e-12)),
                f'invalid benchmark energy per token for {adapter}')
    if benchmark['avg_soc_watts'] is not None:
        require(energy is not None and energy['coverage'] >= 1
                and math.isclose(benchmark['avg_soc_watts'], energy['joules'] / (benchmark['elapsed_ms'] / 1000),
                                 rel_tol=1e-9, abs_tol=1e-12),
                f'invalid benchmark average SoC power for {adapter}')


def verify_profile(data, adapter, commit, digest):
    identity(data, commit, digest)
    require(BASELINE | EXERCISE <= set(data['verified']), f'incomplete profile exercise for {adapter}')
    profile = data['profile']
    benchmark = profile['benchmark']
    require(profile['adapter'] == adapter and benchmark['profile'] == profile['profile'],
            f'benchmark and active profile identities differ for {adapter}')
    require(benchmark['runtime_image'] == profile['runtime_image']
            and re.fullmatch(r'[^\s@]+@' + DIGEST, benchmark['runtime_image']),
            f'benchmark must use the approved runtime digest for {adapter}')
    require(benchmark['simulated'] is False and positive(benchmark['ttft_ms'])
            and type(benchmark['output_tokens']) is int and 0 < benchmark['output_tokens'] <= 100,
            f'qualification requires a real benchmark with output for {adapter}')
    workload = 'llama-chat-v1' if adapter == 'ai_box_gguf_v1' else 'openai-chat-v1'
    require(benchmark.get('workload') == workload and benchmark.get('warm') is True
            and type(benchmark.get('concurrency')) is int and benchmark['concurrency'] == 1,
            f'qualification requires the fixed warm workload for {adapter}')
    require(type(benchmark.get('context')) is int and 512 <= benchmark['context'] <= 131072
            and isinstance(benchmark.get('tokenizer'), str) and benchmark['tokenizer'].strip()
            and re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}@[0-9a-f]{64}', benchmark.get('model_revision', '')),
            f'missing benchmark model or context for {adapter}')
    require(positive(benchmark.get('elapsed_ms')) and benchmark['elapsed_ms'] >= benchmark['ttft_ms'],
            f'inconsistent benchmark latency for {adapter}')
    verify_benchmark_observations(benchmark, adapter)
    require(isinstance(benchmark['artifact_digests'], list) and benchmark['artifact_digests']
            and all(re.fullmatch(r'[a-f0-9]{64}', value) for value in benchmark['artifact_digests']),
            f'qualification requires model artifact hashes for {adapter}')
    jobs = profile['jobs']
    require(set(jobs) == {'import', 'stage', 'activate', 'benchmark'}
            and all(type(job) is int and job > 0 for job in jobs.values())
            and len(set(jobs.values())) == len(jobs),
            f'qualification requires distinct job IDs for {adapter}')


def verify_measurement(directory, scenario, entry):
    measurement = read_json(directory, entry['file'])
    require(measurement['scenario'] == scenario and measurement['process_count'] == 2,
            f'measure both the console and broker for {scenario}')
    require(positive(measurement['elapsed_s']) and type(measurement['samples']) is int
            and measurement['samples'] >= 2, f'missing resource observations for {scenario}')
    for key in ('rss_peak_mib', 'one_cpu_mean_percent', 'one_cpu_peak_sample_percent'):
        value = measurement[key]
        require(type(value) in (int, float) and math.isfinite(value) and value >= 0,
                f'invalid {key} for {scenario}')
    require(measurement['rss_peak_mib'] > 0, f'empty process RSS observation for {scenario}')
    if scenario in {'idle_closed', 'idle_viewer'}:
        require(measurement['elapsed_s'] >= 600, f'{scenario} needs ten minutes of observations')
        require(positive(measurement.get('max_sample_gap_s'))
                and measurement['max_sample_gap_s'] <= 5
                and (measurement['samples'] - 1) * measurement['max_sample_gap_s'] >= measurement['elapsed_s'] * 0.99,
                f'{scenario} requires resource samples no more than five seconds apart')
        if measurement['rss_peak_mib'] > 64 or measurement['one_cpu_mean_percent'] > 1:
            require(all(isinstance(entry.get(key), str) and entry[key].strip()
                        for key in ('cause', 'follow_up')),
                    f'document the budget overrun and follow-up for {scenario}')


def verify_reboot(directory, evidence, commit, digest):
    names = {'reboot-before.json', 'reboot-after.json'}
    require(names <= set(evidence), 'reboot evidence needs both baseline records')
    before, after = (read_json(directory, name) for name in ('reboot-before.json', 'reboot-after.json'))
    pattern = r'[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}'
    require(all(isinstance(record.get('boot_id'), str) and re.fullmatch(pattern, record['boot_id'])
                for record in (before, after))
            and before['boot_id'] != after['boot_id'], 'reboot evidence needs different boot IDs')
    for record in (before, after):
        baseline = record['baseline']
        identity(baseline, commit, digest)
        require(BASELINE <= set(baseline['verified']), 'incomplete reboot baseline')
    first, second = before['baseline'], after['baseline']
    require(isinstance(first.get('alias'), str) and first['alias']
            and first['alias'] == second.get('alias'), 'reboot evidence needs the same serving alias')
    profile = first.get('active_profile')
    require(isinstance(profile, dict) and profile.get('alias') == first['alias']
            and isinstance(profile.get('model'), dict) and isinstance(profile.get('runtime'), dict)
            and all(isinstance(profile[key].get('id'), str)
                    and re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', profile[key]['id'])
                    and isinstance(profile[key].get('revision'), str)
                    and re.fullmatch(r'[a-f0-9]{64}', profile[key]['revision'])
                    for key in ('model', 'runtime'))
            and profile == second.get('active_profile'), 'reboot evidence needs the same serving profile')
    start = dt.datetime.fromisoformat(first['time_utc'])
    end = dt.datetime.fromisoformat(second['time_utc'])
    require(start.utcoffset() is not None and end.utcoffset() is not None and start < end,
            'reboot evidence timestamps are invalid')


def verify(directory, commit, digest):
    require(re.fullmatch(r'[a-f0-9]{40}', commit) and re.fullmatch(DIGEST, digest),
            'expected a full commit SHA and OCI digest')
    report = read_json(directory, 'report.json')
    require(type(report['schema']) is int and report['schema'] == 1, 'unsupported qualification report schema')
    identity(report, commit, digest)
    baseline = read_json(directory, report['baseline'])
    identity(baseline, commit, digest)
    require(BASELINE <= set(baseline['verified']), 'incomplete HTTPS, isolation or Bifrost baseline')
    profiles = report['profiles']
    require(set(profiles) == ADAPTERS, 'qualification must include all three serving adapters')
    for adapter, filename in profiles.items():
        verify_profile(read_json(directory, filename), adapter, commit, digest)
    checks = report['checks']
    require(CHECKS <= checks.keys(), 'qualification is missing lifecycle or recovery checks')
    for name in CHECKS:
        require(checks[name]['passed'] is True and checks[name]['evidence'], f'missing passing evidence for {name}')
        require(isinstance(checks[name]['evidence'], list), f'invalid evidence list for {name}')
        for file in checks[name]['evidence']:
            evidence_file(directory, file)
        if name == 'host_reboot':
            verify_reboot(directory, checks[name]['evidence'], commit, digest)
    require(set(report['resources']) == MEASUREMENTS, 'qualification is missing resource scenarios')
    for scenario, entry in report['resources'].items():
        verify_measurement(directory, scenario, entry)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('commit')
    parser.add_argument('digest')
    args = parser.parse_args()
    try:
        verify(args.directory, args.commit, args.digest)
    except (ValueError, OSError, KeyError, TypeError, OverflowError) as error:
        parser.exit(1, f'qualification rejected: {error}\n')
    print('Verified the gfx1151 evidence index structure and candidate identity')


if __name__ == '__main__':
    main()
