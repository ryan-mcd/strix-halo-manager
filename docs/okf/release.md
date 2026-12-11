---
type: Reference
title: CI, test images, and release policy
description: How GitHub builds test images, publishes them to GHCR, and checks candidates for production promotion.
tags: [ci, ghcr, release, security]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: test-image-workflow
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/.github/workflows/build-image.yml
    title: Test image build and GHCR publication workflow
  - id: release-workflow
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/.github/workflows/validate.yml
    title: Validate and release workflow
  - id: security-policy
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/security.md
    title: Security review and release policy
  - id: candidate-scan
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/scripts/scan-candidate.sh
    title: Image and source scan inputs
  - id: dependabot
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/.github/dependabot.yml
    title: Weekly dependency update configuration
  - id: qwen4-build
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/runtimes/strata-qwen4/Containerfile
    title: Strata Qwen4 build and mock provider probe
  - id: istio-overlay
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/deploy/kubernetes-profiles/istio/kustomization.yaml
    title: Istio overlay with inline transport patches
---

# Test images

**Build test image** runs Gitleaks before building Linux AMD64 OCI archives for the manager, both platform drivers, and the Strata Qwen4 provider. It checks the packaged manager binaries and runs the console smoke test. The Qwen4 image build runs a mock provider probe. The workflow uploads the archives with checksums and manifest digests. Successful pushes to `main` publish the images to GHCR under moving `:test` tags. Use digests from the same workflow run to reproduce the exact tested images. A rootless Podman development server can [follow the CI tags](../quick-start.md#follow-ci-test-images). See the [runtime evidence](runtimes.md) for physical GPU results from specific builds.[^test-image-workflow][^qwen4-build]

| Image role | GHCR repository |
| --- | --- |
| Manager | `ghcr.io/ryan-mcd/strix-halo-manager` |
| Podman driver | `ghcr.io/ryan-mcd/strix-halo-manager-podman-driver` |
| Kubernetes driver | `ghcr.io/ryan-mcd/strix-halo-manager-kubernetes-driver` |
| Strata Qwen4 provider | `ghcr.io/ryan-mcd/strix-halo-manager-strata-qwen4` |

# Release checks and CI diagnosis

**Validate and release** builds its own manager and driver archives. Its `image` job scans the manager archive it just built and checks the source dependencies and deployment configuration. A `driver/go.mod` or deployment YAML finding in that job comes from the source scan. Open the candidate artifact's `security/dependencies.json` or `security/config.json` for the report. The separately triggered **Build test image** workflow supplies the GHCR test images.[^release-workflow][^candidate-scan][^test-image-workflow]

The **Release policy** job requires successful tests, SAST, and candidate image checks. Start with the failed prerequisite if the release policy also fails. Production promotion is a manual dispatch on `main` through the protected environment and requires qualification evidence tied to the exact manager candidate digest.[^release-workflow][^security-policy]

Trivy reports `KSV-0009` for the three [Podman POC manifests](podman.md) that deliberately use host networking for loopback connections. The findings stay in the report, and the release gate exempts that exact rule for those three paths.[^security-policy]

On older revisions, Trivy reported `KSV-0014` and `KSV-0118` when it read the partial Istio transport patches as complete Deployments. The current Kustomization embeds the patches and inherits the security contexts from the base Deployments. To diagnose a report on this overlay, check the source revision and render the profile to inspect the resulting security contexts.[^istio-overlay][^candidate-scan]

Dependabot opens weekly upgrade PRs for Go modules, including indirect dependencies, Rust crates, GitHub Actions, and container base images. Use `driver/go.mod` and `Cargo.lock` for the selected versions when diagnosing a failure after an upgrade.[^dependabot]

[^test-image-workflow]: [Test image build and GHCR publication workflow](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/.github/workflows/build-image.yml)
[^release-workflow]: [Validate and release workflow](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/.github/workflows/validate.yml)
[^security-policy]: [Security review and release policy](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/security.md)
[^candidate-scan]: [Image and source scan inputs](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/scripts/scan-candidate.sh)
[^dependabot]: [Weekly dependency update configuration](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/.github/dependabot.yml)
[^qwen4-build]: [Strata Qwen4 build and mock provider probe](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/runtimes/strata-qwen4/Containerfile)
[^istio-overlay]: [Istio overlay with inline transport patches](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/deploy/kubernetes-profiles/istio/kustomization.yaml)
