# Offline deployment configuration scan, 2026-12-07

An offline Trivy scan of a copy of `deploy/` detected seven configuration files and reported no High or Critical failures using the scanner's embedded checks. This includes the updated Kubernetes admission example and the existing Podman kube-play manifest. The scanner image was `aquasec/trivy@sha256:6c905f47039ccead7e05e9c452b9a880e02d5a410d7eb6b70fa71fd9f7f54a36`.

The scan used `--skip-check-update`, so it did not use a current downloadable checks bundle. It did not scan the image, source dependencies or secrets, and does not replace the networked CI release scan or validation on a Kubernetes cluster. Its temporary JSON output was `/tmp/strix-config-review-current.json`.
