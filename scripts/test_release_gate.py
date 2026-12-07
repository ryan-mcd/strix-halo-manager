#!/usr/bin/env python3
"""Confirm severe findings block release using synthetic report data only."""
from release_gate import sast_blocks, scan_blocks, validate_scan_identity

assert list(scan_blocks({"Results": [{"Target": "garden", "Vulnerabilities": [
    {"VulnerabilityID": "FIXTURE-LOW", "Severity": "LOW"},
    {"VulnerabilityID": "FIXTURE-HIGH", "Severity": "HIGH"},
]}]})) == ["vulnerability FIXTURE-HIGH in garden"]
assert list(scan_blocks({"Results": [{"Target": "fixture", "Secrets": [
    {"RuleID": "fixture-secret", "Severity": "LOW"},
]}]})) == ["secret fixture-secret in fixture"]
assert list(scan_blocks({"Results": [{"Target": "Containerfile", "Misconfigurations": [
    {"ID": "fixture-high", "Status": "FAIL", "Severity": "HIGH"},
    {"ID": "fixture-passed", "Status": "PASS", "Severity": "HIGH"},
]}]})) == ["configuration fixture-high in Containerfile"]
for path in ('deploy/podman/app.kube.yaml', 'deploy/podman/proxy-http.kube.yaml',
             'deploy/podman/proxy-tls.kube.yaml'):
    assert not list(scan_blocks({'Results': [{'Target': path, 'Misconfigurations': [
        {'ID': 'KSV-0009', 'Status': 'FAIL', 'Severity': 'HIGH'}]}]}))
    assert list(scan_blocks({'Results': [{'Target': path, 'Misconfigurations': [
        {'ID': 'KSV-OTHER', 'Status': 'FAIL', 'Severity': 'HIGH'}]}]}))
assert list(scan_blocks({'Results': [{'Target': 'deploy/other.kube.yaml', 'Misconfigurations': [
    {'ID': 'KSV-0009', 'Status': 'FAIL', 'Severity': 'HIGH'}]}]}))
assert list(sast_blocks({"runs": [{"tool": {"driver": {"name": "CodeQL", "rules": [
    {"id": "smoke", "properties": {"security-severity": "9.1"}},
]}}, "invocations": [{"executionSuccessful": True}], "results": [{"ruleId": "smoke"}]}]})) == ["SAST smoke"]
report = {"runs": [{"tool": {"driver": {"name": "CodeQL", "rules": [
    {"id": "default-error", "defaultConfiguration": {"level": "error"}},
]}}, "invocations": [{"executionSuccessful": True}], "results": [{"ruleId": "default-error"}]}]}
assert list(sast_blocks(report)) == ["SAST default-error"]
for invalid in ("NaN", "Infinity", "-1", "10.1", "bad"):
    report = {"runs": [{"tool": {"driver": {"name": "CodeQL", "rules": [
        {"id": "smoke", "properties": {"security-severity": invalid}},
    ]}}, "invocations": [{"executionSuccessful": True}], "results": [{"ruleId": "smoke"}]}]}
    try:
        list(sast_blocks(report))
    except ValueError as error:
        assert "invalid CodeQL security severity" in str(error)
    else:
        raise AssertionError(f"accepted invalid severity {invalid}")
for invocations in (None, [], [{"executionSuccessful": False}], [{}]):
    report = {"runs": [{"tool": {"driver": {"name": "CodeQL"}}, "invocations": invocations}]}
    try:
        list(sast_blocks(report))
    except ValueError as error:
        assert "successful execution" in str(error)
    else:
        raise AssertionError(f"accepted incomplete CodeQL invocation {invocations}")
manifest = {"image_config_digest": "sha256:" + "a" * 64}
validate_scan_identity(manifest, {"Metadata": {"ImageID": manifest["image_config_digest"]}})
try:
    validate_scan_identity(manifest, {"Metadata": {"ImageID": "sha256:" + "b" * 64}})
except ValueError as error:
    assert "does not match" in str(error)
else:
    raise AssertionError("accepted a scan of a different image")
print("PASS: synthetic High CVE, Critical CodeQL result and mismatched image scan block promotion")
