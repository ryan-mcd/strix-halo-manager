These are public, test-only TLS credentials for the loopback Kubernetes API
fixture. The server key is intentionally included and must never be used for a
deployment. The test certificate expires in December 2036 and must be replaced
before then. The second CA verifies rejection of an untrusted server.
