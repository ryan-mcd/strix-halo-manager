#!/usr/bin/env python3
"""Measure the supplied console/broker process RSS and cumulative CPU ticks on Linux."""
import argparse
import json
import os
from pathlib import Path
import time

def sample(pid):
    proc = Path('/proc') / str(pid)
    stat = (proc / 'stat').read_text().rsplit(')',1)[1].split()
    # Include CPU time from completed short-lived helper children.
    ticks = sum(int(stat[field]) for field in (11, 12, 13, 14))
    rss = next(int(line.split()[1]) * 1024 for line in (proc / 'status').read_text().splitlines() if line.startswith('VmRSS:'))
    return ticks, rss, stat[19]


def cpu_rate(before, after, elapsed):
    assert [value[2] for value in before] == [value[2] for value in after], 'process restarted during observation'
    return sum(end[0] - start[0] for start,end in zip(before, after)) / os.sysconf('SC_CLK_TCK') * 100 / elapsed


def measure(pids, scenario, seconds, wait=time.sleep, interval=1):
    started = last_at = time.monotonic()
    initial = last = [sample(pid) for pid in pids]
    rss_peak = rss_sum = sum(item[1] for item in initial)
    cpu_peak, max_gap, reads = 0.0, 0.0, 1
    while True:
        finished = wait(interval)
        current = [sample(pid) for pid in pids]
        at = time.monotonic()
        rss = sum(item[1] for item in current)
        rss_peak, rss_sum, reads = max(rss_peak,rss), rss_sum + rss, reads + 1
        max_gap = max(max_gap, at - last_at)
        cpu_peak = max(cpu_peak, cpu_rate(last,current,at-last_at))
        last_at, last = at, current
        if finished or last_at - started >= seconds:
            break
    return {
        'scenario':scenario,'elapsed_s':last_at-started,'samples':reads,
        'max_sample_gap_s':max_gap,
        'process_count':len(pids),
        'rss_peak_mib':rss_peak/1024**2,'rss_mean_mib':rss_sum/(reads*1024**2),
        'one_cpu_mean_percent':cpu_rate(initial,last,last_at-started),
        'one_cpu_peak_sample_percent':cpu_peak,
    }


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('pid', nargs='+', type=int)
    parser.add_argument('--seconds', type=int, default=600)
    parser.add_argument('--scenario', required=True)
    args = parser.parse_args()
    assert args.seconds > 0 and min(args.pid) > 0 and len(set(args.pid)) == len(args.pid)
    print(json.dumps(measure(args.pid, args.scenario, args.seconds), indent=2))
